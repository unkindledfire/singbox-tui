mod kernel;
mod process;

use std::{
    future::{Future, pending},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};

use crate::{
    clash_api::Endpoint,
    config::{Settings, profiles::Rendered, write_atomic},
};

use self::{
    kernel::{Input, Prepared, Validation},
    process::Process,
};

pub enum Command {
    Check,
    Start,
    Stop,
    Restart,
    Apply(Rendered, oneshot::Sender<Result<()>>),
    Rollback(oneshot::Sender<Result<()>>),
    SetExecutable(Option<std::path::PathBuf>),
    ActivateExecutable {
        path: PathBuf,
        config: Option<Rendered>,
        reply: oneshot::Sender<Result<()>>,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum KernelState {
    Stopped,
    Starting,
    Running { pid: u32, since: Instant },
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug)]
pub enum Event {
    Version(String),
    State(KernelState),
    Memory(Option<u64>),
    Log(LogStream, String),
    Notice(NoticeLevel, String),
}

pub async fn verify_kernel(path: &Path) -> Result<()> {
    kernel::version(Some(path)).await.map(|_| ())
}

#[cfg(test)]
pub async fn check_compiled(
    executable: std::path::PathBuf,
    runtime: std::path::PathBuf,
    rendered: Rendered,
) -> Result<()> {
    process::initialize()?;
    let result = kernel::validate_rendered(
        &Input {
            executable: Some(executable),
            config: runtime.join("config.json"),
            runtime,
            working_dir: None,
        },
        &rendered,
    )
    .await?;
    anyhow::ensure!(result.prepared.is_some(), "{}", result.output.stderr);
    Ok(())
}

pub async fn run(
    settings: Settings,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    mut shutdown: mpsc::Receiver<()>,
    runtime: mpsc::Sender<Option<Endpoint>>,
) -> Result<()> {
    process::initialize().context("initializing child process cleanup")?;
    let working_dir = if settings.config_path == settings.runtime_dir.join("config.json") {
        fs::read(settings.runtime_dir.join("config.cwd"))
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    } else {
        None
    };
    let input = Arc::new(Input {
        executable: settings.sing_box,
        config: settings.config_path,
        runtime: settings.runtime_dir,
        working_dir,
    });
    let mut supervisor = Supervisor {
        events,
        running: None,
        runtime,
        last_applied: None,
    };

    tokio::select! {
        _ = shutdown.recv() => {},
        () = supervisor.drive(input, &mut commands) => {},
    }

    supervisor.stop().await
}

struct Supervisor {
    events: mpsc::Sender<Event>,
    running: Option<Running>,
    runtime: mpsc::Sender<Option<Endpoint>>,
    last_applied: Option<Rendered>,
}

#[derive(Clone, Copy)]
enum Intent {
    Check,
    Start,
    Restart,
}

type Preparation = (
    Intent,
    Pin<Box<dyn Future<Output = Result<Validation>> + Send>>,
);

impl Supervisor {
    async fn drive(&mut self, mut input: Arc<Input>, commands: &mut mpsc::Receiver<Command>) {
        let version_query = |input: Arc<Input>| {
            Box::pin(async move { kernel::version(input.executable.as_deref()).await })
        };
        let mut version = version_query(Arc::clone(&input));
        let mut version_pending = true;
        let mut preparation: Option<Preparation> = None;
        let mut pulse = time::interval(Duration::from_millis(100));
        pulse.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                result = &mut version, if version_pending => {
                    version_pending = false;
                    match result {
                        Ok(version) => self.emit(Event::Version(version)).await,
                        Err(error) => self.notice(NoticeLevel::Warning, format!("{error:#}")).await,
                    }
                }
                command = commands.recv() => {
                    match command {
                        Some(Command::Stop) => {
                            preparation = None;
                            match self.stop().await {
                                Ok(()) => {
                                    self.emit(Event::State(KernelState::Stopped)).await;
                                    self.notice(NoticeLevel::Info, "sing-box stopped").await;
                                }
                                Err(error) => self.fail(error).await,
                            }
                        }
                        Some(Command::Apply(rendered, response)) => {
                            preparation = None;
                            let result = self.apply_config(Arc::make_mut(&mut input), rendered).await;
                            let _ = response.send(result);
                        }
                        Some(Command::Rollback(response)) => {
                            preparation = None;
                            let input = Arc::make_mut(&mut input);
                            let result = match previous_config(input).await {
                                Ok(rendered) => self.apply_config(input, rendered).await,
                                Err(error) => Err(error),
                            };
                            let _ = response.send(result);
                        }
                        Some(Command::SetExecutable(path)) => {
                            preparation = None;
                            Arc::make_mut(&mut input).executable = path;
                            version = version_query(Arc::clone(&input));
                            version_pending = true;
                        }
                        Some(Command::ActivateExecutable { path, config, reply }) => {
                            preparation = None;
                            let result = self.activate_executable(Arc::make_mut(&mut input), path, config).await;
                            if result.is_ok() {
                                version = version_query(Arc::clone(&input));
                                version_pending = true;
                            }
                            let _ = reply.send(result);
                        }
                        Some(command) => {
                            if let Some(intent) = self.intent(command, preparation.is_some()).await {
                                let input = Arc::clone(&input);
                                let future = Box::pin(async move { kernel::validate(&input).await });
                                preparation = Some((intent, future));
                            }
                        }
                        None => return,
                    }
                }
                (intent, result) = validated(&mut preparation) => {
                    preparation = None;
                    self.apply(intent, result, Arc::make_mut(&mut input)).await;
                }
                _ = pulse.tick(), if self.running.is_some() => self.poll_running().await,
            }
        }
    }

    async fn intent(&self, command: Command, busy: bool) -> Option<Intent> {
        if busy {
            self.notice(
                NoticeLevel::Warning,
                "Configuration check already in progress",
            )
            .await;
            return None;
        }

        let intent = match command {
            Command::Check => Intent::Check,
            Command::Start if self.running.is_some() => {
                self.notice(NoticeLevel::Info, "sing-box is already running")
                    .await;
                return None;
            }
            Command::Start => Intent::Start,
            Command::Restart => Intent::Restart,
            _ => return None,
        };
        if self.running.is_none() && !matches!(intent, Intent::Check) {
            self.emit(Event::State(KernelState::Starting)).await;
        }
        Some(intent)
    }

    async fn apply(&mut self, intent: Intent, result: Result<Validation>, input: &mut Input) {
        let prepared = match result {
            Ok(Validation { prepared, output }) => {
                self.diagnostics(LogStream::Stdout, &output.stdout).await;
                self.diagnostics(LogStream::Stderr, &output.stderr).await;
                match prepared {
                    Some(prepared) => prepared,
                    None => {
                        self.validation_failed(
                            intent,
                            format!("sing-box check failed ({}) · 6 Logs", output.status),
                        )
                        .await;
                        return;
                    }
                }
            }
            Err(error) => {
                self.validation_failed(intent, format!("{error:#}")).await;
                return;
            }
        };

        if matches!(intent, Intent::Check) {
            self.notice(NoticeLevel::Info, "Configuration check passed")
                .await;
            return;
        }

        let endpoint = match prepared.endpoint().await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.notice(NoticeLevel::Warning, format!("Runtime API: {error}"))
                    .await;
                None
            }
        };

        if self.running.is_some() {
            self.emit(Event::State(KernelState::Starting)).await;
            if let Err(error) = self.stop().await {
                self.fail(error).await;
                return;
            }
        }

        let result = async {
            self.launch(prepared, endpoint).await?;
            if let Some(running) = &mut self.running {
                confirm_running(running).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                if let Some(running) = &self.running {
                    self.last_applied = running.config.rendered().await.ok();
                }
                self.notice(NoticeLevel::Info, "sing-box started").await;
            }
            Err(error) => {
                let _ = self.stop().await;
                let recovery = if input.config == input.runtime.join("config.json") {
                    previous_config(input).await.ok()
                } else {
                    None
                };
                if let Some(previous) = recovery
                    && self.apply_config(input, previous).await.is_ok()
                    && let Ok(checked) = kernel::validate(input).await
                    && let Some(prepared) = checked.prepared
                {
                    let endpoint = prepared.endpoint().await.unwrap_or(None);
                    if self.launch(prepared, endpoint).await.is_ok() {
                        self.notice(
                            NoticeLevel::Warning,
                            format!("{error:#} · Previous configuration restored"),
                        )
                        .await;
                        return;
                    }
                }
                self.fail(error).await;
            }
        }
    }

    async fn launch(&mut self, prepared: Prepared, endpoint: Option<Endpoint>) -> Result<()> {
        let running = Running::start(prepared, &self.events).await?;
        let state = running.state();
        self.running = Some(running);
        let _ = self.runtime.send(endpoint).await;
        self.emit(Event::State(state)).await;
        Ok(())
    }

    async fn checked(&self, input: &Input, rendered: &Rendered) -> Result<Prepared> {
        let result = kernel::validate_rendered(input, rendered).await?;
        self.accept_validation(result).await
    }

    async fn accept_validation(&self, result: Validation) -> Result<Prepared> {
        self.diagnostics(LogStream::Stdout, &result.output.stdout)
            .await;
        self.diagnostics(LogStream::Stderr, &result.output.stderr)
            .await;
        result.prepared.context("sing-box check failed · 6 Logs")
    }

    async fn activate_executable(
        &mut self,
        input: &mut Input,
        path: PathBuf,
        config: Option<Rendered>,
    ) -> Result<()> {
        if config.is_none()
            && let Some(running) = &mut self.running
            && running.config.uses_executable(&path)
            && matches!(running.process.poll_exit(), Ok(None))
        {
            input.executable = Some(path);
            return Ok(());
        }
        let next = Input {
            executable: Some(path),
            ..input.clone()
        };
        let validation = match &config {
            Some(config) => kernel::validate_rendered(&next, config).await?,
            None => kernel::validate(&next).await?,
        };
        let prepared = self.accept_validation(validation).await?;
        let rendered = prepared.rendered().await?;
        self.emit(Event::State(KernelState::Starting)).await;
        let previous = match self.stop_running().await {
            Ok(previous) => previous,
            Err(error) => {
                self.emit(Event::State(KernelState::Failed)).await;
                return Err(error);
            }
        };

        let result = async {
            let mut running = Running::start(prepared, &self.events).await?;
            confirm_running(&mut running).await?;
            if config.is_some() {
                self.save_config(input, &rendered)?;
            }
            self.publish_running(running).await;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            if let Some(previous) = previous {
                let restored = async {
                    let mut running = Running::start(previous, &self.events).await?;
                    confirm_running(&mut running).await?;
                    self.publish_running(running).await;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                match restored {
                    Ok(()) => return Err(error.context("Previous sing-box restored")),
                    Err(rollback) => {
                        self.emit(Event::State(KernelState::Failed)).await;
                        return Err(error.context(format!(
                            "Could not restore previous sing-box: {rollback:#}"
                        )));
                    }
                }
            }
            self.emit(Event::State(KernelState::Failed)).await;
            return Err(error);
        }
        input.executable = next.executable;
        self.last_applied = Some(rendered);
        Ok(())
    }

    async fn publish_running(&mut self, running: Running) {
        let endpoint = running.config.endpoint().await.unwrap_or(None);
        let state = running.state();
        self.running = Some(running);
        let _ = self.runtime.send(endpoint).await;
        self.emit(Event::State(state)).await;
    }

    async fn apply_config(&mut self, input: &mut Input, rendered: Rendered) -> Result<()> {
        let prepared = self.checked(input, &rendered).await?;
        let was_running = self.running.is_some();
        let result = async {
            if was_running {
                self.replace_running(prepared, &rendered).await?;
            }
            self.save_config(input, &rendered)
        }
        .await;
        if let Err(error) = result {
            if was_running {
                let _ = self.stop().await;
                if let Some(previous) = &self.last_applied
                    && let Ok(prepared) = self.checked(input, previous).await
                {
                    let endpoint = prepared.endpoint().await.unwrap_or(None);
                    self.launch(prepared, endpoint).await?;
                    return Err(error.context("Previous configuration restored"));
                }
                self.emit(Event::State(KernelState::Failed)).await;
            }
            return Err(error);
        }

        self.last_applied = Some(rendered);
        Ok(())
    }

    fn save_config(&self, input: &mut Input, rendered: &Rendered) -> Result<()> {
        if let Some(previous) = &self.last_applied
            && previous.bytes != rendered.bytes
        {
            write_backup(input, previous)?;
        }
        write_atomic(
            &input.runtime.join("config.cwd"),
            &serde_json::to_vec(&rendered.working_dir)?,
        )?;
        let config = input.runtime.join("config.json");
        write_atomic(&config, &rendered.bytes)?;
        input.config = config;
        input.working_dir = Some(rendered.working_dir.clone());
        Ok(())
    }

    async fn replace_running(&mut self, prepared: Prepared, rendered: &Rendered) -> Result<()> {
        let endpoint = prepared.endpoint().await.unwrap_or(None);
        #[cfg(not(unix))]
        let _ = rendered;
        #[cfg(unix)]
        if let Some(running) = &mut self.running
            && running.config.can_reload(&prepared)
        {
            let credentials = prepared.log_credentials().await;
            *running
                .credentials
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = credentials;
            running.config.write_for_reload(&rendered.bytes)?;
            running.process.reload()?;
            confirm_running(running).await?;
            let _ = self.runtime.send(endpoint).await;
            return Ok(());
        }

        self.stop().await?;
        self.launch(prepared, endpoint).await?;
        if let Some(running) = &mut self.running {
            confirm_running(running).await?;
        }
        Ok(())
    }

    async fn validation_failed(&self, intent: Intent, message: String) {
        if self.running.is_none() && !matches!(intent, Intent::Check) {
            self.emit(Event::State(KernelState::Failed)).await;
        }
        self.notice(NoticeLevel::Error, message).await;
    }

    async fn poll_running(&mut self) {
        let Some(running) = &mut self.running else {
            return;
        };
        match running.process.poll_exit() {
            Ok(None) => {
                if Instant::now() >= running.next_memory {
                    let memory = running.process.resident_bytes();
                    running.next_memory = Instant::now() + Duration::from_secs(1);
                    self.emit(Event::Memory(memory)).await;
                }
            }
            Ok(Some(status)) => {
                let _ = self.runtime.send(None).await;
                if let Some(mut running) = self.running.take() {
                    running.logs.finish().await;
                }
                self.fail(anyhow::anyhow!("sing-box exited ({status})"))
                    .await;
            }
            Err(error) => {
                let _ = self.stop().await;
                self.fail(anyhow::Error::new(error).context("monitoring sing-box"))
                    .await;
            }
        }
    }

    async fn stop(&mut self) -> Result<()> {
        self.stop_running().await.map(|_| ())
    }

    async fn stop_running(&mut self) -> Result<Option<Prepared>> {
        let Some(mut running) = self.running.take() else {
            return Ok(None);
        };
        let _ = self.runtime.send(None).await;
        running.process.stop().await.context("stopping sing-box")?;
        running.logs.finish().await;
        Ok(Some(running.config))
    }

    async fn fail(&self, error: anyhow::Error) {
        self.emit(Event::State(KernelState::Failed)).await;
        self.notice(NoticeLevel::Error, format!("{error:#}")).await;
    }

    async fn diagnostics(&self, stream: LogStream, text: &str) {
        for line in text.lines() {
            self.emit(Event::Log(stream, line.to_owned())).await;
        }
    }

    async fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.emit(Event::Notice(level, message.into())).await;
    }

    async fn emit(&self, event: Event) {
        let _ = self.events.send(event).await;
    }
}

fn write_backup(input: &Input, previous: &Rendered) -> Result<()> {
    write_atomic(
        &input.runtime.join("config.last_good.cwd"),
        &serde_json::to_vec(&previous.working_dir)?,
    )?;
    write_atomic(
        &input.runtime.join("config.last_good.json"),
        &previous.bytes,
    )
}

async fn previous_config(input: &Input) -> Result<Rendered> {
    let bytes = fs::read(input.runtime.join("config.last_good.json"))
        .await
        .context("No previous validated configuration")?;
    let working_dir = fs::read(input.runtime.join("config.last_good.cwd")).await?;
    Ok(Rendered {
        bytes,
        working_dir: serde_json::from_slice(&working_dir)?,
    })
}

async fn confirm_running(running: &mut Running) -> Result<()> {
    if let Ok(status) = time::timeout(Duration::from_millis(700), running.process.wait()).await {
        anyhow::bail!(
            "sing-box exited while applying configuration ({}) · 6 Logs",
            status?
        );
    }
    Ok(())
}

async fn validated(preparation: &mut Option<Preparation>) -> (Intent, Result<Validation>) {
    match preparation {
        Some((intent, check)) => (*intent, check.await),
        None => pending().await,
    }
}

struct Running {
    process: Process,
    config: Prepared,
    logs: LogReaders,
    next_memory: Instant,
    since: Instant,
    #[cfg(unix)]
    credentials: Arc<std::sync::RwLock<Vec<String>>>,
}

impl Running {
    async fn start(config: Prepared, events: &mpsc::Sender<Event>) -> Result<Self> {
        let credentials = Arc::new(std::sync::RwLock::new(config.log_credentials().await));
        let mut process = config.start()?;
        let (stdout, stderr) = process.pipes().context("opening sing-box log streams")?;
        let logs = LogReaders {
            stdout: tokio::spawn(stream_logs(
                stdout,
                LogStream::Stdout,
                events.clone(),
                Arc::clone(&credentials),
            )),
            stderr: tokio::spawn(stream_logs(
                stderr,
                LogStream::Stderr,
                events.clone(),
                Arc::clone(&credentials),
            )),
        };
        Ok(Self {
            process,
            config,
            logs,
            next_memory: Instant::now(),
            since: Instant::now(),
            #[cfg(unix)]
            credentials,
        })
    }

    fn state(&self) -> KernelState {
        KernelState::Running {
            pid: self.process.id(),
            since: self.since,
        }
    }
}

struct LogReaders {
    stdout: JoinHandle<()>,
    stderr: JoinHandle<()>,
}

impl LogReaders {
    async fn finish(&mut self) {
        let _ = time::timeout(Duration::from_millis(500), async {
            let _ = tokio::join!(&mut self.stdout, &mut self.stderr);
        })
        .await;
    }
}

impl Drop for LogReaders {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
    }
}

async fn stream_logs(
    pipe: impl AsyncRead + Unpin,
    source: LogStream,
    events: mpsc::Sender<Event>,
    credentials: Arc<std::sync::RwLock<Vec<String>>>,
) {
    const MAX_CHUNK: u64 = 8192;
    let mut pipe = BufReader::new(pipe);
    let mut line = Vec::new();

    loop {
        line.clear();
        match (&mut pipe)
            .take(MAX_CHUNK)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) => return,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim_end_matches(['\r', '\n']);
                let text = kernel::redact(
                    text,
                    &credentials
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                if events.send(Event::Log(source, text)).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let message = format!("reading sing-box {source:?}: {error}");
                let _ = events
                    .send(Event::Notice(NoticeLevel::Warning, message))
                    .await;
                return;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod update_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn executable(directory: &Path, name: &str, check: i32, run: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(
            &path,
            format!("#!/bin/sh\ncase \"$1\" in\n check) exit {check} ;;\n run) {run} ;;\nesac\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[tokio::test]
    async fn kernel_update_checks_before_cutover_and_restores_on_startup_failure() {
        process::initialize().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let old = executable(directory.path(), "original", 0, "exec sleep 30");
        let invalid = executable(directory.path(), "invalid", 1, "exit 0");
        let crashing = executable(directory.path(), "crashing", 0, "exit 7");
        let new = executable(directory.path(), "new", 0, "exec sleep 30");
        let mut input = Input {
            executable: None,
            config: directory.path().join("config.json"),
            runtime: directory.path().to_path_buf(),
            working_dir: None,
        };
        let (events, _event_rx) = mpsc::channel(32);
        let (runtime, _runtime_rx) = mpsc::channel(16);
        let mut supervisor = Supervisor {
            events,
            running: None,
            runtime,
            last_applied: None,
        };
        supervisor
            .activate_executable(
                &mut input,
                old.clone(),
                Some(Rendered {
                    bytes: b"{}".to_vec(),
                    working_dir: directory.path().to_path_buf(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(fs::read(&input.config).unwrap(), b"{}");
        let original_pid = supervisor.running.as_ref().unwrap().process.id();
        supervisor
            .activate_executable(&mut input, old.clone(), None)
            .await
            .unwrap();
        assert_eq!(
            supervisor.running.as_ref().unwrap().process.id(),
            original_pid
        );
        assert!(
            supervisor
                .activate_executable(&mut input, invalid, None)
                .await
                .is_err()
        );
        assert_eq!(
            supervisor.running.as_ref().unwrap().process.id(),
            original_pid
        );

        let failure = supervisor
            .activate_executable(&mut input, crashing, None)
            .await
            .unwrap_err();
        assert!(format!("{failure:#}").contains("Previous sing-box restored"));
        assert_eq!(input.executable.as_ref(), Some(&old));
        let restored_pid = supervisor.running.as_ref().unwrap().process.id();
        assert_ne!(restored_pid, original_pid);

        supervisor
            .activate_executable(&mut input, new.clone(), None)
            .await
            .unwrap();
        assert_eq!(input.executable.as_ref(), Some(&new));
        assert_ne!(
            supervisor.running.as_ref().unwrap().process.id(),
            restored_pid
        );
        supervisor.stop().await.unwrap();
    }
}
