//! Keyboard-first menus. Each entry reuses the same action as its direct control.
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Clear,
};

use super::{
    app::{Action, App, Page},
    design::{Hint, Theme, focus_row, titled_panel},
    runtime::Cursor,
    view::{centered, elide},
};
use crate::{
    clash_api,
    core::{Command, ExitMode, KernelState},
    management,
};

type Entry = (&'static str, fn(&mut App) -> Action);

pub(super) enum Menu {
    List {
        title: &'static str,
        entries: Vec<Entry>,
        cursor: Cursor,
    },
    Quit,
}

impl Menu {
    fn list(title: &'static str, entries: Vec<Entry>) -> Self {
        Self::List {
            title,
            entries,
            cursor: Cursor::default(),
        }
    }

    pub fn maintenance() -> Self {
        Self::list(
            " Kernel maintenance ",
            vec![
                ("Check for updates", |app| app.kernel_update(false)),
                ("Download / update sing-box", |app| app.kernel_update(true)),
            ],
        )
    }

    pub fn add() -> Self {
        Self::list(
            " Add ",
            vec![
                ("Add subscription URL", |app| {
                    app.management.add_subscription()
                }),
                ("Import raw nodes", |app| app.management.import_nodes()),
            ],
        )
    }

    pub fn actions(app: &App) -> Self {
        let mut tools: Vec<Entry> = vec![
            ("Check / update kernel", |_| Action::KernelMaintenance),
            ("Run Doctor", |app| app.management.diagnose()),
            ("Toggle Privacy Mask", |_| {
                Action::Manage(management::Command::TogglePrivacy)
            }),
            ("Validate Config", |_| Action::Send(Command::Check)),
            (
                if cfg!(windows) {
                    "Toggle System Proxy"
                } else {
                    "Toggle Shell Proxy"
                },
                |_| Action::Manage(management::Command::ToggleSystemProxy),
            ),
        ];
        // Capture the list of choices on opening. Re-evaluate the selected target
        // at dispatch time through the page's existing checks and confirmations.
        let online = matches!(app.state, KernelState::Running { .. })
            && app.runtime.health == Some(clash_api::Health::Online);
        match app.page {
            Page::Dashboard => {
                tools.push(("Toggle LAN access", |app| {
                    app.manage_key(KeyCode::Char('L'))
                }));
                tools.push(("Toggle TUN", |_| {
                    Action::Manage(management::Command::ToggleTun)
                }));
            }
            Page::Proxies => {
                if online && app.runtime.has_proxy_group_nodes() {
                    tools.push(("Test entire group", |app| {
                        app.runtime.proxy_key(KeyCode::Char('T'))
                    }));
                }
                if online {
                    tools.push(("Refresh proxies", |_| {
                        Action::Runtime(clash_api::Command::Refresh)
                    }));
                }
                if app.runtime.node().is_some() {
                    tools.push(("Sort nodes", |app| {
                        app.runtime.proxy_key(KeyCode::Char('s'))
                    }));
                }
            }
            Page::Profiles => {
                let view = &app.management;
                if view.focus_profiles {
                    if let Some(profile) = view.selected_profile() {
                        if profile.raw {
                            tools.push(("Edit native JSON", |app| {
                                app.manage_key(KeyCode::Char('o'))
                            }));
                        }
                        if !profile.active {
                            tools
                                .push(("Delete profile", |app| app.manage_key(KeyCode::Char('x'))));
                        }
                    }
                } else if let Some(sub) = view.selected_subscription() {
                    if sub.enabled {
                        tools.push(("Refresh subscription", |app| {
                            app.manage_key(KeyCode::Char('r'))
                        }));
                    }
                    tools.push(("Toggle subscription", |app| {
                        app.manage_key(KeyCode::Char(' '))
                    }));
                    tools.push(("Delete subscription", |app| {
                        app.manage_key(KeyCode::Char('x'))
                    }));
                }
                if view.snapshot.has_config {
                    tools.push(("Preview active configuration", |_| {
                        Action::Manage(management::Command::Preview)
                    }));
                    tools.push(("Roll back configuration", |app| {
                        app.manage_key(KeyCode::Char('B'))
                    }));
                }
            }
            Page::Rules if online => tools.push(("Refresh rules", |_| {
                Action::Runtime(clash_api::Command::Refresh)
            })),
            Page::Connections if online && app.runtime.connections.has_connections() => {
                tools.push(("Sort connections", |app| {
                    app.runtime.connections.key(KeyCode::Char('s'))
                }));
                if app.runtime.connections.can_disconnect_filtered() {
                    tools.push(("Close filtered connections", |app| {
                        app.runtime.connections.key(KeyCode::Char('D'))
                    }));
                }
                tools.push(("Close all connections", |app| {
                    app.runtime.connections.key(KeyCode::Char('X'))
                }));
            }
            Page::Logs if app.logs.has_output() => {
                tools.push(("Copy matching logs", App::copy_logs));
                tools.push(("Export matching logs", App::export_logs));
            }
            Page::Settings => {
                tools.push(("Edit network settings", |app| {
                    app.manage_key(KeyCode::Char('n'))
                }));
                tools.push(("Edit settings file", |_| {
                    Action::Manage(management::Command::EditSettings)
                }));
            }
            _ => {}
        }
        Self::list(" Actions ", tools)
    }

    pub fn hints(&self) -> &'static [Hint] {
        match self {
            Self::Quit => &[("Esc", "Cancel")],
            Self::List { .. } => &[("↑↓", "Select"), ("Enter", "Choose"), ("Esc", "Cancel")],
        }
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let (title, height) = match self {
            Self::Quit => (" Quit ", 4),
            Self::List { title, entries, .. } => (*title, entries.len() as u16 + 2),
        };
        let popup = centered(area, 48, height);
        frame.render_widget(Clear, popup);
        let inner = titled_panel(frame, popup, title, true, Line::default());
        let row = |i: usize| Rect::new(inner.x, inner.y + i as u16, inner.width, 1);
        match self {
            Self::Quit => {
                let primary = if cfg!(target_os = "linux") {
                    "Detach (keep sing-box running)"
                } else {
                    "Cancel (return to boxtui)"
                };
                for (i, (key, text)) in [("[Enter] ", primary), ("[s]     ", "Stop kernel & quit")]
                    .into_iter()
                    .take(inner.height.into())
                    .enumerate()
                {
                    frame.render_widget(
                        Line::from(vec![Span::styled(key, Theme::key()), Span::raw(text)]),
                        row(i),
                    );
                }
            }
            Self::List {
                cursor, entries, ..
            } => {
                for (i, index) in cursor.window(entries.len(), inner.height).enumerate() {
                    let active = index == cursor.index;
                    let marker = if active { "▶ " } else { "  " };
                    let text = elide(entries[index].0, inner.width.saturating_sub(2));
                    frame.render_widget(
                        Line::from(vec![Span::styled(marker, Theme::ACCENT), Span::raw(text)])
                            .style(focus_row(active, true)),
                        row(i),
                    );
                }
            }
        }
    }
}

impl App {
    pub(super) fn request_quit(&mut self) -> Action {
        if matches!(
            self.state,
            KernelState::Running { .. } | KernelState::Starting
        ) {
            self.help = false;
            self.menu = Some(Menu::Quit);
            Action::Continue
        } else {
            Action::Quit(ExitMode::Detach)
        }
    }

    pub(super) fn menu_key(&mut self, key: KeyEvent) -> Action {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Action::Continue;
        }
        let press = key.kind == KeyEventKind::Press;
        if key.code == KeyCode::Esc {
            self.menu = None;
            return Action::Continue;
        }
        match self.menu.as_mut() {
            Some(Menu::Quit) if press => {
                let action = match key.code {
                    KeyCode::Enter if cfg!(target_os = "linux") => Action::Quit(ExitMode::Detach),
                    KeyCode::Enter => Action::Continue,
                    KeyCode::Char('s') => Action::Quit(ExitMode::Stop),
                    _ => return Action::Continue,
                };
                self.menu = None;
                action
            }
            Some(Menu::List {
                entries, cursor, ..
            }) if press && key.code == KeyCode::Enter => {
                let run = entries[cursor.index].1;
                self.menu = None;
                run(self)
            }
            Some(Menu::List {
                entries, cursor, ..
            }) => {
                cursor.key(key.code, entries.len());
                Action::Continue
            }
            _ => Action::Continue,
        }
    }
}
