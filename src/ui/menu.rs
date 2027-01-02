//! Keyboard-first command palette, maintenance list and safe exit.
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
    widgets::Clear,
};

use super::{
    actions::{self, Id},
    app::{Action, App, display_text},
    design::{Hint, Theme, focus_row, titled_panel},
    runtime::{Cursor, fuzzy_match},
    view::{centered, elide},
};
use crate::core::{ExitMode, KernelState, NoticeLevel};

type Entry = (&'static str, fn(&mut App) -> Action);

pub(super) enum Menu {
    Service(Option<super::service_panel::Journal>),
    Tun(String),
    Palette { query: String, cursor: Cursor },
    List { entries: Vec<Entry>, cursor: Cursor },
    Quit { legacy_stop: bool },
}

impl Menu {
    pub fn maintenance() -> Self {
        Self::List {
            entries: vec![
                ("Check for updates", |app| app.kernel_update(false)),
                ("Download / update sing-box", |app| app.kernel_update(true)),
            ],
            cursor: Cursor::default(),
        }
    }

    pub fn actions() -> Self {
        Self::Palette {
            query: String::new(),
            cursor: Cursor::default(),
        }
    }

    pub fn hints(&self, can_detach: bool) -> &'static [Hint] {
        match self {
            Self::Service(_) => &[
                ("L", "Logs"),
                ("s", "Start"),
                ("r", "Restart"),
                ("x", "Stop"),
                ("Esc", "Back"),
            ],
            Self::Tun(_) => &[("Esc", "Cancel"), ("F2", "Doctor")],
            Self::Quit { .. } if can_detach => &[
                ("Enter/b", "Detach"),
                ("x", "Stop & quit"),
                ("Esc", "Cancel"),
            ],
            Self::Quit { .. } => &[("x", "Stop & quit"), ("Esc", "Cancel")],
            Self::Palette { .. } => &[
                ("Type", "Search"),
                ("↑↓", "Select"),
                ("Enter", "Run"),
                ("Esc", "Close"),
            ],
            Self::List { .. } => &[("↑↓", "Select"), ("Enter", "Choose"), ("Esc", "Cancel")],
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Self::Palette { query, cursor } = self {
            let clean = display_text(text[..text.floor_char_boundary(192)].trim());
            let limit =
                clean.floor_char_boundary(192_usize.saturating_sub(query.len()).min(clean.len()));
            query.push_str(&clean[..limit]);
            *cursor = Cursor::default();
        }
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect, app: &App) {
        let (title, height) = match self {
            Self::Service(_) => (" boxtui-core.service · systemd ", 18),
            Self::Tun(_) => (" TUN · Authorization ", 15),
            Self::Quit { legacy_stop } => (" Exit boxtui ", 7 + u16::from(*legacy_stop)),
            Self::Palette { .. } => (" Actions ", 16),
            Self::List { entries, .. } => (" Kernel maintenance ", entries.len() as u16 + 2),
        };
        let popup = centered(area, 68, height);
        frame.render_widget(Clear, popup);
        let inner = titled_panel(frame, popup, title, true, Line::default());
        if inner.is_empty() {
            return;
        }
        let row = |i: usize| Rect::new(inner.x, inner.y + i as u16, inner.width, 1);
        match self {
            Self::Service(journal) => {
                use crate::core::ownership::RuntimeOwnership as Owner;
                let state = match app.flow.owner {
                    Owner::ExternalService { main_pid } => format!(
                        "Active · PID {} · [r] Restart   [x] Stop",
                        main_pid.map_or_else(|| "pending".into(), |p| p.to_string())
                    ),
                    Owner::Stopped
                        if matches!(app.state, KernelState::Stopped | KernelState::Failed) =>
                    {
                        if app.flow.service_installed {
                            "Inactive · [s] Start".into()
                        } else {
                            "Unit not installed or systemd unavailable".into()
                        }
                    }
                    _ => "Control blocked · check ownership with F2".into(),
                };
                let labels = [
                    state.as_str(),
                    "[L] Toggle live journal   [Esc] Back",
                    "Control requires root or polkit · logs use journal permissions",
                ];
                for (i, line) in labels.iter().take(inner.height.into()).enumerate() {
                    frame.render_widget(
                        Line::styled(elide(line, inner.width), Theme::key()),
                        row(i),
                    );
                }
                if let Some(log) = journal {
                    let rows = usize::from(inner.height.saturating_sub(3));
                    for (i, text) in log
                        .lines
                        .iter()
                        .skip(log.lines.len().saturating_sub(rows))
                        .enumerate()
                    {
                        frame.render_widget(Line::raw(elide(text, inner.width)), row(i + 3));
                    }
                }
            }
            Self::Tun(reason) => {
                let text = format!(
                    "{reason}\n\nManaged TUN requires /dev/net/tun and CAP_NET_ADMIN.\nUse the local console or [Ctrl+O] for a proxy shell.\n\nAuthorized alternative · stop the managed kernel first.\nStart the administrator's TUN service with its own config:\n/etc/boxtui-core/config.json (can replace default routes).\n[s] sudo   [p] pkexec   [F2] Doctor   [Esc] Cancel\nRequires installed enable-tun helper. No permanent grants."
                );
                frame.render_widget(
                    ratatui::widgets::Paragraph::new(text)
                        .wrap(ratatui::widgets::Wrap { trim: false }),
                    inner,
                );
            }
            Self::Quit { legacy_stop } => {
                let pid = if let KernelState::Running { pid, .. } = app.state {
                    pid.to_string()
                } else {
                    "pending".into()
                };
                let mixed = app.flow.mixed.map_or_else(
                    || "unavailable".into(),
                    |(_, host)| {
                        if app.privacy_mask {
                            "[hidden]".into()
                        } else {
                            host.to_string()
                        }
                    },
                );
                let status = format!(
                    "sing-box · PID {pid}   Mixed {mixed}   TUN {}",
                    if app.flow.tun { "On" } else { "Off" }
                );
                let detach = app.can_detach();
                let primary = if detach {
                    "[Enter/b] Detach to Background (Keep Running)"
                } else {
                    "Background detach unavailable"
                };
                let lines = [
                    status.as_str(),
                    primary,
                    "[x] Stop kernel & quit",
                    "[Esc] Cancel",
                ];
                for (i, text) in lines
                    .into_iter()
                    .chain(legacy_stop.then_some("Stop and quit moved from s to x."))
                    .take(inner.height.into())
                    .enumerate()
                {
                    render_entry(frame, row(i), text, if detach { i == 1 } else { i == 3 });
                }
            }
            Self::Palette { query, cursor } => {
                let query_display = if app.privacy_mask && !query.is_empty() {
                    crate::privacy::HIDDEN
                } else {
                    query
                };
                let query_line = format!("> {query_display}▏");
                frame.render_widget(
                    Line::styled(elide(&query_line, inner.width), Theme::LABEL),
                    row(0),
                );
                let ids = results(app, &query.to_ascii_lowercase());
                if ids.is_empty() && inner.height >= 2 {
                    frame.render_widget(Line::raw("No matching actions"), row(1));
                }
                let mut cursor = cursor.clone();
                cursor.clamp(ids.len());
                for (i, index) in cursor
                    .window(ids.len(), inner.height.saturating_sub(1))
                    .enumerate()
                {
                    let id = ids[index];
                    let (key, label) = id.hint();
                    let text = match id.unavailable(app) {
                        Some(reason) => format!("{label} ({reason})"),
                        None if !key.is_empty() => format!("{label}  [{key}]"),
                        None => label.into(),
                    };
                    render_entry(frame, row(i + 1), &text, index == cursor.index);
                }
            }
            Self::List { entries, cursor } => {
                let mut cursor = cursor.clone();
                for (i, index) in cursor.window(entries.len(), inner.height).enumerate() {
                    render_entry(frame, row(i), entries[index].0, index == cursor.index);
                }
            }
        }
    }
}

fn render_entry(frame: &mut Frame<'_>, row: Rect, label: &str, active: bool) {
    let marker = if active { "▶ " } else { "  " };
    let text = elide(label, row.width.saturating_sub(2));
    frame.render_widget(
        Line::from(vec![Span::styled(marker, Theme::ACCENT), Span::raw(text)])
            .style(focus_row(active, true)),
        row,
    );
}

fn results(app: &App, query: &str) -> Vec<Id> {
    let local = actions::for_context(app).collect::<Vec<_>>();
    if query.trim().is_empty() {
        return local;
    }
    let mut matches = actions::all()
        .filter_map(|id| {
            let local = local.contains(&id);
            let label = id.hint().1.to_ascii_lowercase();
            let keywords = id.keywords();
            let mut rank = usize::from(!local);
            for term in query.split_whitespace() {
                rank += if label.contains(term) {
                    0
                } else if keywords.contains(term) {
                    2
                } else if fuzzy_match(&label, term) || fuzzy_match(keywords, term) {
                    4
                } else {
                    return None;
                };
            }
            Some((rank, id))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|&(rank, _)| rank);
    matches.into_iter().map(|(_, id)| id).collect()
}

impl App {
    pub(super) fn can_detach(&self) -> bool {
        cfg!(target_os = "linux")
            && matches!(self.state, KernelState::Running { .. })
            && self.detach_available
    }

    pub(super) fn request_quit(&mut self) -> Action {
        if self.read_only() {
            return Action::Quit(ExitMode::Detach);
        }
        if matches!(
            self.state,
            KernelState::Running { .. } | KernelState::Starting
        ) {
            self.help = false;
            self.menu = Some(Menu::Quit { legacy_stop: false });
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
        if press && key.code == KeyCode::Esc {
            self.menu = None;
            return Action::Continue;
        }
        match self.menu.take() {
            Some(Menu::Service(journal)) => {
                use crate::service::Operation;
                match key.code {
                    KeyCode::Char('s') if press => return self.service_action(Operation::Start),
                    KeyCode::Char('x') if press => return self.service_action(Operation::Stop),
                    KeyCode::Char('r') if press => return self.service_action(Operation::Restart),
                    KeyCode::Char('L') if press => {
                        self.menu = Some(Menu::Service(
                            journal.is_none().then(super::service_panel::Journal::start),
                        ))
                    }
                    _ => self.menu = Some(Menu::Service(journal)),
                }
            }
            Some(Menu::Tun(reason)) => match key.code {
                KeyCode::F(2) if press => return Id::Doctor.dispatch(self),
                KeyCode::Char('s' | 'p') if press => {
                    if self.read_only()
                        || !matches!(self.state, KernelState::Stopped | KernelState::Failed)
                    {
                        self.notify(
                            NoticeLevel::Warning,
                            "Stop the current kernel first · F2 Doctor".into(),
                        );
                    } else {
                        let message = "Start administrator TUN service? Routes may change. Confirm connectivity within 30s or service stops. [y] Confirm · Enter cancels";
                        let task = super::TerminalTask::Authorize(key.code == KeyCode::Char('p'));
                        self.confirm = Some((message.into(), Action::Terminal(task)));
                    }
                }
                KeyCode::Enter if press => (),
                _ => self.menu = Some(Menu::Tun(reason)),
            },
            Some(Menu::Quit { mut legacy_stop }) => {
                match key.code {
                    KeyCode::Enter | KeyCode::Char('b') if press && self.can_detach() => {
                        return Action::Quit(ExitMode::Detach);
                    }
                    KeyCode::Enter if press => return Action::Continue,
                    KeyCode::Char('x') if press => {
                        return Action::Quit(if self.read_only() {
                            ExitMode::Detach
                        } else {
                            ExitMode::Stop
                        });
                    }
                    KeyCode::Char('s') if press => legacy_stop = true,
                    _ => (),
                }
                self.menu = Some(Menu::Quit { legacy_stop });
            }
            Some(Menu::List {
                entries,
                mut cursor,
            }) => {
                if press
                    && key.code == KeyCode::Enter
                    && let Some((_, run)) = entries.get(cursor.index)
                {
                    return run(self);
                }
                cursor.key(key.code, entries.len());
                self.menu = Some(Menu::List { entries, cursor });
            }
            Some(Menu::Palette {
                mut query,
                mut cursor,
            }) => {
                match key.code {
                    KeyCode::Enter if press => {
                        let query_key = query.to_ascii_lowercase();
                        if let Some(id) = results(self, &query_key).get(cursor.index).copied() {
                            if let Some(reason) = id.unavailable(self) {
                                self.notify(NoticeLevel::Info, reason.into());
                            } else {
                                if !actions::for_context(self).any(|candidate| candidate == id) {
                                    actions::select_context(id, self);
                                }
                                return id.dispatch(self);
                            }
                        }
                    }
                    KeyCode::Char(ch) if !ch.is_control() && query.len() + ch.len_utf8() <= 192 => {
                        query.push(ch);
                        cursor = Cursor::default();
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        cursor = Cursor::default();
                    }
                    code if matches!(
                        code,
                        KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End
                    ) =>
                    {
                        cursor.key(code, results(self, &query.to_ascii_lowercase()).len());
                    }
                    _ => (),
                }
                self.menu = Some(Menu::Palette { query, cursor });
            }
            None => (),
        }
        Action::Continue
    }
}
