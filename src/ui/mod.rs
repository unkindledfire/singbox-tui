mod actions;
mod app;
mod chrome;
mod dashboard;
mod design;
mod diagnostic;
mod manage;
mod menu;
mod onboarding;
mod output;
mod rules;
mod runtime;
mod service_panel;
mod view;

#[cfg(test)]
mod snapshots;

use std::{io, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use crossterm::{
    event::{Event as CrosstermEvent, EventStream},
    queue,
    terminal::{Clear, ClearType},
};
use futures_util::StreamExt;
use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};
use tokio::{sync::mpsc, task::JoinHandle, time::MissedTickBehavior};

use crate::core::ownership::{self, RuntimeOwnership};
use crate::core::{Command, Event, ExitMode, NoticeLevel};
use crate::{clash_api, management};

use self::app::{Action, App};
use self::output::FrameBytes;
pub use self::output::Output;

pub struct Services {
    runtime_commands: mpsc::Sender<clash_api::Command>,
    runtime_events: mpsc::Receiver<clash_api::Event>,
    management_commands: mpsc::Sender<management::Command>,
    management_events: mpsc::Receiver<management::Event>,
    app: Option<App>,
    privacy_mask: bool,
}

impl Services {
    pub fn new(
        runtime_commands: mpsc::Sender<clash_api::Command>,
        runtime_events: mpsc::Receiver<clash_api::Event>,
        management_commands: mpsc::Sender<management::Command>,
        management_events: mpsc::Receiver<management::Event>,
        privacy_mask: bool,
    ) -> Self {
        Self {
            runtime_commands,
            runtime_events,
            management_commands,
            management_events,
            app: None,
            privacy_mask,
        }
    }
}

pub enum TerminalTask {
    Shell(std::net::SocketAddr),
    Service(crate::service::Operation, RuntimeOwnership),
    Authorize(bool),
}

impl TerminalTask {
    pub async fn run(self, runtime: &std::path::Path) -> Result<()> {
        match self {
            Self::Shell(host) => {
                let status = crate::proxy_shell::run(runtime, Some(host)).await?;
                anyhow::ensure!(status == 0, "Shell exited with status {status}");
            }
            Self::Service(operation, owner) => {
                anyhow::ensure!(
                    ownership::detect(runtime).await == owner,
                    "Ownership changed · check F2"
                );
                crate::service::control(operation, owner).await?;
            }
            Self::Authorize(graphical) => {
                anyhow::ensure!(
                    ownership::detect(runtime).await == RuntimeOwnership::Stopped,
                    "Stop the active kernel before enabling the TUN service"
                );
                crate::service::authorize(graphical).await?;
            }
        }
        Ok(())
    }
}

impl Services {
    pub fn resumed(&mut self, result: Result<()>) {
        if let Some(app) = &mut self.app {
            match result {
                Ok(()) => app.notify(NoticeLevel::Info, "Returned to boxtui".into()),
                Err(e) => app.notify(NoticeLevel::Warning, format!("{e:#}")),
            }
        }
    }

    // Keep the supervisor and controller queues draining while the shell owns the TTY.
    pub async fn background(&mut self, events: &mut mpsc::Receiver<Event>) {
        let app = self.app.as_mut().expect("suspended interface");
        tokio::select! {
            Some(event) = events.recv() => app.event(event),
            Some(event) = self.runtime_events.recv() => app.runtime_event(event),
            Some(event) = self.management_events.recv() => match event {
                management::Event::QuickImport(state) => app.quick_event(state),
                management::Event::Failure(error) => app.report_failure(error),
                other => app.management_event(other),
            },
            else => std::future::pending::<()>().await,
        }
    }
}

pub enum Outcome {
    Terminal(TerminalTask),
    Exit(ExitMode),
    Edit(PathBuf),
}

pub async fn run(
    commands: &mpsc::Sender<Command>,
    events: &mut mpsc::Receiver<Event>,
    config_path: PathBuf,
    output: &mut Output,
    services: &mut Services,
) -> Result<Outcome> {
    let area = output.initial_size().await?;
    let bytes = FrameBytes::default();
    let mut terminal = render_terminal(&bytes, area)?;
    let frames = output.frames.clone();
    let (input_tx, mut input) = mpsc::channel(64);
    let mut input_task = InputTask(tokio::spawn(terminal_events(input_tx)));
    let mut app = services.app.take().unwrap_or_else(|| {
        let mut app = App::new(config_path);
        app.set_privacy(services.privacy_mask);
        app
    });
    app.expire_notice();
    let mut templates = rules::Reader::default();
    let mut redraw = true;
    let mut resize = None;
    let mut runtime_open = true;
    let mut management_open = true;
    let mut clipboard: Option<String> = None;
    let mut service = ownership::service_snapshot().await;
    let mut refresh = Box::pin(refresh_service());

    loop {
        if let Some(task) = app.terminal.take() {
            input_task.0.abort();
            let _ = (&mut input_task.0).await;
            services.app = Some(app);
            return Ok(Outcome::Terminal(task));
        }
        let pid = match app.state {
            crate::core::KernelState::Running { pid, .. } => Some(pid),
            _ => None,
        };
        app.flow.owner = RuntimeOwnership::classify(service.state, Ok(pid));
        app.flow.service_installed = service.installed;
        app.open_deferred();
        templates.sync(&mut app);
        tokio::select! {
            current = &mut refresh => {
                redraw |= current != service;
                service = current;
                refresh = Box::pin(refresh_service());
            }
            rows = templates.next() => {
                app.management.rules.rows = Some(rows);
                redraw = true;
            }
            permit = frames.reserve(), if redraw => {
                let Ok(permit) = permit else {
                    return output.stopped().await;
                };
                // Reserve before updating Ratatui's buffers so every differential frame is sent.
                if let Some(area) = resize.take() {
                    queue!(bytes.clone(), Clear(ClearType::All))?;
                    terminal = render_terminal(&bytes, area)?;
                }
                terminal.draw(|frame| view::draw(frame, &mut app))?;
                if let Some(selection) = clipboard.take() {
                    output::clipboard_sequence(bytes.clone(), &selection)?;
                }
                permit.send(bytes.take());
                redraw = false;
            }
            event = input.recv() => match event {
                Some(DriverEvent::Input(CrosstermEvent::Key(key))) => {
                    let action = app.key(key);
                    if let Some(mode) = apply(action, &mut app, commands, services, &mut clipboard) {
                        return Ok(Outcome::Exit(mode));
                    }
                    redraw = true;
                }
                Some(DriverEvent::Input(CrosstermEvent::Mouse(mouse))) => {
                    let action = app.mouse(mouse);
                    if let Some(mode) = apply(action, &mut app, commands, services, &mut clipboard) {
                        return Ok(Outcome::Exit(mode));
                    }
                    redraw = true;
                }
                Some(DriverEvent::Input(CrosstermEvent::Paste(pasted))) => {
                    app.paste(&pasted);
                    redraw = true;
                }
                Some(DriverEvent::Tick) => {
                    if let Some(menu::Menu::Service(Some(log))) = &mut app.menu { redraw |= log.poll(); }
                    redraw |= app.expire_notice() || matches!(app.state, crate::core::KernelState::Running { .. })
                        && app.page == app::Page::Dashboard;
                }
                Some(DriverEvent::Input(CrosstermEvent::Resize(width, height))) => {
                    resize = Some(Rect::new(0, 0, width, height));
                    redraw = true;
                }
                Some(DriverEvent::Input(_)) => {},
                Some(DriverEvent::Error(error)) => return Err(error).context("terminal input failed"),
                None => anyhow::bail!("terminal input ended"),
            },
            event = events.recv() => match event {
                Some(event) => {
                    redraw |= !matches!(&event, Event::Log(_, _)) || app.page == app::Page::Logs;
                    app.event(event);
                },
                None => anyhow::bail!("kernel controller disconnected"),
            },
            event = services.runtime_events.recv(), if runtime_open => match event {
                Some(event) => {
                    redraw |= !matches!(&event, clash_api::Event::Log(_)) || app.page == app::Page::Logs;
                    app.runtime_event(event);
                },
                None => runtime_open = false,
            },
            event = services.management_events.recv(), if management_open => match event {
                Some(management::Event::QuickImport(state)) => {
                    app.quick_event(state);
                    redraw = true;
                }
                Some(management::Event::Failure(error)) => {
                    app.report_failure(error);
                    redraw = true;
                }
                Some(management::Event::EditFile(path)) if !app.read_only() => {
                    services.app = Some(app);
                    return Ok(Outcome::Edit(path));
                },
                Some(event) => {
                    // A queued copy must use the privacy mode it was produced for.
                    if matches!(&event, management::Event::Snapshot(snapshot) if snapshot.privacy_mask != app.privacy_mask) {
                        clipboard = None;
                    }
                    if matches!(&event, management::Event::Snapshot(snapshot) if snapshot.privacy_mask) {
                        app.flow.hide_shell();
                    }
                    app.management_event(event);
                    redraw = true;
                },
                None => management_open = false,
            },
        }
    }
}

async fn refresh_service() -> ownership::ServiceSnapshot {
    tokio::time::sleep(Duration::from_secs(5)).await;
    ownership::service_snapshot().await
}

fn apply(
    action: Action,
    app: &mut App,
    commands: &mpsc::Sender<Command>,
    services: &Services,
    clipboard: &mut Option<String>,
) -> Option<ExitMode> {
    use management::Command as Manage;
    // Check at execution too. A confirmation may have been opened before a
    // service was detected, and mouse/actions share this dispatch boundary.
    if app.read_only() {
        match &action {
            Action::Quit(_) => return Some(ExitMode::Detach),
            Action::Continue
            | Action::Terminal(TerminalTask::Service(..))
            | Action::CopyLogs(..)
            | Action::Manage(
                Manage::Diagnose
                | Manage::ExportDiagnostic(_)
                | Manage::ExportLogs(_)
                | Manage::TogglePrivacy
                | Manage::Preview,
            ) => {}
            _ => {
                app.abort_progress();
                app.notify(
                    NoticeLevel::Warning,
                    "Read-only · F2 for service details".into(),
                );
                return None;
            }
        }
    }
    match action {
        Action::Terminal(task) => app.terminal = Some(task),
        Action::CheckKernel | Action::UpdateKernel => {
            let next = app.kernel_update(matches!(action, Action::UpdateKernel));
            return apply(next, app, commands, services, clipboard);
        }
        Action::KernelMaintenance => app.menu = Some(menu::Menu::maintenance()),
        Action::Quit(mode) => return Some(mode),
        Action::Send(command) => {
            send(commands, command, "Kernel controller", app);
        }
        Action::Runtime(mut command) => {
            if let clash_api::Command::Disconnect(Some(id)) = &command
                && !app.runtime.connections.is_active(id)
            {
                app.notify(
                    NoticeLevel::Info,
                    "Selected connection already closed".into(),
                );
                return None;
            }
            if let clash_api::Command::DisconnectMany(ids) = &mut command {
                app.runtime.connections.retain_active(ids);
                if ids.is_empty() {
                    app.notify(
                        NoticeLevel::Info,
                        "Selected connections already closed".into(),
                    );
                    return None;
                }
            }
            send(
                &services.runtime_commands,
                command,
                "Runtime controller",
                app,
            );
        }
        Action::Confirm(message, command) => {
            app.confirm = Some((message.into(), Action::Runtime(command)))
        }
        Action::CopyProxy(text) => *clipboard = Some(text),
        Action::CopyLogs(text, truncated) => {
            *clipboard = Some(text);
            let message = if truncated {
                "Copy requested for latest matching logs (clipboard limit)"
            } else {
                "Log copy requested"
            };
            app.notify(NoticeLevel::Info, message.into());
        }
        Action::Manage(command) => {
            let diagnose = matches!(&command, management::Command::Diagnose);
            let import = match &command {
                management::Command::ImportSubscription { name, .. } => Some(name.clone()),
                _ => None,
            };
            let sent = send(
                &services.management_commands,
                command,
                "Management controller",
                app,
            );
            if sent && let Some(name) = import {
                app.notify(NoticeLevel::Info, format!("Importing subscription {name}…"));
                app.pending_import_focus = Some(name);
            } else if !sent {
                app.abort_progress();
                if diagnose {
                    app.management.modal = None;
                }
            }
        }
        Action::Continue => (),
    }
    None
}

fn send<T>(sender: &mpsc::Sender<T>, command: T, name: &str, app: &mut App) -> bool {
    let message = match sender.try_send(command) {
        Ok(()) => return true,
        Err(mpsc::error::TrySendError::Full(_)) => "is busy",
        Err(mpsc::error::TrySendError::Closed(_)) => "disconnected",
    };
    app.notify(NoticeLevel::Warning, format!("{name} {message}"));
    false
}

fn render_terminal(
    bytes: &FrameBytes,
    area: Rect,
) -> io::Result<Terminal<CrosstermBackend<FrameBytes>>> {
    Terminal::with_options(
        CrosstermBackend::new(bytes.clone()),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
}

struct InputTask(JoinHandle<()>);

impl Drop for InputTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

enum DriverEvent {
    Input(CrosstermEvent),
    Tick,
    Error(io::Error),
}

async fn terminal_events(sender: mpsc::Sender<DriverEvent>) {
    let mut input = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let event = tokio::select! {
            event = input.next() => match event {
                Some(Ok(event)) => DriverEvent::Input(event),
                Some(Err(error)) => {
                    let _ = sender.send(DriverEvent::Error(error)).await;
                    return;
                }
                None => return,
            },
            _ = ticker.tick() => DriverEvent::Tick,
        };
        if sender.send(event).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod screenshots;
