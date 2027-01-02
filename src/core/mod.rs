#[cfg(target_os = "linux")]
pub(crate) mod control;
mod kernel;
pub(crate) mod ownership;
mod process;
mod readiness;
mod transaction;
#[cfg(target_os = "linux")]
pub(crate) mod uninstall;

#[cfg(target_os = "linux")]
pub(crate) use readiness::{proc_socket_inodes, proc_tcp_listeners};
pub use transaction::FileUpdate;
pub(crate) use transaction::RAW_OVERLAY_BASE;
#[cfg(target_os = "linux")]
mod state;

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
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};

use crate::{
    clash_api::Endpoint,
    config::{Settings, profiles::Rendered},
};

use self::{
    kernel::{Input, Prepared, Validation},
    process::Process,
    readiness::Readiness,
    transaction::{Journal, Previous},
};

pub enum Command {
    Check,
    Start,
    Stop,
    Restart,
    ApplyAndStart(Rendered, Vec<FileUpdate>, oneshot::Sender<Result<()>>),
    ApplyTransaction(Rendered, Vec<FileUpdate>, oneshot::Sender<Result<()>>),
    Rollback(oneshot::Sender<Result<()>>),
    SetExecutable(Option<std::path::PathBuf>),
    ActivateExecutable {
        path: PathBuf,
        config: Option<Rendered>,
        updates: Vec<FileUpdate>,
        reply: oneshot::Sender<Result<()>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitMode {
    Detach,
    Stop,
}

pub struct Detached {
    pub pid: u32,
    pub ports: Vec<u16>,
}

#[derive(Clone, Copy, Debug)]
pub enum KernelState {
    Stopped,
    Starting,
    Running {
        pid: u32,
        since: Instant,
        attached: bool,
    },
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
    DetachAvailable(bool),
    RunningSummary(crate::config::summary::RunningSummary),
    Access {
        mixed: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
        tun: bool,
    },
    Version(String),
    State(KernelState),
    Memory(Option<u64>),
    CheckingConfig(bool),
    Log(LogStream, String),
    Notice(NoticeLevel, String),
    Failure(crate::diagnostic::Diagnostic),
}

pub async fn verify_kernel(path: &Path) -> Result<()> {
    executable_version(Some(path)).await.map(|_| ())
}

pub async fn executable_version(path: Option<&Path>) -> Result<String> {
    kernel::version(path).await
}

#[cfg(target_os = "linux")]
pub fn diagnostic_session(runtime: &Path) -> Result<Option<(u32, PathBuf, PathBuf)>> {
    Ok(verified_session(runtime)?
        .map(|(saved, process)| (process.id(), saved.executable, saved.config)))
}

pub async fn diagnostic_mixed_proxy(runtime: &Path) -> Option<std::net::SocketAddr> {
    #[cfg(target_os = "linux")]
    {
        let runtime = runtime.to_path_buf();
        let address = tokio::task::spawn_blocking(move || {
            let (saved, process) = verified_session(&runtime).ok()??;
            let bytes = std::fs::read(saved.config).ok()?;
            let config = kernel::read_native_json(&bytes)?;
            let address = readiness::local_mixed_listener(process.id(), &config).ok()??;
            process.alive().ok()?.then_some(address)
        })
        .await
        .ok()
        .flatten()?;
        tokio::net::TcpStream::connect(address).await.ok()?;
        Some(address)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = runtime;
        None
    }
}

#[cfg(target_os = "linux")]
fn verified_session(runtime: &Path) -> Result<Option<(state::CoreState, state::VerifiedProcess)>> {
    let runtime = match std::fs::canonicalize(runtime) {
        Ok(runtime) => runtime,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("resolving runtime directory"),
    };
    let Some(saved) = state::CoreState::load(&runtime)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        kernel::is_snapshot(&saved.config, &runtime),
        "invalid kernel configuration path in core_state.json"
    );
    let Some(process) = saved.identity.open(&saved.executable, &saved.config)? else {
        return Ok(None);
    };
    state::validate_snapshot(&saved.config)?;
    Ok(Some((saved, process)))
}

pub async fn preflight(
    executable: Option<&Path>,
    runtime: &Path,
    rendered: &Rendered,
) -> Result<()> {
    process::initialize()?;
    let input = Input {
        executable: executable.map(Path::to_path_buf),
        config: runtime.join("config.json"),
        runtime: runtime.to_path_buf(),
        working_dir: None,
    };
    let result = kernel::validate_rendered(&input, rendered).await?;
    if result.prepared.is_none() {
        let detail = result
            .output
            .failure_summary()
            .unwrap_or("no diagnostic output");
        anyhow::bail!(
            "sing-box check failed ({}) · {detail}",
            result.output.status
        );
    }
    Ok(())
}

#[cfg(test)]
pub async fn check_compiled(
    executable: std::path::PathBuf,
    runtime: std::path::PathBuf,
    rendered: Rendered,
) -> Result<()> {
    preflight(Some(&executable), &runtime, &rendered).await
}

pub struct Ready {
    pub rendered: Option<Rendered>,
    pub recovered: bool,
}

pub async fn run(
    settings: Settings,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    mut shutdown: mpsc::Receiver<ExitMode>,
    runtime: mpsc::Sender<Option<Endpoint>>,
    ready: oneshot::Sender<Ready>,
    config_restored: mpsc::UnboundedSender<Rendered>,
) -> Result<Option<Detached>> {
    process::initialize().context("initializing child process cleanup")?;
    #[cfg(target_os = "linux")]
    let _lock = state::RuntimeLock::acquire(&settings.runtime_dir)?;
    let (mut supervisor, input) =
        prepare_session(settings, events, runtime, ready, config_restored).await?;
    let exit = supervisor
        .drive(Arc::new(input), &mut commands, &mut shutdown)
        .await;
    supervisor.finish(exit).await
}

async fn prepare_session(
    mut settings: Settings,
    events: mpsc::Sender<Event>,
    runtime: mpsc::Sender<Option<Endpoint>>,
    ready: oneshot::Sender<Ready>,
    config_restored: mpsc::UnboundedSender<Rendered>,
) -> Result<(Supervisor, Input)> {
    #[cfg(target_os = "linux")]
    let runtime_dir = fs::canonicalize(&settings.runtime_dir)
        .await
        .context("resolving the kernel runtime directory")?;
    #[cfg(not(target_os = "linux"))]
    let runtime_dir = settings.runtime_dir.clone();
    let recovered = recover_pending(&runtime_dir, &settings).await?;
    if recovered {
        let explicit_path = settings
            .explicit_config
            .then(|| settings.config_path.clone());
        settings.reload()?;
        if let Some(path) = explicit_path {
            settings.config_path = path;
        }
    }
    let uses_runtime_config = settings.config_path == settings.runtime_dir.join("config.json");
    let working_dir = if uses_runtime_config {
        fs::read(settings.runtime_dir.join("config.cwd"))
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    } else {
        None
    };
    let management_paths = transaction::management_paths(&settings);
    let input = Input {
        executable: settings.sing_box,
        config: if uses_runtime_config {
            runtime_dir.join("config.json")
        } else {
            settings.config_path
        },
        runtime: runtime_dir,
        working_dir,
    };
    let mut supervisor = Supervisor {
        events,
        running: None,
        runtime,
        last_applied: None,
        recovery: None,
        config_restored: Some(config_restored),
        management_paths,
        #[cfg(target_os = "linux")]
        state_dir: Some(input.runtime.clone()),
    };
    #[cfg(target_os = "linux")]
    let (input, restored) = {
        let mut input = input;
        let restored = supervisor
            .reattach(&mut input, settings.explicit_config)
            .await?;
        (input, restored)
    };
    #[cfg(target_os = "linux")]
    if let Some(restored) = &restored {
        supervisor.last_applied = Some(restored.rendered.clone());
    }
    let _ = ready.send(Ready {
        rendered: supervisor.last_applied.clone(),
        recovered,
    });
    #[cfg(target_os = "linux")]
    if let Some(Restored {
        running, endpoint, ..
    }) = restored
    {
        let endpoint = match endpoint {
            Ok(endpoint) => endpoint,
            Err(error) => {
                supervisor
                    .notice(NoticeLevel::Warning, format!("Runtime API: {error}"))
                    .await;
                None
            }
        };
        supervisor.set_running(running, endpoint).await;
    }
    Ok((supervisor, input))
}

struct Supervisor {
    events: mpsc::Sender<Event>,
    running: Option<Running>,
    runtime: mpsc::Sender<Option<Endpoint>>,
    last_applied: Option<Rendered>,
    recovery: Option<(Instant, Previous)>,
    config_restored: Option<mpsc::UnboundedSender<Rendered>>,
    management_paths: [PathBuf; 4],
    #[cfg(target_os = "linux")]
    state_dir: Option<PathBuf>,
}

#[cfg(target_os = "linux")]
struct Restored {
    running: Running,
    rendered: Rendered,
    endpoint: Result<Option<Endpoint>>,
}

const ROLLBACK_WINDOW: Duration = Duration::from_secs(8);

struct Application {
    executable: Option<PathBuf>,
    updates: Vec<FileUpdate>,
    save: bool,
    launch: bool,
    hot_reload: bool,
    allow_rollback: bool,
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
    async fn finish(&mut self, mode: ExitMode) -> Result<Option<Detached>> {
        #[cfg(target_os = "linux")]
        if mode == ExitMode::Detach
            && let Some(running) = &mut self.running
            && let Some(state) = &running.saved
            && running.process.poll_exit()?.is_none()
        {
            return Ok(Some(Detached {
                pid: state.identity.pid,
                ports: state.ports.clone(),
            }));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = mode;
        self.stop().await?;
        Ok(None)
    }

    #[cfg(target_os = "linux")]
    async fn reattach(&self, input: &mut Input, explicit_config: bool) -> Result<Option<Restored>> {
        let Some(directory) = &self.state_dir else {
            return Ok(None);
        };
        let Some(saved) = state::CoreState::load(directory)? else {
            return Ok(None);
        };
        anyhow::ensure!(
            kernel::is_snapshot(&saved.config, directory),
            "invalid kernel configuration path in core_state.json"
        );
        let Some(process) = saved.identity.open(&saved.executable, &saved.config)? else {
            state::CoreState::clear(directory)?;
            KernelLogFiles::for_config(&saved.config).remove();
            let _ = remove_if_present(&saved.config);
            return Ok(None);
        };
        state::validate_snapshot(&saved.config)?;
        let mut running = Running::attach(process, saved, &self.events).await?;
        let rendered = running.config.rendered().await?;
        let current = input.runtime.join("config.json");
        if !explicit_config {
            if !input.config.try_exists()? {
                let changes = transaction::current(&input.runtime, &rendered)?.to_vec();
                let journal = Journal::begin(&input.runtime, &changes, None, false).await?;
                if let Err(error) = Journal::commit(&input.runtime, changes).await {
                    journal.restore().await?;
                    Journal::finish_restore(&input.runtime).await?;
                    return Err(error);
                }
                input.config = current;
                input.working_dir = Some(rendered.working_dir.clone());
            } else if fs::metadata(&current)
                .await
                .is_ok_and(|metadata| metadata.is_file())
                && fs::read(&current)
                    .await
                    .is_ok_and(|bytes| bytes == rendered.bytes)
            {
                input.config = current;
                input.working_dir = Some(rendered.working_dir.clone());
            }
        }
        if input.executable.is_none() {
            input.executable = Some(running.config.executable().to_path_buf());
        }
        let endpoint = running.config.endpoint().await;
        if running.process.poll_exit()?.is_some() {
            running.remove_state(directory)?;
            return Ok(None);
        }
        Ok(Some(Restored {
            running,
            rendered,
            endpoint,
        }))
    }

    async fn drive(
        &mut self,
        mut input: Arc<Input>,
        commands: &mut mpsc::Receiver<Command>,
        shutdown: &mut mpsc::Receiver<ExitMode>,
    ) -> ExitMode {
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
                biased;
                mode = shutdown.recv() => return mode.unwrap_or(ExitMode::Detach),
                result = &mut version, if version_pending => {
                    version_pending = false;
                    match result {
                        Ok(version) => self.emit(Event::Version(version)).await,
                        Err(error) => self.notice(NoticeLevel::Warning, format!("{error:#}")).await,
                    }
                }
                command = commands.recv() => {
                    // The service may have changed since the last UI refresh.
                    if matches!(command, Some(Command::Start | Command::Restart | Command::Stop))
                        && ownership::external_service().await != ownership::ExternalService::Inactive
                    {
                        self.notice(NoticeLevel::Warning,"Service control unavailable · F2 Doctor").await;
                        continue;
                    }
                    match command {
                        Some(Command::Stop) => {
                            self.cancel_validation(&mut preparation).await;
                            self.recovery = None;
                            match self.stop().await {
                                Ok(()) => {
                                    self.emit(Event::State(KernelState::Stopped)).await;
                                    self.notice(NoticeLevel::Info, "sing-box stopped").await;
                                }
                                Err(error) => self.fail(error).await,
                            }
                        }
                        Some(Command::ApplyAndStart(rendered, updates, response)) => {
                            self.cancel_validation(&mut preparation).await;
                            let result = self.apply_with_launch(Arc::make_mut(&mut input), rendered, updates, true).await;
                            let _ = response.send(result);
                        }
                        Some(Command::ApplyTransaction(rendered, updates, response)) => {
                            self.cancel_validation(&mut preparation).await;
                            let result = self.apply_config(Arc::make_mut(&mut input), rendered, updates).await;
                            let _ = response.send(result);
                        }
                        Some(Command::Rollback(response)) => {
                            self.cancel_validation(&mut preparation).await;
                            let input = Arc::make_mut(&mut input);
                            let result = match Previous::load(&input.runtime).await {
                                Ok(previous) => self.restore_previous(input, previous, self.running.is_some()).await,
                                Err(error) => Err(error),
                            };
                            let _ = response.send(result);
                        }
                        Some(Command::SetExecutable(path)) => {
                            self.cancel_validation(&mut preparation).await;
                            Arc::make_mut(&mut input).executable = path;
                            version = version_query(Arc::clone(&input));
                            version_pending = true;
                        }
                        Some(Command::ActivateExecutable { path, config, updates, reply }) => {
                            self.cancel_validation(&mut preparation).await;
                            let result = self.activate_executable(Arc::make_mut(&mut input), path, config, updates).await;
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
                                if matches!(intent, Intent::Check) {
                                    self.emit(Event::CheckingConfig(true)).await;
                                }
                            }
                        }
                        None => return ExitMode::Detach,
                    }
                }
                (intent, result) = validated(&mut preparation) => {
                    preparation = None;
                    self.apply(intent, result, Arc::make_mut(&mut input)).await;
                    if matches!(intent, Intent::Check) {
                        self.emit(Event::CheckingConfig(false)).await;
                    }
                }
                _ = pulse.tick(), if self.running.is_some() => self.poll_running(Arc::make_mut(&mut input)).await,
            }
        }
    }

    async fn cancel_validation(&self, preparation: &mut Option<Preparation>) {
        if let Some((Intent::Check, _)) = preparation.take() {
            self.emit(Event::CheckingConfig(false)).await;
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
        let checked = match result {
            Ok(checked) => self.accept_validation(checked).await,
            Err(error) => Err(error),
        };
        let prepared = match checked {
            Ok(prepared) => prepared,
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
        let configuration = match prepared.rendered().await {
            Ok(rendered) => rendered,
            Err(error) => {
                self.fail(error).await;
                return;
            }
        };
        let application = Application {
            executable: input.executable.clone(),
            updates: Vec::new(),
            save: false,
            launch: true,
            hot_reload: false,
            allow_rollback: true,
        };
        match self
            .apply_prepared(input, prepared, configuration, application)
            .await
        {
            Ok(()) => self.notice(NoticeLevel::Info, "sing-box started").await,
            Err(error) => {
                if self.running.is_none()
                    && input.config == input.runtime.join("config.json")
                    && let Ok(previous) = Previous::load(&input.runtime).await
                {
                    let detail = match self.restore_previous(input, previous, true).await {
                        Ok(()) => format!("{error:#} · Previous configuration restored"),
                        Err(rollback) => {
                            format!("{error:#}\nConfiguration rollback failed: {rollback:#}")
                        }
                    };
                    self.validation_failed(intent, detail).await;
                } else {
                    self.validation_failed(intent, format!("{error:#}")).await;
                }
            }
        }
    }

    async fn launch(&mut self, prepared: Prepared) -> Result<()> {
        let rendered = prepared.rendered().await?;
        let readiness = Readiness::from_config(&rendered.bytes)?;
        let mut running = Running::start(prepared, &self.events).await?;
        readiness.confirm(&mut running, None).await?;
        self.register(&mut running).await?;
        self.set_running(running, readiness.endpoint()).await;
        Ok(())
    }

    async fn checked(&self, input: &Input, rendered: &Rendered) -> Result<Prepared> {
        let result = kernel::validate_rendered(input, rendered).await?;
        self.accept_validation(result).await
    }

    async fn accept_validation(&self, result: Validation) -> Result<Prepared> {
        self.diagnostics(LogStream::Stdout, &result.output.stdout);
        self.diagnostics(LogStream::Stderr, &result.output.stderr);
        if result.output.has_deprecations() {
            self.notice(
                NoticeLevel::Warning,
                "sing-box reported deprecated configuration · 6 Logs",
            )
            .await;
        }
        result.prepared.with_context(|| {
            let detail = result
                .output
                .failure_summary()
                .unwrap_or("No diagnostic output");
            format!("sing-box check failed ({})\n{detail}", result.output.status)
        })
    }

    async fn activate_executable(
        &mut self,
        input: &mut Input,
        path: PathBuf,
        config: Option<Rendered>,
        updates: Vec<FileUpdate>,
    ) -> Result<()> {
        if config.is_none()
            && updates.is_empty()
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
        self.apply_prepared(
            input,
            prepared,
            rendered,
            Application {
                executable: next.executable,
                updates,
                save: config.is_some(),
                launch: true,
                hot_reload: false,
                allow_rollback: true,
            },
        )
        .await
    }

    async fn set_running(&mut self, running: Running, endpoint: Option<Endpoint>) {
        let state = running.state();
        self.running = Some(running);
        let _ = self.runtime.send(endpoint).await;
        self.emit(Event::State(state)).await;
        self.publish_access().await;
    }

    async fn publish_access(&self) {
        let Some(running) = &self.running else { return };
        #[cfg(target_os = "linux")]
        let can_detach = running.saved.is_some();
        #[cfg(not(target_os = "linux"))]
        let can_detach = false;
        self.emit(Event::DetachAvailable(can_detach)).await;
        let Ok(rendered) = running.config.rendered().await else {
            return;
        };
        let Some(config) = kernel::read_native_json(&rendered.bytes) else {
            return;
        };
        self.emit(Event::RunningSummary(
            crate::config::summary::RunningSummary::from_config(&config),
        ))
        .await;
        let tun = config["inbounds"]
            .as_array()
            .is_some_and(|list| list.iter().any(|i| i["type"] == "tun"));
        #[cfg(target_os = "linux")]
        let mixed = {
            let pid = running.process.id();
            tokio::task::spawn_blocking(move || readiness::access_addresses(pid, &config))
                .await
                .ok()
                .flatten()
        };
        #[cfg(not(target_os = "linux"))]
        let mixed = None;
        self.emit(Event::Access { mixed, tun }).await;
    }

    async fn register(&self, running: &mut Running) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(directory) = &self.state_dir {
            running.save_state(directory).await?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = running;
        Ok(())
    }

    async fn apply_config(
        &mut self,
        input: &mut Input,
        rendered: Rendered,
        updates: Vec<FileUpdate>,
    ) -> Result<()> {
        self.apply_with_launch(input, rendered, updates, self.running.is_some())
            .await
    }

    async fn apply_with_launch(
        &mut self,
        input: &mut Input,
        rendered: Rendered,
        updates: Vec<FileUpdate>,
        launch: bool,
    ) -> Result<()> {
        let prepared = self.checked(input, &rendered).await?;
        self.apply_prepared(
            input,
            prepared,
            rendered,
            Application {
                executable: input.executable.clone(),
                updates,
                save: true,
                launch,
                hot_reload: true,
                allow_rollback: true,
            },
        )
        .await
    }

    async fn apply_prepared(
        &mut self,
        input: &mut Input,
        prepared: Prepared,
        rendered: Rendered,
        application: Application,
    ) -> Result<()> {
        let Application {
            executable,
            updates,
            save,
            launch,
            hot_reload,
            allow_rollback,
        } = application;
        transaction::validate_management_updates(&updates, &self.management_paths)?;
        let previous_executable = self
            .running
            .as_ref()
            .map(|running| running.config.executable().to_path_buf())
            .or_else(|| input.executable.clone());
        let previous = match &self.last_applied {
            Some(previous) => {
                Some(Previous::capture(previous.clone(), previous_executable, &updates).await?)
            }
            None => None,
        };
        let changed = previous.as_ref().is_some_and(|previous| {
            previous.rendered.bytes != rendered.bytes
                || previous.rendered.working_dir != rendered.working_dir
                || executable != input.executable
                || !updates.is_empty()
        });
        let mut changes = updates;
        if save {
            changes.extend(transaction::current(&input.runtime, &rendered)?);
        }
        if changed
            && allow_rollback
            && let Some(previous) = &previous
        {
            changes.extend(previous.changes(&input.runtime)?);
        }
        let was_running = self.running.is_some();
        let readiness = Readiness::from_config(&rendered.bytes)?;
        #[cfg(target_os = "linux")]
        let incumbent = if hot_reload
            && launch
            && let Some(running) = &self.running
            && running.config.can_reload(&prepared)
        {
            readiness.before_reload(running.process.id()).await
        } else {
            None
        };
        #[cfg(not(target_os = "linux"))]
        let incumbent = {
            let _ = hot_reload;
            None
        };
        let in_place = incumbent.is_some();
        let snapshot = if in_place {
            self.running.as_ref().map(|running| running.config.path())
        } else {
            launch.then(|| prepared.path())
        };
        let journal = Journal::begin(&input.runtime, &changes, snapshot, in_place).await?;
        self.recovery = None;
        let result = async {
            if launch {
                #[cfg(target_os = "linux")]
                if let Some(incumbent) = &incumbent {
                    self.reload_in_place(&prepared, &rendered, &readiness, incumbent)
                        .await?;
                } else {
                    self.start_candidate(prepared, &readiness).await?;
                }
                #[cfg(not(target_os = "linux"))]
                self.start_candidate(prepared, &readiness).await?;
            }
            Journal::commit(&input.runtime, changes).await
        }
        .await;
        if let Err(error) = result {
            let restored = journal.restore().await;
            if launch {
                self.stop().await.with_context(|| {
                    format!("{error:#}\nConfiguration rollback failed while stopping candidate")
                })?;
            }
            restored.with_context(|| {
                format!("{error:#}\nConfiguration rollback failed while restoring files")
            })?;
            Journal::finish_restore(&input.runtime)
                .await
                .with_context(|| {
                    format!("{error:#}\nConfiguration rollback failed while finalizing journal")
                })?;
            if launch
                && was_running
                && let Some(previous) = previous
            {
                let result = async {
                    let prepared = self.checked(input, &previous.rendered).await?;
                    self.launch(prepared).await
                }
                .await;
                return match result {
                    Ok(()) => Err(error.context("Previous sing-box restored")),
                    Err(rollback) => {
                        self.emit(Event::State(KernelState::Failed)).await;
                        Err(error
                            .context(format!("Could not restore previous sing-box: {rollback:#}")))
                    }
                };
            }
            if launch {
                self.emit(Event::State(KernelState::Failed)).await;
            }
            return Err(error);
        }
        if save {
            input.config = input.runtime.join("config.json");
            input.working_dir = Some(rendered.working_dir.clone());
        }
        input.executable = executable;
        self.last_applied = Some(rendered.clone());
        self.configuration_restored(rendered.clone());
        if allow_rollback && launch {
            let fallback = if changed && was_running {
                previous
            } else if input.config == input.runtime.join("config.json") {
                Previous::load(&input.runtime)
                    .await
                    .ok()
                    .filter(|previous| {
                        previous.rendered.bytes != rendered.bytes
                            || previous.rendered.working_dir != rendered.working_dir
                    })
            } else {
                None
            };
            self.recovery = fallback.map(|previous| (Instant::now() + ROLLBACK_WINDOW, previous));
        }
        if launch && let Some(running) = &self.running {
            let _ = self.runtime.send(readiness.endpoint()).await;
            self.emit(Event::State(running.state())).await;
            self.publish_access().await;
        }
        Ok(())
    }

    async fn start_candidate(&mut self, prepared: Prepared, readiness: &Readiness) -> Result<()> {
        self.emit(Event::State(KernelState::Starting)).await;
        self.stop().await?;
        let mut running = Running::start(prepared, &self.events).await?;
        self.register(&mut running).await?;
        self.running = Some(running);
        if let Some(running) = &mut self.running {
            readiness.confirm(running, None).await?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn reload_in_place(
        &mut self,
        prepared: &Prepared,
        rendered: &Rendered,
        readiness: &Readiness,
        incumbent: &readiness::Sockets,
    ) -> Result<()> {
        let running = self
            .running
            .as_mut()
            .context("kernel stopped before reload")?;
        let mut credentials = running.config.log_credentials().await;
        credentials.extend(prepared.log_credentials().await);
        credentials.sort_unstable();
        credentials.dedup();
        *running
            .credentials
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = credentials;
        running.config.write_for_reload(&rendered.bytes).await?;
        running.process.reload()?;
        readiness.confirm(running, Some(incumbent)).await?;
        if let Some(directory) = &self.state_dir {
            running.save_state(directory).await?;
        }
        Ok(())
    }

    async fn restore_previous(
        &mut self,
        input: &mut Input,
        previous: Previous,
        launch: bool,
    ) -> Result<()> {
        transaction::validate_management_updates(&previous.metadata.files, &self.management_paths)?;
        let restored = Input {
            executable: previous
                .metadata
                .executable
                .or_else(|| input.executable.clone()),
            ..input.clone()
        };
        let prepared = self.checked(&restored, &previous.rendered).await?;
        self.apply_prepared(
            input,
            prepared,
            previous.rendered,
            Application {
                executable: restored.executable,
                updates: previous.metadata.files,
                save: true,
                launch,
                hot_reload: true,
                allow_rollback: false,
            },
        )
        .await?;
        Ok(())
    }

    fn configuration_restored(&self, rendered: Rendered) {
        if let Some(sender) = &self.config_restored {
            let _ = sender.send(rendered);
        }
    }

    async fn validation_failed(&self, intent: Intent, message: String) {
        if self.running.is_none() && !matches!(intent, Intent::Check) {
            self.emit(Event::State(KernelState::Failed)).await;
        }
        let operation = match intent {
            Intent::Check => "Validate configuration",
            Intent::Start => "Start kernel",
            Intent::Restart => "Restart kernel",
        };
        self.emit(Event::Failure(crate::diagnostic::Diagnostic::new(
            operation,
            "Configuration",
            &message,
        )))
        .await;
    }

    async fn poll_running(&mut self, input: &mut Input) {
        let Some(running) = &mut self.running else {
            return;
        };
        match running.process.poll_exit() {
            Ok(None) => {
                if self
                    .recovery
                    .as_ref()
                    .is_some_and(|(deadline, _)| Instant::now() > *deadline)
                {
                    self.recovery = None;
                }
                if Instant::now() >= running.next_memory {
                    let memory = running.process.resident_bytes();
                    running.next_memory = Instant::now() + Duration::from_secs(1);
                    self.emit(Event::Memory(memory)).await;
                }
            }
            Ok(Some(status)) => {
                let _ = self.runtime.send(None).await;
                if let Some(mut running) = self.running.take() {
                    #[cfg(target_os = "linux")]
                    if let Some(directory) = &self.state_dir
                        && let Err(error) = running.remove_state(directory)
                    {
                        self.notice(NoticeLevel::Warning, format!("{error:#}"))
                            .await;
                    }
                    running.logs.finish().await;
                }
                let error = anyhow::anyhow!("sing-box exited ({status})");
                if let Some((deadline, previous)) = self.recovery.take()
                    && Instant::now() <= deadline
                {
                    match self.restore_previous(input, previous, true).await {
                        Ok(()) => {
                            self.validation_failed(
                                Intent::Start,
                                format!("{error} · Previous configuration restored"),
                            )
                            .await
                        }
                        Err(rollback) => {
                            self.fail(
                                error.context(format!(
                                    "Configuration rollback failed: {rollback:#}"
                                )),
                            )
                            .await
                        }
                    }
                } else {
                    self.fail(error).await;
                }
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
        if let Err(error) = running.process.stop().await {
            self.running = Some(running);
            return Err(error).context("stopping sing-box");
        }
        #[cfg(target_os = "linux")]
        if let Some(directory) = &self.state_dir {
            running.remove_state(directory)?;
        }
        running.logs.finish().await;
        Ok(Some(running.config))
    }

    async fn fail(&self, error: anyhow::Error) {
        self.emit(Event::State(KernelState::Failed)).await;
        self.emit(Event::Failure(crate::diagnostic::Diagnostic::new(
            "Kernel",
            "Runtime",
            &format!("{error:#}"),
        )))
        .await;
    }

    fn diagnostics(&self, stream: LogStream, text: &str) {
        for line in text.lines() {
            if !offer_log(&self.events, stream, line.to_owned()) {
                break;
            }
        }
    }

    async fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.emit(Event::Notice(level, message.into())).await;
    }

    async fn emit(&self, event: Event) {
        let _ = self.events.send(event).await;
    }
}

async fn recover_pending(runtime: &Path, settings: &Settings) -> Result<bool> {
    let Some(journal) = Journal::recover(runtime, settings).await? else {
        return Ok(false);
    };
    #[cfg(target_os = "linux")]
    let mut reload = None;
    #[cfg(target_os = "linux")]
    if let Some(snapshot) = &journal.snapshot
        && let Some(saved) = state::CoreState::load(runtime)?
        && &saved.config == snapshot
        && let Some(process) = saved.identity.open(&saved.executable, snapshot)?
    {
        if journal.in_place {
            reload = Some(process);
        } else {
            RunningProcess::Attached(process).stop().await?;
            state::CoreState::clear(runtime)?;
            KernelLogFiles::for_config(snapshot).remove();
            remove_if_present(snapshot)?;
        }
    }
    journal.restore().await?;
    #[cfg(target_os = "linux")]
    if let Some(process) = reload {
        signal_if_alive(&process, libc::SIGHUP)?;
    }
    Journal::finish_restore(runtime).await?;
    Ok(true)
}

fn offer_log(events: &mpsc::Sender<Event>, source: LogStream, mut text: String) -> bool {
    const MAX_LOG_BYTES: usize = 8192;
    if events.is_closed() {
        return false;
    }
    if events.capacity() <= (events.max_capacity() / 4).min(16) {
        return true;
    }
    if text.len() > MAX_LOG_BYTES {
        text.truncate(text.floor_char_boundary(MAX_LOG_BYTES - 3));
        text.push('…');
    }
    !matches!(
        events.try_send(Event::Log(source, text)),
        Err(mpsc::error::TrySendError::Closed(_))
    )
}

async fn validated(preparation: &mut Option<Preparation>) -> (Intent, Result<Validation>) {
    match preparation {
        Some((intent, check)) => (*intent, check.await),
        None => pending().await,
    }
}

struct Running {
    process: RunningProcess,
    config: Prepared,
    logs: KernelLogs,
    next_memory: Instant,
    since: Instant,
    #[cfg(target_os = "linux")]
    saved: Option<state::CoreState>,
    #[cfg(target_os = "linux")]
    attached: bool,
    #[cfg(target_os = "linux")]
    credentials: Arc<std::sync::RwLock<Vec<String>>>,
}

enum RunningProcess {
    Child(Process),
    #[cfg(target_os = "linux")]
    Attached(state::VerifiedProcess),
}

enum KernelExit {
    Child(std::process::ExitStatus),
    #[cfg(target_os = "linux")]
    Attached,
}

impl std::fmt::Display for KernelExit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Child(status) => status.fmt(formatter),
            #[cfg(target_os = "linux")]
            Self::Attached => formatter.write_str("exit status unavailable"),
        }
    }
}

impl RunningProcess {
    fn id(&self) -> u32 {
        match self {
            Self::Child(process) => process.id(),
            #[cfg(target_os = "linux")]
            Self::Attached(process) => process.id(),
        }
    }

    fn resident_bytes(&self) -> Option<u64> {
        match self {
            Self::Child(process) => process.resident_bytes(),
            #[cfg(target_os = "linux")]
            Self::Attached(process) => process.resident_bytes(),
        }
    }

    fn poll_exit(&mut self) -> std::io::Result<Option<KernelExit>> {
        match self {
            Self::Child(process) => Ok(process.poll_exit()?.map(KernelExit::Child)),
            #[cfg(target_os = "linux")]
            Self::Attached(process) => Ok((!process.alive()?).then_some(KernelExit::Attached)),
        }
    }

    async fn wait(&mut self) -> std::io::Result<KernelExit> {
        match self {
            Self::Child(process) => Ok(KernelExit::Child(process.wait().await?)),
            #[cfg(target_os = "linux")]
            Self::Attached(_) => loop {
                if let Some(status) = self.poll_exit()? {
                    return Ok(status);
                }
                time::sleep(Duration::from_millis(25)).await;
            },
        }
    }

    async fn stop(&mut self) -> std::io::Result<()> {
        match self {
            Self::Child(process) => process.stop().await,
            #[cfg(target_os = "linux")]
            Self::Attached(process) => {
                signal_if_alive(process, libc::SIGTERM)?;
                if let Ok(result) = time::timeout(Duration::from_secs(2), self.wait()).await {
                    return result.map(|_| ());
                }
                let Self::Attached(process) = self else {
                    unreachable!()
                };
                signal_if_alive(process, libc::SIGKILL)?;
                time::timeout(Duration::from_secs(2), self.wait())
                    .await?
                    .map(|_| ())
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn reload(&mut self) -> std::io::Result<()> {
        match self {
            Self::Child(process) => process.reload(),
            #[cfg(target_os = "linux")]
            Self::Attached(process) => process.signal(libc::SIGHUP),
        }
    }
}

#[cfg(target_os = "linux")]
fn signal_if_alive(process: &state::VerifiedProcess, signal: i32) -> std::io::Result<()> {
    match process.signal(signal) {
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "linux")]
fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(target_os = "linux")]
fn runtime_details(bytes: &[u8]) -> (Option<serde_json::Value>, Vec<u16>) {
    let Some(config) = kernel::read_native_json(bytes) else {
        return (None, Vec::new());
    };
    let api = config.pointer("/experimental/clash_api").and_then(|api| {
        let controller = api.get("external_controller")?.as_str()?;
        let mut saved = serde_json::json!({"external_controller": controller});
        if let Some(secret) = api.get("secret").and_then(serde_json::Value::as_str) {
            saved["secret"] = secret.into();
        }
        Some(saved)
    });
    let mut ports: Vec<_> = config["inbounds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|inbound| u16::try_from(inbound["listen_port"].as_u64()?).ok())
        .filter(|port| *port != 0)
        .collect();
    if let Some(port) = api
        .as_ref()
        .and_then(|api| api["external_controller"].as_str())
        .and_then(|controller| controller.rsplit_once(':'))
        .and_then(|(_, port)| port.parse().ok())
        .filter(|port| *port != 0)
    {
        ports.push(port);
    }
    ports.sort_unstable();
    ports.dedup();
    (api, ports)
}

#[cfg(target_os = "linux")]
fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(target_os = "linux")]
struct KernelLogFiles {
    stdout: PathBuf,
    stderr: PathBuf,
}

#[cfg(target_os = "linux")]
impl KernelLogFiles {
    fn for_config(config: &Path) -> Self {
        Self {
            stdout: config.with_extension("stdout.log"),
            stderr: config.with_extension("stderr.log"),
        }
    }

    fn create(&self) -> Result<(std::fs::File, std::fs::File)> {
        use std::os::unix::fs::OpenOptionsExt;
        let open = |path| {
            std::fs::OpenOptions::new()
                .create_new(true)
                .append(true)
                .mode(0o600)
                .open(path)
        };
        let stdout = open(&self.stdout).context("opening kernel stdout log")?;
        match open(&self.stderr) {
            Ok(stderr) => Ok((stdout, stderr)),
            Err(error) => {
                let _ = remove_if_present(&self.stdout);
                Err(error).context("opening kernel stderr log")
            }
        }
    }

    fn remove(&self) {
        let _ = remove_if_present(&self.stdout);
        let _ = remove_if_present(&self.stderr);
    }

    fn follow(
        self,
        events: &mpsc::Sender<Event>,
        credentials: &Arc<std::sync::RwLock<Vec<String>>>,
    ) -> KernelLogs {
        let spawn = |path, source| {
            tokio::spawn(follow_log(
                path,
                source,
                events.clone(),
                credentials.clone(),
            ))
        };
        KernelLogs {
            stdout: spawn(self.stdout.clone(), LogStream::Stdout),
            stderr: spawn(self.stderr.clone(), LogStream::Stderr),
            files: self,
            cleanup: true,
        }
    }
}

#[cfg(target_os = "linux")]
async fn follow_log(
    path: PathBuf,
    source: LogStream,
    events: mpsc::Sender<Event>,
    credentials: Arc<std::sync::RwLock<Vec<String>>>,
) {
    use tokio::io::AsyncSeekExt;

    let result = async {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .await?;
        let metadata = file.metadata().await?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("expected a regular kernel log file"));
        }
        let length = metadata.len();
        file.seek(std::io::SeekFrom::Start(length.saturating_sub(64 * 1024)))
            .await?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            if (&mut reader)
                .take(8192)
                .read_until(b'\n', &mut line)
                .await?
                == 0
            {
                time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            let text = kernel::redact(
                text.trim_end_matches(['\r', '\n']),
                &credentials
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            if !offer_log(&events, source, text) {
                return Ok::<_, std::io::Error>(());
            }
        }
    }
    .await;
    if let Err(error) = result {
        let _ = events
            .send(Event::Notice(
                NoticeLevel::Warning,
                format!("reading sing-box {source:?}: {error}"),
            ))
            .await;
    }
}

impl Running {
    async fn start(config: Prepared, events: &mpsc::Sender<Event>) -> Result<Self> {
        let credentials = Arc::new(std::sync::RwLock::new(config.log_credentials().await));
        #[cfg(target_os = "linux")]
        let (config, process, logs) = {
            let (config, process, files) = tokio::task::spawn_blocking(move || {
                let files = KernelLogFiles::for_config(config.path());
                let (stdout, stderr) = files.create()?;
                match config.start(stdout, stderr) {
                    Ok(process) => Ok((config, process, files)),
                    Err(error) => {
                        files.remove();
                        Err(error)
                    }
                }
            })
            .await??;
            let logs = files.follow(events, &credentials);
            (config, process, logs)
        };
        #[cfg(not(target_os = "linux"))]
        let (config, process, logs) = {
            let (config, mut process) = tokio::task::spawn_blocking(move || -> Result<_> {
                let process = config.start()?;
                Ok((config, process))
            })
            .await??;
            let (stdout, stderr) = process.pipes().context("opening sing-box log streams")?;
            let logs = KernelLogs {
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
            (config, process, logs)
        };
        Ok(Self {
            process: RunningProcess::Child(process),
            config,
            logs,
            next_memory: Instant::now(),
            since: Instant::now(),
            #[cfg(target_os = "linux")]
            saved: None,
            #[cfg(target_os = "linux")]
            attached: false,
            #[cfg(target_os = "linux")]
            credentials,
        })
    }

    #[cfg(target_os = "linux")]
    async fn attach(
        process: state::VerifiedProcess,
        saved: state::CoreState,
        events: &mpsc::Sender<Event>,
    ) -> Result<Self> {
        let config = Prepared::attach(
            saved.executable.clone(),
            saved.working_dir.clone(),
            saved.config.clone(),
        )?;
        let credentials = Arc::new(std::sync::RwLock::new(config.log_credentials().await));
        let seconds = unix_seconds().saturating_sub(saved.started_at);
        let mut logs = KernelLogFiles::for_config(config.path()).follow(events, &credentials);
        logs.cleanup = false;
        let now = Instant::now();
        Ok(Self {
            process: RunningProcess::Attached(process),
            config,
            logs,
            next_memory: now,
            since: now.checked_sub(Duration::from_secs(seconds)).unwrap_or(now),
            saved: Some(saved),
            attached: true,
            credentials,
        })
    }

    #[cfg(target_os = "linux")]
    async fn save_state(&mut self, directory: &Path) -> Result<()> {
        let (api, ports) = runtime_details(&self.config.rendered().await?.bytes);
        let mut saved = if let Some(saved) = self.saved.clone() {
            saved
        } else {
            let executable = self.config.executable().to_path_buf();
            let config = self.config.path().to_path_buf();
            let pid = self.process.id();
            let retry_until = Instant::now() + Duration::from_millis(350);
            let identity = loop {
                let executable = executable.clone();
                let config = config.clone();
                let result = tokio::task::spawn_blocking(move || {
                    state::Identity::capture(pid, &executable, &config)
                })
                .await?;
                match result {
                    Ok(identity) => break identity,
                    Err(error) if Instant::now() >= retry_until => return Err(error),
                    Err(error) => {
                        if self.process.poll_exit()?.is_some() {
                            return Err(error);
                        }
                        time::sleep(Duration::from_millis(25)).await;
                    }
                }
            };
            state::CoreState {
                identity,
                executable,
                config,
                working_dir: self.config.working_dir().to_path_buf(),
                started_at: unix_seconds().saturating_sub(self.since.elapsed().as_secs()),
                api: None,
                ports: Vec::new(),
            }
        };
        saved.api = api;
        saved.ports = ports;
        let directory = directory.to_path_buf();
        self.saved = Some(
            tokio::task::spawn_blocking(move || -> Result<_> {
                saved.save(&directory)?;
                Ok(saved)
            })
            .await??,
        );
        self.config.preserve(true);
        self.logs.cleanup = false;
        if let RunningProcess::Child(process) = &mut self.process {
            process.preserve_on_drop();
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn remove_state(&mut self, directory: &Path) -> Result<()> {
        if self.saved.take().is_some() {
            state::CoreState::clear(directory)?;
            self.config.preserve(false);
            self.logs.cleanup = true;
        }
        Ok(())
    }

    fn state(&self) -> KernelState {
        KernelState::Running {
            pid: self.process.id(),
            since: self.since,
            #[cfg(target_os = "linux")]
            attached: self.attached,
            #[cfg(not(target_os = "linux"))]
            attached: false,
        }
    }
}

struct KernelLogs {
    stdout: JoinHandle<()>,
    stderr: JoinHandle<()>,
    #[cfg(target_os = "linux")]
    files: KernelLogFiles,
    #[cfg(target_os = "linux")]
    cleanup: bool,
}

impl KernelLogs {
    async fn finish(&mut self) {
        #[cfg(target_os = "linux")]
        {
            // Readers follow regular files, so they are cancelled when this guard is dropped.
            time::sleep(Duration::from_millis(120)).await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = time::timeout(Duration::from_millis(500), async {
            let _ = tokio::join!(&mut self.stdout, &mut self.stderr);
        })
        .await;
    }
}

impl Drop for KernelLogs {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
        #[cfg(target_os = "linux")]
        if self.cleanup {
            self.files.remove();
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn stream_logs(
    pipe: impl tokio::io::AsyncRead + Unpin,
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
                if !offer_log(&events, source, text) {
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
    async fn check_activity_ends_on_success_failure_and_cancellation() {
        process::initialize().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let config = dir.join("config.json");
        fs::write(&config, "{}").unwrap();
        let check = dir.join("sing-box");
        fs::write(&check, "#!/bin/sh\ncase \"$1\" in\n check) exit 0 ;;\n version) echo 'sing-box version 1.14.10' ;;\nesac\n").unwrap();
        fs::set_permissions(&check, fs::Permissions::from_mode(0o700)).unwrap();
        let (commands, mut requests) = mpsc::channel(8);
        let (shutdown, mut exiting) = mpsc::channel(1);
        let (events, mut activity) = mpsc::channel(32);
        let (runtime, _lifecycle) = mpsc::channel(1);
        let mut supervisor = Supervisor {
            events,
            runtime,
            running: None,
            last_applied: None,
            recovery: None,
            config_restored: None,
            management_paths: [
                dir.join("settings.toml"),
                dir.join("profiles/.active.toml"),
                dir.join(RAW_OVERLAY_BASE),
                dir.join("subscriptions.json"),
            ],
            #[cfg(target_os = "linux")]
            state_dir: None,
        };
        let input = Arc::new(Input {
            executable: Some(check),
            config,
            runtime: dir.to_owned(),
            working_dir: None,
        });
        let worker = async move { supervisor.drive(input, &mut requests, &mut exiting).await };
        let check = async {
            for (replacement, expected) in [
                (None, Some("passed")),
                (Some(executable(dir, "fails", 1, "exit 0")), Some("failed")),
                (Some(executable(dir, "cancel", 0, "exit 0")), None),
            ] {
                if let Some(path) = replacement {
                    if expected.is_none() {
                        fs::write(&path, "#!/bin/sh\n[ \"$1\" != check ] || exec sleep 30\n")
                            .unwrap();
                    }
                    commands
                        .send(Command::SetExecutable(Some(path)))
                        .await
                        .unwrap();
                }
                commands.send(Command::Check).await.unwrap();
                while !matches!(activity.recv().await.unwrap(), Event::CheckingConfig(true)) {}
                if expected.is_none() {
                    commands.send(Command::Stop).await.unwrap();
                }
                let mut result_seen = false;
                loop {
                    match activity.recv().await.unwrap() {
                        Event::CheckingConfig(false) => break,
                        Event::Failure(diagnostic) => {
                            assert_eq!(diagnostic.operation, "Validate configuration");
                            assert_eq!(diagnostic.stage, "sing-box check");
                            result_seen |=
                                expected.is_some_and(|label| diagnostic.details.contains(label));
                        }
                        Event::Notice(_, message) => {
                            result_seen |= expected.is_some_and(|label| message.contains(label));
                        }
                        _ => {}
                    }
                }
                assert_eq!(result_seen, expected.is_some());
            }
            shutdown.send(ExitMode::Stop).await.unwrap();
        };
        time::timeout(Duration::from_secs(5), async {
            tokio::join!(worker, check)
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn new_supervisor(directory: &Path) -> Supervisor {
        let (events, _) = mpsc::channel(32);
        let (runtime, _) = mpsc::channel(16);
        Supervisor {
            events,
            running: None,
            runtime,
            last_applied: None,
            recovery: None,
            config_restored: None,
            management_paths: [
                directory.join("settings.toml"),
                directory.join("profiles/.active.toml"),
                directory.join(RAW_OVERLAY_BASE),
                directory.join("subscriptions.json"),
            ],
            state_dir: Some(directory.to_path_buf()),
        }
    }

    #[cfg(target_os = "linux")]
    async fn start_managed(directory: &Path) -> (Supervisor, Input) {
        process::initialize().unwrap();
        let path = executable(directory, "sing-box", 0, "while :; do sleep 0.05; done");
        let mut input = Input {
            executable: None,
            config: directory.join("config.json"),
            runtime: directory.to_path_buf(),
            working_dir: None,
        };
        let mut supervisor = new_supervisor(directory);
        supervisor
            .activate_executable(
                &mut input,
                path,
                Some(Rendered {
                    bytes: b"{/* Native input can include comments. */}".to_vec(),
                    working_dir: directory.to_path_buf(),
                }),
                Vec::new(),
            )
            .await
            .unwrap();
        (supervisor, input)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detach_keeps_the_kernel_and_stop_after_reattach_clears_its_state() {
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(directory.path()).unwrap();
        let (mut supervisor, mut input) = start_managed(&dir).await;
        let detached = supervisor.finish(ExitMode::Detach).await.unwrap().unwrap();
        let saved = state::CoreState::load(&dir).unwrap().unwrap();

        // Retain the original child handle so the test can reap it after stopping via pidfd.
        let mut child = supervisor.running.take().unwrap().process;
        let mut reopened = new_supervisor(&dir);
        let restored = reopened.reattach(&mut input, false).await;
        let outcome = match restored {
            Ok(Some(restored)) => {
                let state = restored.running.state();
                let endpoint = restored.endpoint.unwrap();
                reopened
                    .set_running(restored.running, endpoint.clone())
                    .await;
                Some((state, endpoint, reopened.finish(ExitMode::Stop).await))
            }
            _ => None,
        };
        child.stop().await.unwrap();

        let (kernel, endpoint, stopped) = outcome.expect("reattach to the existing kernel");
        assert!(
            matches!(kernel, KernelState::Running { pid, attached: true, .. } if pid == detached.pid)
        );
        assert_eq!(detached.pid, saved.identity.pid);
        assert!(detached.ports.is_empty());
        assert!(endpoint.is_none());
        assert!(stopped.unwrap().is_none());
        assert!(state::CoreState::load(&dir).unwrap().is_none());
        assert!(!saved.config.exists());
        assert!(input.config.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reattach_removes_stale_snapshot_without_touching_the_current_config() {
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(directory.path()).unwrap();
        let (mut supervisor, mut input) = start_managed(&dir).await;
        let saved = state::CoreState::load(&dir).unwrap().unwrap();
        let logs = KernelLogFiles::for_config(&saved.config);
        supervisor
            .running
            .as_mut()
            .unwrap()
            .process
            .stop()
            .await
            .unwrap();
        drop(supervisor);
        assert!(saved.config.exists());
        assert!(logs.stdout.exists());
        assert!(logs.stderr.exists());

        let reopened = new_supervisor(&dir);
        assert!(
            reopened
                .reattach(&mut input, false)
                .await
                .unwrap()
                .is_none()
        );
        assert!(state::CoreState::load(&dir).unwrap().is_none());
        assert!(!saved.config.exists());
        assert!(!logs.stdout.exists());
        assert!(!logs.stderr.exists());
        assert!(input.config.exists());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unwinding_the_supervisor_preserves_a_managed_kernel() {
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(directory.path()).unwrap();
        let (supervisor, mut input) = start_managed(&dir).await;
        let pid = supervisor.running.as_ref().unwrap().process.id();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _supervisor = supervisor;
            panic!("test panic while the kernel is running");
        }));
        let mut reopened = new_supervisor(&dir);
        let became_attached =
            if let Some(restored) = reopened.reattach(&mut input, false).await.unwrap() {
                reopened.running = Some(restored.running);
                reopened.finish(ExitMode::Stop).await.unwrap();
                true
            } else {
                false
            };

        // Reap the test's child after its pidfd has observed exit.
        let pid = i32::try_from(pid).unwrap();
        // SAFETY: pid is our own child, and waitpid may discard its exit status.
        let reaped = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(reaped, pid);
        assert!(unwound.is_err());
        assert!(became_attached);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unwritten_listener_preserves_committed_metadata_and_restores_running_config() {
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(directory.path()).unwrap();
        let (mut supervisor, mut input) = start_managed(&dir).await;
        let initial = fs::read(&input.config).unwrap();
        let metadata = dir.join("settings.toml");
        fs::write(&metadata, "old").unwrap();
        // A responsive port from another process cannot prove the candidate owns its listener.
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = occupied.local_addr().unwrap().port();
        let rendered = Rendered {
            bytes: format!(
                r#"{{"inbounds":[{{"type":"mixed","listen":"127.0.0.1","listen_port":{port}}}]}}"#
            )
            .into_bytes(),
            working_dir: dir.clone(),
        };

        let error = supervisor
            .apply_config(
                &mut input,
                rendered,
                vec![FileUpdate {
                    path: metadata.clone(),
                    bytes: Some(b"new".to_vec()),
                }],
            )
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("readiness check timed out"));
        assert!(supervisor.running.is_some());
        assert_eq!(fs::read(&input.config).unwrap(), initial);
        assert_eq!(fs::read(metadata).unwrap(), b"old");
        assert!(!dir.join("config.pending.json").exists());
        supervisor.finish(ExitMode::Stop).await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn early_exit_after_readiness_rolls_back_config_and_metadata_once() {
        process::initialize().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(directory.path()).unwrap();
        let path = executable(
            &dir,
            "sing-box",
            0,
            r#"if grep -q bad "$3"; then sleep 1.2; exit 7; fi; while :; do sleep 0.05; done"#,
        );
        let mut supervisor = new_supervisor(&dir);
        let mut input = Input {
            executable: None,
            config: dir.join("config.json"),
            runtime: dir.clone(),
            working_dir: None,
        };
        let original = Rendered {
            bytes: b"{}".to_vec(),
            working_dir: dir.clone(),
        };
        let preferences = dir.join("settings.toml");
        fs::write(&preferences, "old").unwrap();
        supervisor
            .activate_executable(&mut input, path, Some(original.clone()), vec![])
            .await
            .unwrap();
        supervisor.stop().await.unwrap();
        let candidate = Rendered {
            bytes: br#"{"tag":"bad"}"#.to_vec(),
            working_dir: dir.clone(),
        };
        supervisor
            .apply_config(
                &mut input,
                candidate,
                vec![FileUpdate {
                    path: preferences.clone(),
                    bytes: Some(b"new".to_vec()),
                }],
            )
            .await
            .unwrap();
        let checked = kernel::validate(&input).await;
        supervisor.apply(Intent::Start, checked, &mut input).await;
        let candidate_pid = supervisor.running.as_ref().unwrap().process.id();
        assert_eq!(fs::read(&preferences).unwrap(), b"new");

        time::timeout(Duration::from_secs(4), async {
            loop {
                supervisor.poll_running(&mut input).await;
                if supervisor
                    .running
                    .as_ref()
                    .is_none_or(|running| running.process.id() != candidate_pid)
                {
                    break;
                }
                time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        assert!(supervisor.running.is_some());
        assert!(supervisor.recovery.is_none());
        assert_eq!(fs::read(&input.config).unwrap(), original.bytes);
        assert_eq!(input.working_dir.as_ref(), Some(&original.working_dir));
        assert_eq!(fs::read(preferences).unwrap(), b"old");
        assert!(!dir.join("config.pending.json").exists());
        supervisor.finish(ExitMode::Stop).await.unwrap();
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
            recovery: None,
            config_restored: None,
            management_paths: [
                directory.path().join("settings.toml"),
                directory.path().join("profiles/.active.toml"),
                directory.path().join(RAW_OVERLAY_BASE),
                directory.path().join("subscriptions.json"),
            ],
            #[cfg(target_os = "linux")]
            state_dir: None,
        };
        supervisor
            .activate_executable(
                &mut input,
                old.clone(),
                Some(Rendered {
                    bytes: b"{}".to_vec(),
                    working_dir: directory.path().to_path_buf(),
                }),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(fs::read(&input.config).unwrap(), b"{}");
        let original_pid = supervisor.running.as_ref().unwrap().process.id();
        supervisor
            .activate_executable(&mut input, old.clone(), None, Vec::new())
            .await
            .unwrap();
        assert_eq!(
            supervisor.running.as_ref().unwrap().process.id(),
            original_pid
        );
        assert!(
            supervisor
                .activate_executable(&mut input, invalid, None, Vec::new())
                .await
                .is_err()
        );
        assert_eq!(
            supervisor.running.as_ref().unwrap().process.id(),
            original_pid
        );

        let failure = supervisor
            .activate_executable(&mut input, crashing, None, Vec::new())
            .await
            .unwrap_err();
        assert!(format!("{failure:#}").contains("Previous sing-box restored"));
        assert_eq!(input.executable.as_ref(), Some(&old));
        let restored_pid = supervisor.running.as_ref().unwrap().process.id();
        assert_ne!(restored_pid, original_pid);

        supervisor
            .activate_executable(&mut input, new.clone(), None, Vec::new())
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
