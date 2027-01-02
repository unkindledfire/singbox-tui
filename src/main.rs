mod clash_api;
mod config;
mod core;
mod diagnostic;
mod doctor;
#[cfg(target_os = "linux")]
mod lifecycle;
mod management;
mod platform;
mod privacy;
mod proxy_shell;
mod service;
mod sub;
mod ui;

use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot};

use core::ExitMode;

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    let cli = config::Cli::parse();
    use config::CliCommand::*;
    use service::Operation;
    let result = match cli.command {
        Some(Shell) => match config::inspect(cli) {
            Ok(settings) => match proxy_shell::run(&settings.runtime_dir, None).await {
                Ok(code) => return ExitCode::from(code),
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        },
        #[cfg(target_os = "linux")]
        Some(command @ (Status | Start { .. } | Stop { .. } | Restart { .. })) => {
            match config::inspect(cli) {
                Ok(settings) => match command {
                    Status => core::control::status(&settings).await,
                    Start { service } => {
                        core::control::execute(settings, Operation::Start, service).await
                    }
                    Stop { service } => {
                        core::control::execute(settings, Operation::Stop, service).await
                    }
                    Restart { service } => {
                        core::control::execute(settings, Operation::Restart, service).await
                    }
                    _ => unreachable!(),
                },
                Err(err) => Err(err),
            }
        }
        #[cfg(not(target_os = "linux"))]
        Some(Status | Start { .. } | Stop { .. } | Restart { .. }) => {
            Err(anyhow::anyhow!("Requires Linux or WSL2"))
        }
        Some(config::CliCommand::Doctor) => match config::inspect(cli) {
            Ok(settings) => doctor::diagnose(settings)
                .await
                .map(|report| print!("{report}")),
            Err(error) => Err(error),
        },
        #[cfg(target_os = "linux")]
        Some(config::CliCommand::Upgrade { check }) => lifecycle::upgrade(check).await,
        #[cfg(target_os = "linux")]
        Some(config::CliCommand::Uninstall { purge, dry_run }) => {
            lifecycle::uninstall(cli.data_dir.as_deref(), purge, dry_run).await
        }
        #[cfg(not(target_os = "linux"))]
        Some(config::CliCommand::Upgrade { .. } | config::CliCommand::Uninstall { .. }) => Err(
            anyhow::anyhow!("Upgrade and uninstall require Linux or WSL"),
        ),
        None => match config::load(cli) {
            Ok(settings) => run(settings).await,
            Err(error) => Err(error),
        },
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("boxtui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(settings: config::Settings) -> Result<()> {
    let mut signals = Signals::register().context("registering shutdown signals")?;
    let (commands, command_rx) = mpsc::channel(16);
    let (events, event_rx) = mpsc::channel(256);
    let (shutdown, shutdown_rx) = mpsc::channel(1);
    let (panics, mut panic_rx) = mpsc::channel(1);

    // Wake the main loop so it restores the terminal and detaches the registered kernel.
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let _ = panics.try_send(());
        default_hook(info);
    }));

    let (runtime_commands, runtime_rx) = mpsc::channel(32);
    let (runtime_events, runtime_event_rx) = mpsc::channel(256);
    let (lifecycle, lifecycle_rx) = mpsc::channel(16);
    let (management_commands, management_rx) = mpsc::channel(32);
    let (management_events, management_event_rx) = mpsc::channel(32);
    let (ready, attached) = oneshot::channel();
    let (restored, restored_rx) = mpsc::unbounded_channel();
    let mut manager_settings = settings.clone();
    let mut worker = tokio::spawn(core::run(
        settings,
        command_rx,
        events,
        shutdown_rx,
        lifecycle,
        ready,
        restored,
    ));
    let core::Ready {
        rendered,
        recovered,
    } = match attached.await {
        Ok(ready) => ready,
        Err(_) => {
            return worker
                .await
                .context("kernel supervisor failed")?
                .map(|_| ());
        }
    };
    if recovered {
        let explicit = manager_settings
            .explicit_config
            .then(|| manager_settings.config_path.clone());
        manager_settings.reload()?;
        if let Some(path) = explicit {
            manager_settings.config_path = path;
        }
    }
    let runtime_dir = manager_settings.runtime_dir.clone();
    let config_path = manager_settings.config_path.clone();
    let mut services = ui::Services::new(
        runtime_commands.clone(),
        runtime_event_rx,
        management_commands.clone(),
        management_event_rx,
        manager_settings.preferences.privacy_mask,
    );
    let options = management::runtime_options(&manager_settings);
    let mut controller = tokio::spawn(clash_api::run(
        runtime_rx,
        lifecycle_rx,
        runtime_events,
        options,
    ));
    let mut manager = tokio::spawn(management::run(
        manager_settings,
        management_rx,
        commands.clone(),
        runtime_commands,
        management_events,
        rendered,
        restored_rx,
    ));
    let mut event_rx = event_rx;
    let mut worker_result = None;
    let mut ui_result = None;
    let mut manager_joined = false;
    let mut controller_joined = false;
    let mut exit_mode = ExitMode::Detach;
    'session: loop {
        let mut output = match ui::Output::start() {
            Ok(output) => output,
            Err(error) => {
                ui_result = Some(Ok(Err(error)));
                break;
            }
        };
        let outcome = tokio::select! {
            result = AssertUnwindSafe(ui::run(&commands, &mut event_rx, config_path.clone(), &mut output, &mut services)).catch_unwind() => Some(result),
            mode = signals.wait() => {
                exit_mode = mode;
                None
            },
            _ = panic_rx.recv() => Some(Ok(Err(anyhow::anyhow!("a boxtui task panicked")))),
            result = &mut worker => {
                worker_result = Some(result);
                None
            },
            result = &mut manager => {
                manager_joined = true;
                Some(Ok(Err(early_exit(result, "configuration manager"))))
            },
            result = &mut controller => {
                controller_joined = true;
                Some(Ok(Err(early_exit(result, "runtime controller"))))
            },
        };
        match outcome {
            Some(Ok(Ok(ui::Outcome::Terminal(task)))) => {
                if let Err(error) = output.finish().await {
                    ui_result = Some(Ok(Err(error)));
                    break;
                }
                let foreground = task.run(&runtime_dir);
                tokio::pin!(foreground);
                loop {
                    tokio::select! {
                        result = &mut foreground => {
                            services.resumed(result);
                            break;
                        }
                        _ = services.background(&mut event_rx) => {},
                        mode = signals.wait_external() => {
                            exit_mode = mode;
                            break 'session;
                        }
                        result = &mut worker => {
                            worker_result = Some(result);
                            break 'session;
                        }
                        _ = panic_rx.recv() => {
                            ui_result = Some(Ok(Err(anyhow::anyhow!("a boxtui task panicked"))));
                            break 'session;
                        }
                    }
                }
            }
            Some(Ok(Ok(ui::Outcome::Edit(path)))) => {
                if let Err(error) = output.finish().await {
                    ui_result = Some(Ok(Err(error)));
                    break;
                }
                let result = tokio::select! {
                    result = edit_file(&path) => result,
                    mode = signals.wait() => {
                        exit_mode = mode;
                        break;
                    },
                    _ = panic_rx.recv() => {
                        ui_result = Some(Ok(Err(anyhow::anyhow!("a boxtui task panicked"))));
                        break;
                    },
                    result = &mut worker => {
                        worker_result = Some(result);
                        break;
                    },
                };
                let command = match result {
                    Ok(()) => management::Command::EditorFinished,
                    Err(error) => management::Command::EditorFailed(format!("{error:#}")),
                };
                let _ = management_commands.try_send(command);
            }
            outcome => {
                if let Some(Ok(Ok(ui::Outcome::Exit(mode)))) = &outcome {
                    exit_mode = *mode;
                }
                let _ = shutdown.try_send(exit_mode);
                ui_result = outcome.map(|result| result.map(|result| result.map(|_| ())));
                if let Err(error) = output.finish().await
                    && ui_result
                        .as_ref()
                        .is_none_or(|result| matches!(result, Ok(Ok(()))))
                {
                    ui_result = Some(Ok(Err(error)));
                }
                break;
            }
        }
    }

    let _ = shutdown.try_send(exit_mode);
    drop(event_rx);
    drop(services);
    manager.abort();
    controller.abort();
    tokio::join!(
        async {
            if !manager_joined {
                let _ = manager.await;
            }
        },
        async {
            if !controller_joined {
                let _ = controller.await;
            }
        },
    );
    let detached = match worker_result {
        Some(result) => result,
        None => worker.await,
    }
    .context("kernel supervisor failed")??;
    if let Some(detached) = detached
        && matches!(ui_result, Some(Ok(Ok(()))))
    {
        print_detached(&detached);
    }
    match ui_result {
        Some(Ok(result)) => result,
        Some(Err(payload)) => panic::resume_unwind(payload),
        None => Ok(()),
    }
}

fn print_detached(detached: &core::Detached) {
    let ports = if detached.ports.is_empty() {
        "none".into()
    } else {
        detached
            .ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "sing-box is running in the background (PID {}, listening ports: {ports}). Reopen boxtui to attach.",
        detached.pid
    );
}

fn early_exit(result: Result<Result<()>, tokio::task::JoinError>, service: &str) -> anyhow::Error {
    match result {
        Ok(Ok(())) => anyhow::anyhow!("{service} stopped"),
        Ok(Err(error)) => error.context(format!("{service} failed")),
        Err(error) => anyhow::Error::new(error).context(format!("{service} failed")),
    }
}

async fn edit_file(path: &Path) -> Result<()> {
    let value = std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .unwrap_or_else(|_| if cfg!(windows) { "notepad" } else { "vi" }.into());
    let words = shell_words::split(&value).context("Invalid EDITOR command")?;
    let (program, args) = words.split_first().context("Set EDITOR to an executable")?;
    let status = tokio::process::Command::new(program)
        .args(args)
        .arg(path)
        .kill_on_drop(true)
        .status()
        .await
        .context("Launching editor")?;
    anyhow::ensure!(status.success(), "Editor exited with {status}");
    Ok(())
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn register() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn wait_external(&mut self) -> ExitMode {
        loop {
            tokio::select! {
                _ = self.interrupt.recv() => continue,
                _ = self.terminate.recv() => return ExitMode::Stop,
                _ = self.hangup.recv() => return ExitMode::Detach,
            }
        }
    }

    async fn wait(&mut self) -> ExitMode {
        tokio::select! {
            _ = self.interrupt.recv() => ExitMode::Stop,
            _ = self.terminate.recv() => ExitMode::Stop,
            _ = self.hangup.recv() => ExitMode::Detach,
        }
    }
}

#[cfg(windows)]
impl Signals {
    async fn wait_external(&mut self) -> ExitMode {
        self.wait().await
    }
}

#[cfg(windows)]
struct Signals {
    interrupt: tokio::signal::windows::CtrlC,
    console_break: tokio::signal::windows::CtrlBreak,
    console_close: tokio::signal::windows::CtrlClose,
}

#[cfg(windows)]
impl Signals {
    fn register() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

        Ok(Self {
            interrupt: ctrl_c()?,
            console_break: ctrl_break()?,
            console_close: ctrl_close()?,
        })
    }

    async fn wait(&mut self) -> ExitMode {
        tokio::select! {
            _ = self.interrupt.recv() => ExitMode::Stop,
            _ = self.console_break.recv() => ExitMode::Stop,
            _ = self.console_close.recv() => ExitMode::Stop,
        }
    }
}
