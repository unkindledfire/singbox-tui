use super::{
    app::{Action, App, Page},
    design::{Theme, home_path, panel},
    view::{centered, wrapped_lines},
};
use crate::{
    core::Command,
    diagnostic::{Diagnostic, Recovery},
    management::{self, Template},
    privacy,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::{Clear, Paragraph},
};

pub(super) struct Report {
    error: Diagnostic,
    pub(super) quick: bool,
    offset: u16,
    last: std::cell::Cell<u16>,
    horizontal: u16,
}

impl Report {
    pub(super) fn new(error: Diagnostic, quick: bool) -> Self {
        Self {
            error,
            quick,
            offset: 0,
            last: std::cell::Cell::new(0),
            horizontal: 0,
        }
    }

    fn source(&self, app: &App) -> Option<management::Command> {
        if app.read_only() {
            return None;
        }
        let active = app
            .management
            .snapshot
            .profiles
            .iter()
            .enumerate()
            .find(|(_, profile)| {
                self.error
                    .profile
                    .as_ref()
                    .map_or(profile.active, |name| &profile.name == name)
            });
        if !self.quick
            && active.is_none()
            && self.error.profile.is_none()
            && app.management.snapshot.native_source.is_some()
        {
            return Some(management::Command::EditConfigSource);
        }
        if let Some((index, profile)) = active
            && !self.quick
            && profile.raw
        {
            return Some(management::Command::EditRaw(index));
        }
        if self.quick || active.is_some() {
            self.error.template.map(management::Command::EditTemplate)
        } else {
            None
        }
    }

    pub(super) fn key(&mut self, app: &mut App, key: KeyEvent) -> Option<Action> {
        let press = key.kind == KeyEventKind::Press;
        let last = self.last.get();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.offset = self.offset.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.offset = self.offset.saturating_add(1).min(last)
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.horizontal = self.horizontal.saturating_sub(8)
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.horizontal = self.horizontal.saturating_add(8)
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.offset = 0;
                self.horizontal = 0;
            }
            KeyCode::End | KeyCode::Char('G') => self.offset = last,
            KeyCode::Char('6') if press => {
                app.page = Page::Logs;
                app.logs.show_recent();
                return Some(Action::Continue);
            }
            KeyCode::F(2) if press => return Some(app.management.diagnose()),
            KeyCode::Char('e') if press => return self.source(app).map(Action::Manage),
            KeyCode::Char('v') if press && self.quick && !app.read_only() => {
                return Some(if app.management.snapshot.quick_pending {
                    Action::Manage(management::Command::QuickResume)
                } else if self.error.stage == "Install kernel" {
                    Action::Manage(management::Command::QuickInstallKernel)
                } else {
                    return None;
                });
            }
            KeyCode::Char('v') if press && !app.read_only() => {
                // When applying another profile failed the running config is
                // the old one. Retry the original selection by name.
                if let Some(name) = &self.error.profile {
                    return app
                        .management
                        .snapshot
                        .profiles
                        .iter()
                        .position(|profile| &profile.name == name)
                        .map(|index| Action::Manage(management::Command::ActivateProfile(index)));
                }
                return Some(Action::Send(Command::Check));
            }
            _ => {}
        }
        None
    }

    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect, app: &App) {
        let error = &self.error;
        let rows = error.details.lines().count() as u16;
        let popup = centered(area, 92, (rows + 8).clamp(11, 20));
        frame.render_widget(Clear, popup);
        let inner = panel(
            frame,
            popup,
            Line::styled(
                format!(" {} failed · {} ", error.operation, error.stage),
                Theme::ERROR,
            ),
        );
        let [source, details, recovery, hints] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let data = &app.management.snapshot;
        let target = self.source(app);
        let path = match target {
            Some(management::Command::EditTemplate(template)) => format!(
                "{}/templates/{}",
                data.data_dir,
                Template::filename(template)
            ),
            Some(management::Command::EditRaw(index)) => {
                format!("Native profile · {}", data.profiles[index].name)
            }
            Some(management::Command::EditConfigSource) => {
                home_path(data.native_source.as_ref().unwrap())
            }
            _ if self.error.profile.is_some() => format!(
                "Profile · {}",
                self.error.profile.as_deref().unwrap_or_default()
            ),
            _ if self.quick => format!("Target · {}", data.quick_target),
            _ => home_path(&app.config_path),
        };
        frame.render_widget(
            Line::styled(privacy::display(&path, app.privacy_mask), Theme::LABEL),
            source,
        );
        let safe = privacy::display(&error.details, app.privacy_mask);
        // Keep the fatal field visible even when a snapshot path fills an
        // entire terminal row. Horizontal pan switches back to raw lines.
        let mut lines = Vec::new();
        for line in safe.lines() {
            let lower = line.to_ascii_lowercase();
            let color = if ["fatal", "error", "failed", "invalid"]
                .iter()
                .any(|s| lower.contains(s))
            {
                Theme::ERROR
            } else {
                Theme::TEXT
            };
            if self.horizontal == 0 && !line.is_empty() {
                let width = details.width.max(1);
                let mut push = |part: &str| {
                    lines.extend(
                        wrapped_lines(part, width, usize::MAX)
                            .into_iter()
                            .map(|row| Line::styled(row, color)),
                    );
                };
                if line.cell_width() > width
                    && let Some((_, reason)) = line.rsplit_once(": ")
                {
                    push(&line[..line.len() - reason.len() - 1]);
                    push(reason);
                } else {
                    push(line);
                }
            } else {
                lines.push(Line::styled(line, color));
            }
        }
        let last = lines.len().saturating_sub(usize::from(details.height)) as u16;
        self.last.set(last);
        frame.render_widget(
            Paragraph::new(lines).scroll((self.offset.min(last), self.horizontal)),
            details,
        );
        let (status, color) = match error.recovery {
            Recovery::Failed => (
                "Rollback failed · inspect logs before retrying",
                Theme::ERROR,
            ),
            Recovery::Restored => ("Previous configuration restored", Theme::OK),
            Recovery::NotReported => ("↑↓ Scroll   ←→ Pan   Home Reset", Theme::MUTED),
        };
        frame.render_widget(Line::styled(status, color), recovery);
        let mut keys = String::new();
        if target.is_some() {
            keys.push_str("e Edit   ");
        }
        if !app.read_only() {
            if self.quick {
                keys.push_str("r Re-enter   ");
            }
            if !self.quick || data.quick_pending || error.stage == "Install kernel" {
                keys.push_str(if error.profile.is_some() {
                    "v Retry apply   "
                } else {
                    "v Retry   "
                });
            }
        }
        keys.push_str("F2 Doctor   6 Logs   Esc Back");
        frame.render_widget(Line::styled(keys, Theme::key()), hints);
    }
}
