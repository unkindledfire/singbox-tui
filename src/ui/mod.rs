mod app;
mod manage;
mod output;
mod runtime;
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
}

impl Services {
    pub fn new(
        runtime_commands: mpsc::Sender<clash_api::Command>,
        runtime_events: mpsc::Receiver<clash_api::Event>,
        management_commands: mpsc::Sender<management::Command>,
        management_events: mpsc::Receiver<management::Event>,
    ) -> Self {
        Self {
            runtime_commands,
            runtime_events,
            management_commands,
            management_events,
            app: None,
        }
    }
}

pub enum Outcome {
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
    let _input = InputTask(tokio::spawn(terminal_events(input_tx)));
    let mut app = services.app.take().unwrap_or_else(|| App::new(config_path));
    app.expire_notice();
    let mut redraw = true;
    let mut resize = None;
    let mut runtime_open = true;
    let mut management_open = true;

    loop {
        tokio::select! {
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
                permit.send(bytes.take());
                redraw = false;
            }
            event = input.recv() => match event {
                Some(DriverEvent::Input(CrosstermEvent::Key(key))) => {
                    let action = app.key(key);
                    if let Some(mode) = apply(action, &mut app, commands, services) {
                        return Ok(Outcome::Exit(mode));
                    }
                    redraw = true;
                }
                Some(DriverEvent::Input(CrosstermEvent::Mouse(mouse))) => {
                    let action = app.mouse(mouse);
                    if let Some(mode) = apply(action, &mut app, commands, services) {
                        return Ok(Outcome::Exit(mode));
                    }
                    redraw = true;
                }
                Some(DriverEvent::Input(CrosstermEvent::Paste(pasted))) => {
                    app.management.paste(&pasted);
                    redraw = true;
                }
                Some(DriverEvent::Tick) => {
                    app.expire_notice();
                    redraw = true;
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
                Some(event) => app.event(event),
                None => anyhow::bail!("kernel controller disconnected"),
            },
            event = services.runtime_events.recv(), if runtime_open => match event {
                Some(event) => app.runtime_event(event),
                None => runtime_open = false,
            },
            event = services.management_events.recv(), if management_open => match event {
                Some(management::Event::EditFile(path)) => {
                    services.app = Some(app);
                    return Ok(Outcome::Edit(path));
                },
                Some(event) => app.management_event(event),
                None => management_open = false,
            },
        }
    }
}

fn apply(
    action: Action,
    app: &mut App,
    commands: &mpsc::Sender<Command>,
    services: &Services,
) -> Option<ExitMode> {
    match action {
        Action::Quit(mode) => return Some(mode),
        Action::Send(command) => {
            send(commands, command, "Kernel controller", app);
        }
        Action::Runtime(command) => {
            send(
                &services.runtime_commands,
                command,
                "Runtime controller",
                app,
            );
        }
        Action::Confirm(message, command) => {
            app.confirm = Some((message, Action::Runtime(command)))
        }
        Action::Manage(command) => {
            let import = match &command {
                management::Command::ImportSubscription { name, .. } => Some(name.clone()),
                _ => None,
            };
            if send(
                &services.management_commands,
                command,
                "Management controller",
                app,
            ) && let Some(name) = import
            {
                app.notify(NoticeLevel::Info, format!("Importing subscription {name}…"));
                app.pending_import_focus = Some(name);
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
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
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
