//! The first two rows and the last row have the same role on every page.
use super::{
    actions::Id,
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
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

const EXITS: &[Hint] = &[("q", "Quit")];
const GLOBAL: &[Hint] = &[(":", "Actions"), ("?", "Help")];

pub(super) fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let exits = hints(EXITS, area.width.saturating_sub(7));
    let width = area.width.saturating_sub(exits.width() as u16 + 1);
    frame.render_widget(exits.right_aligned(), area);
    let running = matches!(app.state, KernelState::Running { .. });
    let starting = matches!(app.state, KernelState::Starting);
    let read_only = app.read_only();

    let tun = if app.flow.access_known && running && !read_only {
        Some(app.flow.tun)
    } else if !running && !starting && !read_only {
        Some(false)
    } else {
        None
    };
    let lan = if running && !read_only {
        app.flow
            .mixed
            .map(|(bind, _)| !bind.ip().is_loopback())
            .or(app.flow.running_lan)
    } else if !running && !starting && !read_only {
        Some(false)
    } else {
        None
    };
    let port = if running && !read_only {
        app.flow
            .mixed
            .map(|(bind, _)| bind.port())
            .or(app.flow.running_port)
    } else {
        None
    };
    let (mut state, mut color) = kernel_status(&app.state);
    let short_state = if read_only {
        color = Theme::WARN;
        state = match app.flow.owner {
            crate::core::ownership::RuntimeOwnership::ExternalService {
                main_pid: Some(pid),
            } => {
                format!("boxtui-core.service PID {pid} · F4")
            }
            owner => owner.label().to_owned(),
        };
        match app.flow.owner {
            crate::core::ownership::RuntimeOwnership::ExternalService { .. } => "Service · F4",
            _ => "Read-only · F4",
        }
    } else {
        match app.state {
            KernelState::Running { attached: true, .. } => "Attached",
            KernelState::Running { .. } => "Running",
            KernelState::Starting => "Starting",
            KernelState::Stopped => "Stopped",
            KernelState::Failed => "Failed",
        }
    };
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
    let live = running && app.runtime.health == Some(Health::Online) && !app.runtime.up.is_empty();
    let mode = app
        .runtime
        .mode
        .filter(|_| running)
        .map_or_else(|| "Mode —".to_owned(), |mode| mode.to_string());
    let data = &app.management.snapshot;
    let file = app
        .config_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let profile = data
        .active_profile
        .as_deref()
        .or_else(|| data.has_config.then_some(file.as_ref()))
        .filter(|_| !read_only)
        .map(|name| display_text(&privacy::display(name, app.privacy_mask)));

    // Try increasingly compact forms before dropping any field. Keep both rates
    // together and reserve a few cells for a profile even when its name is long.
    for level in 0..=3 {
        let compact = level > 0;
        let separator = if level >= 2 { "·" } else { " · " };
        let dot = if running { '●' } else { '○' };
        let mut line = Line::default();
        if level <= 1 {
            line.push_span(Span::styled(" boxtui ", Modifier::BOLD));
        }
        let status = if level == 3 || level >= 1 && area.width < 110 {
            short_state
        } else {
            &state
        };
        line.push_span(Span::styled(format!("{dot} {status}"), color));
        status_field(&mut line, separator, network_badge("TUN", tun, Theme::WARN));
        if app.privacy_mask {
            status_field(&mut line, separator, Span::styled("Privacy", Theme::ACCENT));
        }
        let flags = [
            Span::styled(mode.clone(), Theme::ACCENT),
            Span::styled(
                match port {
                    Some(port) => format!("Mixed :{port}"),
                    None => "Mixed —".into(),
                },
                Theme::LABEL,
            ),
            network_badge("LAN", lan, Theme::ACCENT),
        ];
        for flag in flags {
            if level < 3
                || line.width() + usize::from(separator.cell_width()) + flag.width()
                    <= usize::from(width)
            {
                status_field(&mut line, separator, flag);
            }
        }

        let rate = |arrow: char, value, color: Color| {
            Span::styled(
                if !live {
                    format!("{arrow}—")
                } else if compact {
                    format!("{arrow}{}/s", compact_rate(value))
                } else {
                    format!("{arrow} {}/s", bytes(value))
                },
                color,
            )
        };
        let up = rate('↑', app.runtime.traffic.up, Theme::OK);
        let down = rate('↓', app.runtime.traffic.down, Theme::ACCENT);
        let rate_gap = if compact { " " } else { "  " };
        let rate_width =
            separator.cell_width() + rate_gap.cell_width() + (up.width() + down.width()) as u16;
        let message = activity
            .map(|text| {
                let text = if compact && running {
                    match (area.width, text) {
                        (..=89, "Checking configuration…") => "Check…",
                        (..=89, "Fetching subscriptions…") => "Fetch…",
                        _ => compact_activity(text),
                    }
                } else {
                    text
                };
                (text, Theme::ACCENT)
            })
            .or(health);
        let message_width =
            message.map_or(0, |(text, _)| separator.cell_width() + text.cell_width());
        let profile_min = profile
            .as_deref()
            .map_or(0, |name| separator.cell_width() + name.cell_width().min(8));
        let free = width.saturating_sub(line.width() as u16);
        if level < 3 && free < rate_width + message_width + profile_min {
            continue;
        }
        let show_rates = free >= rate_width;
        let mut left = free.saturating_sub(if show_rates { rate_width } else { 0 });
        if let Some((text, color)) = message
            && left > separator.cell_width()
        {
            let reserved = if profile.is_some() && running {
                separator.cell_width() + 4
            } else {
                0
            };
            let message = elide(
                text,
                (left - separator.cell_width()).saturating_sub(reserved),
            );
            left -= separator.cell_width() + message.cell_width();
            status_field(&mut line, separator, Span::styled(message, color));
        }
        if let Some(name) = &profile
            && left > separator.cell_width()
        {
            let name = elide(name, left - separator.cell_width());
            status_field(&mut line, separator, Span::styled(name, Theme::LABEL));
        }
        if show_rates {
            status_field(&mut line, separator, up);
            line.push_span(rate_gap);
            line.push_span(down);
        }
        frame.render_widget(line, Rect { width, ..area });
        break;
    }
}

fn status_field(line: &mut Line<'static>, separator: &'static str, value: Span<'static>) {
    line.push_span(Span::styled(separator, Theme::MUTED));
    line.push_span(value);
}

fn network_badge(label: &str, status: Option<bool>, color: Color) -> Span<'static> {
    match status {
        Some(true) => Span::styled(
            format!("{label} ON"),
            Style::default()
                .bg(color)
                .fg(Theme::INK)
                .add_modifier(Modifier::BOLD),
        ),
        Some(false) => Span::styled(format!("{label} OFF"), Theme::LABEL),
        None => Span::styled(format!("{label} ?"), Theme::WARN),
    }
}

fn compact_rate(value: u64) -> String {
    let (divisor, unit) = match value {
        0..1024 => (1, "B"),
        1024..1_048_576 => (1024, "K"),
        1_048_576..1_073_741_824 => (1_048_576, "M"),
        1_073_741_824..1_099_511_627_776 => (1_073_741_824, "G"),
        _ => (1_099_511_627_776, "T"),
    };
    let whole = value / divisor;
    if whole < 10 && divisor > 1 {
        format!("{whole}.{}{unit}", (value % divisor) * 10 / divisor)
    } else {
        format!("{whole}{unit}")
    }
}

fn compact_activity(activity: &str) -> &str {
    match activity {
        "Testing latency…" => "Testing…",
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

fn actions(app: &App) -> Vec<Hint> {
    use Id::*;
    let manager = &app.management;
    let stopped = matches!(app.state, KernelState::Stopped | KernelState::Failed);
    let filtered = search(app).is_some_and(|(text, _)| !text.is_empty());
    let search_hint = if filtered {
        ("Esc", "Clear filter")
    } else {
        ("/", "Search")
    };
    let switch = ("h/l", "Switch pane");
    let mut keys = Vec::with_capacity(5);
    let add = |keys: &mut Vec<Hint>, id: Id, label: Option<&'static str>| {
        if id.unavailable(app).is_none() {
            let (key, normal) = id.hint();
            keys.push((key, label.unwrap_or(normal)));
        }
    };
    match app.page {
        Page::Dashboard if stopped => {
            add(&mut keys, Start, None);
            add(&mut keys, QuickImport, None);
            add(&mut keys, Check, Some("Check"));
            if manager.kernel_version.is_none() {
                add(&mut keys, InstallUpdate, Some("Install"));
            }
        }
        Page::Dashboard => {
            add(&mut keys, Stop, None);
            add(&mut keys, Tun, Some("Toggle TUN"));
            add(&mut keys, Lan, Some("Toggle LAN"));
            add(&mut keys, Mode, None);
        }
        Page::Profiles if manager.focus_profiles => {
            add(&mut keys, NewProfile, Some("Add"));
            add(&mut keys, ApplyProfile, Some("Apply"));
            add(&mut keys, EditProfile, Some("Edit"));
            add(&mut keys, Preview, Some("Preview"));
            add(&mut keys, Rollback, Some("Roll back"));
            if keys.len() < 3 {
                keys.push(switch);
            }
        }
        Page::Profiles => {
            add(&mut keys, AddSubscription, Some("Add"));
            keys.push(switch);
            add(&mut keys, ToggleSubscription, Some("Toggle"));
            add(&mut keys, RefreshSubscription, Some("Refresh"));
            add(&mut keys, EditSubscription, Some("Edit"));
        }
        Page::Settings => {
            if !app.read_only() {
                keys.extend(manager.settings_hint());
            }
            add(&mut keys, Network, Some("Network form"));
            add(&mut keys, EditSettings, Some("Settings file"));
            add(&mut keys, Doctor, Some("Doctor"));
        }
        Page::Rules => {
            add(&mut keys, Start, None);
            keys.push(("h/l", "Section"));
            add(&mut keys, EditTemplate, Some("Edit"));
            add(&mut keys, RefreshRules, Some("Refresh"));
        }
        _ if stopped => {
            add(&mut keys, Start, None);
            if app.page == Page::Logs && app.logs.has_output() {
                keys.push(("Enter", "Detail"));
                add(&mut keys, LogLevel, Some("Level"));
            }
            if filtered {
                keys.push(search_hint);
            }
        }
        Page::Proxies => {
            if app.runtime.proxies.focus_nodes {
                add(&mut keys, SelectNode, Some("Select"));
                if app.runtime.can_open_group() {
                    keys.push(("l", "Open group"));
                }
                if app.runtime.in_nested_group() {
                    keys.push(("h", "Back"));
                }
                add(&mut keys, TestNode, Some("Test"));
            } else {
                add(&mut keys, SelectNode, Some("Open"));
                keys.push(switch);
            }
            if !app.runtime.groups.is_empty() {
                keys.push(search_hint);
                add(&mut keys, TestGroup, Some("Group test"));
                add(&mut keys, SortNodes, Some("Sort"));
            }
        }
        Page::Connections => {
            if app.runtime.connections.has_connections() || filtered {
                if app.runtime.connections.selected().is_some() {
                    keys.push(("Enter", "Detail"));
                }
                add(&mut keys, Disconnect, Some("Disconnect"));
                add(
                    &mut keys,
                    DisconnectFiltered,
                    Some(if filtered { "Matches" } else { "All" }),
                );
                keys.push(search_hint);
                let pause_label = if app.runtime.connections.paused {
                    "Resume"
                } else {
                    "Pause"
                };
                add(&mut keys, PauseConnections, Some(pause_label));
                add(&mut keys, SortConnections, Some("Sort"));
            }
        }
        Page::Logs => {
            keys.push(search_hint);
            add(&mut keys, LogLevel, Some("Level"));
            keys.push(("Enter", "Detail"));
            let pause_label = if app.logs.pause_at.is_some() {
                "Resume"
            } else {
                "Pause"
            };
            add(&mut keys, PauseLogs, Some(pause_label));
            add(&mut keys, CopyLogs, Some("Copy"));
            add(&mut keys, ExportLogs, Some("Export"));
        }
    }
    keys
}

pub(super) fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    // Reserve the same two right-aligned targets on every page. Dialogs and
    // text input keep the anchors dimmed and take exclusive control of input.
    let editing = search(app).is_some_and(|(_, active)| active);
    let blocked = app.flow_active()
        || app.detail_open()
        || app.menu.is_some()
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
    if app.flow_active() {
        return;
    }
    if app.confirm.is_some() {
        let approve = if app.explicit_confirm() { "y" } else { "Enter" };
        frame.render_widget(
            hints(&[(approve, "Confirm"), ("Esc", "Cancel")], area.width),
            area,
        );
        return;
    }
    if let Some(menu) = &app.menu {
        frame.render_widget(hints(menu.hints(app.can_detach()), area.width), area);
        return;
    }
    if let Some(modal) = &app.management.modal {
        let keys = modal.hints(app.privacy_mask);
        frame.render_widget(hints(keys, area.width), area);
        return;
    }
    if app.help {
        frame.render_widget(
            hints(&[("↑↓", "Scroll"), ("Esc", "Close help")], area.width),
            area,
        );
        return;
    }
    if app.detail_open() {
        frame.render_widget(
            hints(
                &[("↑↓", "Scroll"), ("Esc", "Back"), ("F8", "Privacy")],
                area.width,
            ),
            area,
        );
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
    let keys = actions(app);
    frame.render_widget(hints(&keys, area.width), area);
}
