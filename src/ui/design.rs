//! Shared terminal colours, panel geometry and keyboard hints.
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Padding},
};

use super::view::{elide, tail};
use std::path::Path;

/// Collapse the home directory only at a complete path component boundary.
/// Keep the original path for all filesystem operations.
pub(super) fn home_path(path: &Path) -> String {
    if let Some(home) = std::env::home_dir().filter(|home| home.is_absolute())
        && let Ok(relative) = path.strip_prefix(home)
    {
        if relative.as_os_str().is_empty() {
            return "~".into();
        }
        let relative = relative.to_string_lossy();
        #[cfg(windows)]
        let relative = relative.replace('\\', "/");
        return format!("~/{relative}");
    }
    path.to_string_lossy().into_owned()
}

pub(super) fn middle_elide(text: &str, width: u16) -> String {
    if text.cell_width() <= width || width < 4 {
        return elide(text, width);
    }
    // Keep the home marker intact and spend the remaining cells on the
    // filename and its nearest parent directories.
    let mut result = if text.starts_with("~/") {
        "~/…".to_owned()
    } else {
        elide(text, width / 3)
    };
    let suffix = tail(text, width - result.cell_width());
    // Prefer whole trailing path components when a directory is omitted.
    if let Some(i) = suffix.find(['/', '\\'])
        && suffix[i..].len() > 1
    {
        result.push_str(&suffix[i..]);
    } else {
        result.push_str(suffix);
    }
    result
}

pub(super) struct Theme;

impl Theme {
    pub const ACCENT: Color = Color::Cyan;
    pub const MUTED: Color = Color::DarkGray;
    pub const LABEL: Color = Color::Gray;
    pub const OK: Color = Color::Green;
    pub const WARN: Color = Color::Yellow;
    pub const ERROR: Color = Color::Red;
    pub const TEXT: Color = Color::Reset;
    pub const SELECTION: Color = Color::Rgb(42, 60, 72);
    pub const INK: Color = Color::Black;

    pub fn key() -> Style {
        Style::default()
            .fg(Self::ACCENT)
            .add_modifier(Modifier::BOLD)
    }

    pub fn tab(active: bool) -> Style {
        if active {
            Self::key().fg(Self::INK).bg(Self::ACCENT)
        } else {
            Style::default().fg(Self::MUTED)
        }
    }
}

pub(super) fn toggle(on: bool) -> Span<'static> {
    if on {
        Span::styled("● On", Theme::OK)
    } else {
        Span::styled("○ Off", Theme::MUTED)
    }
}

pub(super) fn focus_row(selected: bool, focused: bool) -> Style {
    if selected && focused {
        Style::default().bg(Theme::SELECTION)
    } else {
        Style::default()
    }
}

pub(super) fn panel(frame: &mut Frame<'_>, area: Rect, title: impl Into<Line<'static>>) -> Rect {
    titled_panel(frame, area, title, false, Line::default())
}

pub(super) fn focus_panel(frame: &mut Frame<'_>, area: Rect, title: &str, focused: bool) -> Rect {
    titled_panel(frame, area, format!(" {title} "), focused, Line::default())
}

/// Reserve border cells for the title before showing optional status badges.
pub(super) fn titled_panel(
    frame: &mut Frame<'_>,
    area: Rect,
    title: impl Into<Line<'static>>,
    focused: bool,
    right: Line<'static>,
) -> Rect {
    if area.width < 5 || area.height < 3 {
        return area;
    }
    let mut title = title.into();
    if focused {
        title.spans.insert(0, Span::raw(" ▶"));
    }
    let color = if focused { Theme::ACCENT } else { Theme::MUTED };
    let mut block = Block::bordered()
        .border_style(Style::default().fg(color))
        .padding(Padding::horizontal(1));
    if right.width() + title.width() + 3 <= usize::from(area.width) {
        block = block.title(right.right_aligned());
    }
    block =
        block.title(title.style(Style::default().fg(if focused { color } else { Theme::LABEL })));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

pub(super) type Hint = (&'static str, &'static str);

/// Append whole shortcuts only. Do not leave a dangling key on narrow screens.
pub(super) fn hints(actions: &[Hint], width: u16) -> Line<'static> {
    let mut spans = Vec::new();
    let mut left = width;
    for &(key, label) in actions.iter().take(3) {
        let separator = if spans.is_empty() { "" } else { " · " };
        let needed = separator.cell_width() + key.cell_width() + 1 + label.cell_width();
        if needed > left {
            continue;
        }
        left -= needed;
        spans.push(Span::styled(separator, Theme::MUTED));
        spans.push(Span::styled(key, Theme::key()));
        spans.push(Span::styled(format!(" {label}"), Theme::MUTED));
    }
    Line::from(spans)
}

pub(super) struct EmptyState<'a> {
    pub title: &'a str,
    pub reason: &'a str,
    pub action: Option<Hint>,
}

impl<'a> EmptyState<'a> {
    pub fn new(title: &'a str, reason: &'a str, action: Option<Hint>) -> Self {
        Self {
            title,
            reason,
            action,
        }
    }

    pub fn stopped(reason: &'a str) -> Self {
        Self::new("Kernel stopped", reason, Some(("s", "Start")))
    }

    pub fn draw(&self, frame: &mut Frame<'_>, area: Rect) {
        if area.is_empty() {
            return;
        }
        let mut lines = vec![Line::styled(
            elide(&format!("○ {}", self.title), area.width),
            Theme::LABEL,
        )];
        let action = self.action.map(|hint| hints(&[hint], area.width));
        if area.height >= 2 + u16::from(action.is_some()) && !self.reason.is_empty() {
            lines.push(Line::styled(elide(self.reason, area.width), Theme::MUTED));
        }
        if let Some(hint) = action
            && hint.width() != 0
            && area.height >= 2
        {
            lines.push(hint);
        }
        let y = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        for (offset, line) in lines.into_iter().enumerate() {
            frame.render_widget(
                line.centered(),
                Rect::new(area.x, y + offset as u16, area.width, 1),
            );
        }
    }
}
