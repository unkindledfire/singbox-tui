//! Active rules come from the controller. DNS and inbound tabs describe local
//! templates only, so a raw profile is never mistaken for a managed profile.
use std::path::Path;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};
use tokio::task::JoinHandle;

use super::{
    app::{Action, App, Hit, Page, display_text},
    design::{EmptyState, Theme, focus_panel, focus_row},
    runtime::Cursor,
    view::elide,
};
use crate::{
    config,
    core::KernelState,
    management::{Command, Template},
    privacy,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Section {
    #[default]
    Routing,
    Dns,
    Inbounds,
}

impl Section {
    const ALL: [Self; 3] = [Self::Routing, Self::Dns, Self::Inbounds];

    pub(super) fn template(self) -> Template {
        match self {
            Self::Routing => Template::Routing,
            Self::Dns => Template::Dns,
            Self::Inbounds => Template::Inbounds,
        }
    }
}

#[derive(Default)]
pub(super) struct Rules {
    pub section: Section,
    pub rows: Option<Vec<String>>,
    cursor: Cursor,
    routing: Cursor,
}

impl Rules {
    pub fn key(&mut self, code: KeyCode, rule_count: usize) -> Action {
        let index = self.section as usize;
        match code {
            KeyCode::Left => self.section = Section::ALL[(index + 2) % 3],
            KeyCode::Right => self.section = Section::ALL[(index + 1) % 3],
            KeyCode::Char('R') => return Action::Runtime(crate::clash_api::Command::Refresh),
            KeyCode::Enter | KeyCode::Char('a' | 'd' | 'n') => {
                self.section = match code {
                    KeyCode::Char('a') => Section::Routing,
                    KeyCode::Char('d') => Section::Dns,
                    KeyCode::Char('n') => Section::Inbounds,
                    _ => self.section,
                };
                return Action::Manage(Command::EditTemplate(self.section.template()));
            }
            _ if self.section == Section::Routing => self.routing.key(code, rule_count),
            _ => self
                .cursor
                .key(code, self.rows.as_ref().map_or(0, Vec::len)),
        }
        Action::Continue
    }
}

/// Load only the selected local template. A new UI session after editing
/// starts with a fresh reader, so it cannot reuse the pre-edit result.
#[derive(Default)]
pub(super) struct Reader {
    requested: Option<Section>,
    pending: Option<JoinHandle<Vec<String>>>,
}

impl Reader {
    pub fn sync(&mut self, app: &mut App) {
        let view = &mut app.management.rules;
        let data = &app.management.snapshot.data_dir;
        let target =
            (app.page == Page::Rules && view.section != Section::Routing && !data.is_empty())
                .then_some(view.section);
        if self.requested == target {
            return;
        }
        if let Some(previous) = self.pending.take() {
            previous.abort();
        }
        self.requested = target;
        view.rows = None;
        view.cursor = Cursor::default();
        if let Some(section) = target {
            let path = Path::new(data)
                .join("templates")
                .join(section.template().filename());
            self.pending = Some(tokio::task::spawn_blocking(move || {
                std::fs::read(path)
                    .ok()
                    .and_then(|bytes| config::parse_native_json(&bytes).ok())
                    .map(|value| summarize(section, &value))
                    .unwrap_or_else(|| {
                        vec!["Cannot read template. Check the file and JSON syntax.".into()]
                    })
            }));
        }
    }

    pub async fn next(&mut self) -> Vec<String> {
        let Some(job) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        let rows = job
            .await
            .unwrap_or_else(|_| vec!["Template task failed".into()]);
        self.pending = None;
        rows
    }
}

// Only list safe summary fields. Inbound definitions can contain credentials.
fn summarize(section: Section, value: &serde_json::Value) -> Vec<String> {
    let items = if section == Section::Dns {
        &value["servers"]
    } else {
        value
    };
    let mut rows = Vec::new();
    if let Some(entries) = items.as_array() {
        for entry in entries {
            let kind = entry["type"].as_str().unwrap_or("—");
            let tag = entry["tag"].as_str().unwrap_or("untagged");
            let port = entry["listen_port"]
                .as_u64()
                .map_or(String::new(), |p| format!("   :{p}"));
            rows.push(display_text(&format!("{tag}   ·   {kind}{port}")));
        }
    }
    rows
}

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let section = app.management.rules.section;
    let template = app.management.rules.rows.as_deref().unwrap_or_default();
    let rules = &app.runtime.rules;
    let focused = if section == Section::Routing {
        matches!(app.state, KernelState::Running { .. }) && !rules.is_empty()
    } else {
        !template.is_empty()
    };
    let inner = focus_panel(frame, area, "Rules", focused);
    if inner.is_empty() {
        return;
    }
    let mut x = inner.x;
    for (tab, label) in
        Section::ALL
            .into_iter()
            .zip([" Routing / Rule Sets ", " DNS ", " Inbounds "])
    {
        let width = label.cell_width().min(inner.right().saturating_sub(x));
        if width == 0 {
            break;
        }
        let rect = Rect::new(x, inner.y, width, 1);
        let style = if tab == section {
            Theme::key().add_modifier(Modifier::UNDERLINED)
        } else {
            Theme::tab(false)
        };
        frame.render_widget(Line::styled(label, style), rect);
        app.hits.0.push((rect, Hit::Rules(tab)));
        x = x.saturating_add(width + 1);
    }
    let header = inner.height.min(2);
    if header == 2 {
        let source = if section == Section::Routing {
            String::new()
        } else {
            elide(
                &format!("── Local template · {} ", section.template().filename()),
                inner.width,
            )
        };
        let line = "─".repeat(usize::from(inner.width - source.cell_width()));
        let divider = Rect::new(inner.x, inner.y + 1, inner.width, 1);
        frame.render_widget(
            Line::styled(format!("{source}{line}"), Theme::MUTED),
            divider,
        );
    }
    let body = Rect::new(
        inner.x,
        inner.y + header,
        inner.width,
        inner.height - header,
    );
    let (cursor, len) = if section == Section::Routing {
        let empty = match app.state {
            KernelState::Stopped | KernelState::Failed => Some(EmptyState::stopped(
                "Start sing-box to see active routing rules.",
            )),
            KernelState::Starting => Some(EmptyState::new(
                "Starting kernel",
                "Waiting for routing rules",
                None,
            )),
            _ if rules.is_empty()
                && app.runtime.health != Some(crate::clash_api::Health::Online) =>
            {
                Some(EmptyState::new(
                    "Rules unavailable",
                    "Check the Clash API connection.",
                    Some((":", "Actions")),
                ))
            }
            _ if rules.is_empty() => Some(EmptyState::new(
                "No active rules",
                "Waiting for rules from the controller.",
                Some((":", "Actions")),
            )),
            _ => None,
        };
        if let Some(empty) = empty {
            empty.draw(frame, body);
            return;
        }
        (&mut app.management.rules.routing, rules.len())
    } else {
        if template.is_empty() {
            let title = if app.management.rules.rows.is_some() {
                "Empty template"
            } else {
                "Loading template…"
            };
            EmptyState::new(
                title,
                "Only local template entries are listed here.",
                Some(("Enter", "Edit")),
            )
            .draw(frame, body);
            return;
        }
        (&mut app.management.rules.cursor, template.len())
    };
    for (row, index) in cursor.window(len, body.height).enumerate() {
        let text = if section == Section::Routing {
            let rule = &rules[index];
            display_text(&format!(
                "{}  {}  →  {}",
                rule.kind, rule.payload, rule.proxy
            ))
        } else {
            template[index].clone()
        };
        let text = privacy::display(&text, app.privacy_mask);
        let rect = Rect::new(body.x, body.y + row as u16, body.width, 1);
        frame
            .buffer_mut()
            .set_style(rect, focus_row(cursor.index == index, focused));
        frame.render_widget(Span::raw(elide(&text, body.width)), rect);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, style::Color};

    use super::*;

    #[test]
    fn section_navigation_and_focus_have_distinct_styles() {
        for (width, height) in [(80, 24), (120, 36)] {
            let mut app = App::new("config.json".into());
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| draw(frame, frame.area(), &mut app))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 0)].fg, Theme::MUTED);
            assert_eq!(buffer[(3, 1)].symbol(), "R");
            assert_eq!(buffer[(3, 1)].fg, Theme::ACCENT);
            assert_eq!(buffer[(3, 1)].bg, Color::Reset);
            assert!(buffer[(3, 1)].modifier.contains(Modifier::UNDERLINED));
            for symbol in ["D", "I"] {
                let x = (0..width)
                    .find(|&x| buffer[(x, 1)].symbol() == symbol)
                    .unwrap();
                assert_eq!(buffer[(x, 1)].fg, Theme::MUTED);
            }
            assert_eq!(buffer[(2, 2)].symbol(), "─");
            assert_eq!(buffer[(2, 2)].fg, Theme::MUTED);

            app.management.rules.section = Section::Dns;
            app.management.rules.rows = Some(vec!["local-resolver   ·   local".into()]);
            terminal
                .draw(|frame| draw(frame, frame.area(), &mut app))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row = |y| -> String { (0..width).map(|x| buffer[(x, y)].symbol()).collect() };
            assert!(row(0).contains("▶ Rules"));
            assert_eq!(buffer[(3, 1)].fg, Theme::MUTED);
            assert!(row(2).contains("Local template · dns.json"));
            assert!(row(3).contains("local-resolver"));
            assert_eq!(buffer[(2, 3)].bg, Theme::SELECTION);
        }
    }
}
