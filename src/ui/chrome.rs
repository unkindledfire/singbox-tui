//! The first two rows and the last row have the same role on every page.
use super::{
    app::{App, Hit, Page, display_text},
    design::{Hint, Theme, hints},
    runtime::bytes,
    view::{elide, kernel_status, tail},
};
use crate::{clash_api::Health, core::KernelState, privacy};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
};

const EXITS: &[Hint] = &[("q", "Quit")];
const GLOBAL: &[Hint] = &[(":", "Actions"), ("?", "Help")];

pub(super) fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let exits = hints(EXITS, area.width.saturating_sub(9));
    let reserved = exits.width() as u16;
    let width = area.width.saturating_sub(reserved + 1);
    frame.render_widget(exits.right_aligned(), area);
    let running = matches!(app.state, KernelState::Running { .. });
    let (mut state, color) = kernel_status(&app.state);
    if running && area.width < 112 {
        state = "Running".into();
    }
    let dot = if running { '●' } else { '○' };
    let mut line = Line::from(vec![
        Span::styled(" boxtui ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("{dot} {state}"), color),
    ]);
    let data = &app.management.snapshot;
    let progress = app.runtime.latency_status();
    let activity = app
        .checking_config
        .then_some("Checking configuration…")
        .or(app.management.busy)
        .or(progress.as_deref())
        .or(app.runtime.busy);
    let health = app
        .runtime
        .health_label()
        .filter(|_| running && app.runtime.health != Some(Health::Online));
    let compact = area.width < 100;
    let mut fields = Vec::new();
    if app.privacy_mask {
        fields.push("Privacy".to_owned());
    }
    if running && let Some(mode) = app.runtime.mode {
        fields.push(mode.to_string());
    }
    if data.mixed_port != 0 {
        fields.push(format!(":{}", data.mixed_port));
    }
    if data.lan {
        fields.push("LAN".into());
    }
    let activity = activity.map(|a| {
        if compact && running {
            compact_activity(a)
        } else {
            a
        }
    });
    let message = activity.map(|a| (a, Theme::ACCENT)).or(health);
    let free = |line: &Line<'_>| width.saturating_sub(line.width() as u16);
    for field in fields {
        let needed = field.cell_width() + 1 + message.map_or(0, |(text, _)| text.cell_width() + 1);
        if free(&line) >= needed || field == "Privacy" {
            line.push_span(Span::styled(format!(" {field}"), Theme::LABEL));
        }
    }
    if let Some((text, color)) = message {
        line.push_span(Span::styled(elide(&format!(" {text}"), free(&line)), color));
    }
    let mut rates = Vec::new();
    if running && !app.runtime.stale() {
        for (arrow, value, color) in [
            ('↑', app.runtime.traffic.up, Theme::OK),
            ('↓', app.runtime.traffic.down, Theme::ACCENT),
        ] {
            let rate = if compact {
                let (v, u) = match value {
                    0..1024 => (value, "B"),
                    1024..1_048_576 => (value / 1024, "K"),
                    _ => (value / 1_048_576, "M"),
                };
                format!(" {arrow}{v}{u}/s")
            } else {
                format!("  {arrow} {}/s", bytes(value))
            };
            rates.push(Span::styled(rate, color));
        }
    }
    let rate_width = rates.iter().map(|s| s.width() as u16).sum::<u16>();
    if rate_width + 4 > free(&line) {
        rates.clear();
    }
    let available = free(&line).saturating_sub(if rates.is_empty() { 0 } else { rate_width });
    let file = app
        .config_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let profile = data
        .active_profile
        .as_deref()
        .or_else(|| data.has_config.then_some(file.as_ref()));
    if let Some(name) = profile
        && available >= 4
    {
        let name = privacy::display(name, app.privacy_mask);
        line.push_span(Span::styled(
            format!("  {}", elide(&display_text(&name), available - 2)),
            Theme::LABEL,
        ));
    }
    line.spans.extend(rates);
    frame.render_widget(line, Rect { width, ..area });
}

fn compact_activity(activity: &str) -> &str {
    match activity {
        "Checking configuration…" => "Checking config…",
        "Applying configuration…" => "Applying config…",
        "Rolling back configuration…" => "Rolling back…",
        "Fetching subscriptions…" => "Fetching subs…",
        "Importing subscription…" => "Importing sub…",
        "Updating network settings…" => "Network update…",
        "Checking for updates…" => "Checking update…",
        "Refreshing runtime data…" => "Refreshing data…",
        activity => activity,
    }
}

pub(super) fn draw_tabs(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let full = [
        "1 Dashboard",
        "2 Proxies",
        "3 Profiles",
        "4 Rules",
        "5 Connections",
        "6 Logs",
        "7 Settings",
    ];
    let short = [
        "1 Dash", "2 Proxy", "3 Files", "4 Rules", "5 Conn", "6 Logs", "7 Setup",
    ];
    let titles = [full, short]
        .into_iter()
        .find(|labels| labels.iter().map(|s| s.len() + 2).sum::<usize>() <= usize::from(area.width))
        .unwrap_or(["1", "2", "3", "4", "5", "6", "7"]);
    let mut x = area.x;
    for (page, title) in Page::ALL.into_iter().zip(titles) {
        let label = if area.width >= 21 {
            format!(" {title} ")
        } else {
            title.into()
        };
        let width = label.cell_width();
        if page == Page::Settings {
            x = area.right().saturating_sub(width);
        }
        let hit = Rect { x, width, ..area }.intersection(area);
        frame.render_widget(Line::styled(label, Theme::tab(page == app.page)), hit);
        app.hits.0.push((hit, Hit::Page(page)));
        x = x.saturating_add(width);
    }
}

fn search(app: &App) -> Option<(&str, bool)> {
    match app.page {
        Page::Proxies => Some((
            &app.runtime.proxies.search.query,
            app.runtime.proxies.search.active,
        )),
        Page::Connections => Some((
            &app.runtime.connections.search.query,
            app.runtime.connections.search.active,
        )),
        Page::Logs => Some((&app.logs.query, app.logs.searching)),
        _ => None,
    }
}

fn actions(app: &App, has_rows: bool) -> Vec<Hint> {
    let manager = &app.management;
    let stopped = matches!(app.state, KernelState::Stopped | KernelState::Failed);
    let running = matches!(app.state, KernelState::Running { .. });
    let online = running && app.runtime.health == Some(Health::Online);
    let filtered = search(app).is_some_and(|(text, _)| !text.is_empty());
    let search_hint = if filtered {
        ("Esc", "Clear filter")
    } else {
        ("/", "Search")
    };
    let switch = ("Tab", "Switch pane");
    match app.page {
        Page::Profiles => {
            if manager.focus_profiles && manager.selected_profile().is_some() {
                vec![("a", "Add"), ("Enter", "Apply"), ("e", "Edit")]
            } else if !manager.focus_profiles && manager.selected_subscription().is_some() {
                vec![("a", "Add"), switch, ("e", "Edit")]
            } else {
                vec![("a", "Add"), switch]
            }
        }
        Page::Settings => manager.settings_hint().into_iter().collect(),
        Page::Rules if stopped => vec![("s", "Start"), ("←/→", "Section")],
        Page::Rules => vec![("←/→", "Section"), ("Enter", "Edit")],
        Page::Dashboard => {
            let mut keys = Vec::with_capacity(3);
            if super::dashboard::has_quick_start(app) {
                keys.push(("Enter", "Open"));
            }
            if stopped {
                keys.push(("s", "Start"));
            } else if running {
                keys.push(("x", "Stop"));
                if keys.len() == 1 {
                    keys.push(("r", "Restart"));
                }
                keys.push(("m", "Mode"));
            }
            keys
        }
        _ if stopped && filtered => vec![("s", "Start"), search_hint],
        _ if stopped => vec![("s", "Start")],
        _ if !running => vec![],
        Page::Proxies => {
            if app.runtime.groups.is_empty() {
                vec![]
            } else if app.runtime.proxies.focus_nodes && has_rows && online {
                vec![("Enter", "Select"), ("t", "Test"), search_hint]
            } else {
                vec![switch, search_hint]
            }
        }
        Page::Connections => {
            let connections = &app.runtime.connections;
            let mut keys = Vec::with_capacity(3);
            if online && has_rows && connections.selected().is_some() {
                keys.push(("x", "Disconnect"));
            }
            if connections.has_connections() || filtered {
                keys.push(search_hint);
            }
            if connections.paused {
                keys.push(("Space", "Resume"));
            } else if connections.has_connections() {
                keys.push(("Space", "Pause"));
            }
            keys
        }
        Page::Logs => {
            let toggle = if app.logs.pause_at.is_some() {
                "Resume"
            } else {
                "Pause"
            };
            vec![("f", "Filter"), search_hint, ("Space", toggle)]
        }
    }
}

pub(super) fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &mut App, has_rows: bool) {
    // Reserve the same two right-aligned targets on every page. Dialogs and
    // text input keep the anchors dimmed and take exclusive control of input.
    let editing = search(app).is_some_and(|(_, active)| active);
    let blocked = app.menu.is_some()
        || app.management.modal.is_some()
        || app.confirm.is_some()
        || app.help
        || editing;
    let mut global = hints(GLOBAL, area.width);
    let width = global.width() as u16;
    let start = area.right().saturating_sub(width);
    if blocked {
        for span in &mut global.spans {
            span.style = Style::default().fg(Theme::MUTED);
        }
    } else {
        let mut x = start;
        for chunk in global.spans.chunks(3) {
            let [separator, key, label] = chunk else {
                continue;
            };
            x += separator.width() as u16;
            let size = (key.width() + label.width()) as u16;
            let hit = if key.content == ":" {
                Hit::Actions
            } else {
                Hit::Help
            };
            app.hits.0.push((Rect::new(x, area.y, size, 1), hit));
            x += size;
        }
    }
    frame.render_widget(global.right_aligned(), area);
    let area = Rect {
        width: area.width.saturating_sub(width + 1),
        ..area
    };
    if let Some(menu) = &app.menu {
        frame.render_widget(hints(menu.hints(), area.width), area);
        return;
    }
    if let Some(modal) = &app.management.modal {
        let keys = modal.hints(app.privacy_mask);
        frame.render_widget(hints(keys, area.width), area);
        return;
    }
    if app.confirm.is_some() || app.help {
        let keys: &[Hint] = if app.confirm.is_some() {
            &[("Enter", "Confirm"), ("Esc", "Cancel")]
        } else {
            &[("Esc", "Close help")]
        };
        frame.render_widget(hints(keys, area.width), area);
        return;
    }
    if let Some((query, true)) = search(app) {
        let keys = hints(
            &[("Enter", "Apply"), ("Esc", "Clear")],
            area.width.saturating_sub(8),
        );
        let [left, right] = Layout::horizontal([
            Constraint::Length(keys.width() as u16 + 2),
            Constraint::Min(0),
        ])
        .areas(area);
        frame.render_widget(keys, left);
        let text = if app.privacy_mask && !query.is_empty() {
            privacy::HIDDEN.to_string()
        } else {
            display_text(query)
        };
        let text = tail(&text, right.width.saturating_sub(2));
        frame.render_widget(
            Line::from(vec![
                Span::styled("/", Theme::key()),
                Span::raw(text),
                Span::styled("▏", Theme::ACCENT),
            ]),
            right,
        );
        return;
    }
    let keys = actions(app, has_rows);
    frame.render_widget(hints(&keys, area.width), area);
}
