use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};

use crate::{
    core::{KernelState, NoticeLevel},
    privacy,
};

use super::{
    app::{App, Hit, HitMap, Page, Toast, display_text},
    manage,
    runtime::{self, bytes, log_color},
};

const EXIT_KEYS: &str = if cfg!(target_os = "linux") {
    "q Detach  Q Stop/exit"
} else {
    "q/Q Stop/exit"
};

pub(super) fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    app.hits.0.clear();
    if area.width < 18 || area.height < 6 {
        frame.render_widget(Line::raw(elide("Resize terminal", area.width)), area);
        return;
    }
    let footer_height = u16::from(area.height > 3);
    let [status, tabs, content, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(footer_height),
    ])
    .areas(area);

    draw_status(frame, status, app);
    draw_tabs(frame, tabs, app);
    let mut has_rows = false;
    match app.page {
        Page::Dashboard => draw_dashboard(frame, content, app),
        Page::Proxies => {
            has_rows =
                runtime::draw_proxies(frame, content, &mut app.runtime, &mut app.hits, app.state);
        }
        Page::Profiles => manage::draw_profiles(frame, content, &mut app.management, &mut app.hits),
        Page::Rules => manage::draw_rules(frame, content, &app.runtime.rules, &mut app.management),
        Page::Connections => {
            has_rows = runtime::draw_connections(
                frame,
                content,
                &mut app.runtime,
                &mut app.hits,
                app.state,
            );
        }
        Page::Logs => draw_logs(frame, content, app),
        Page::Settings => manage::draw_settings(frame, content, &mut app.management),
    }
    if let Some(modal) = &app.management.modal {
        manage::draw_modal(frame, content, modal, app.privacy_mask);
        return;
    }
    if let Some((message, _)) = &app.confirm {
        let popup = centered(content, 58, 6);
        frame.render_widget(Clear, popup);
        let inner = panel(frame, popup, " Confirm ");
        frame.render_widget(
            Paragraph::new(format!("{message}\n\ny / Enter Confirm   Esc Cancel"))
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    if app.help {
        draw_help(frame, content, app);
        return;
    }
    draw_footer(frame, footer, app, has_rows);
    if let Some(toast) = &app.toast {
        draw_toast(frame, area, toast, app.privacy_mask);
    }
}

fn kernel_status(state: &KernelState) -> (String, Color) {
    match state {
        KernelState::Stopped => ("Stopped".into(), Color::DarkGray),
        KernelState::Starting => ("Starting".into(), Color::Yellow),
        KernelState::Running { pid, attached, .. } => {
            let attached = if *attached { " · Attached" } else { "" };
            (format!("Running (PID {pid}){attached}"), Color::Green)
        }
        KernelState::Failed => ("Failed".into(), Color::Red),
    }
}

fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let (name, color) = kernel_status(&app.state);
    let mut segments = vec![
        Span::styled(" boxtui  ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(name, Style::default().fg(color)),
    ];
    if matches!(app.state, KernelState::Running { .. })
        && app.runtime.health != Some(crate::clash_api::Health::Online)
        && let Some((health, color)) = app.runtime.health_label()
    {
        let health = format!(" │ {health}");
        let available = area.width.saturating_sub(status_width(&segments));
        if available > 3 {
            segments.push(Span::styled(
                elide(&health, available),
                Style::default().fg(color),
            ));
        }
    }
    let data = &app.management.snapshot;
    let mut network = Vec::with_capacity(3);
    if let Some(mode) = app.runtime.mode {
        network.push(mode.to_string());
    }
    if data.mixed_port != 0 {
        network.push(format!(":{}", data.mixed_port));
    }
    if data.lan && !network.is_empty() {
        network.push("LAN".into());
    }
    if app.privacy_mask {
        network.push("Privacy".into());
    }

    let test_progress = app.runtime.latency_status();
    let activity = app
        .checking_config
        .then_some("Checking configuration…")
        .or(app.management.busy)
        .or(test_progress.as_deref())
        .or(app.runtime.busy);
    let available = area.width.saturating_sub(status_width(&segments));
    let mut separator = "  │  ";
    let mut network_label = if network.is_empty() {
        String::new()
    } else {
        format!("{separator}{}", network.join("  "))
    };
    let mut activity_label = activity.map(|activity| format!("{separator}{activity}"));
    if let Some(activity) = activity
        && network_label.cell_width() + activity_label.as_deref().unwrap_or("").cell_width()
            > available
    {
        separator = " │ ";
        if !network.is_empty() {
            network_label = format!("{separator}{}", network.join(" "));
        }
        activity_label = Some(format!("{separator}{}", compact_activity(activity)));
    }

    if fits_status(&segments, &network_label, area.width) {
        segments.push(Span::raw(network_label));
    }
    if let Some(label) = activity_label {
        let available = area.width.saturating_sub(status_width(&segments));
        if available > separator.cell_width() {
            segments.push(Span::styled(
                elide(&label, available),
                Style::default().fg(Color::LightBlue),
            ));
        }
    }
    let rates = format!(
        "  │  ↑ {}/s  ↓ {}/s",
        bytes(app.runtime.traffic.up),
        bytes(app.runtime.traffic.down)
    );
    let rates = if area.width >= 100
        && matches!(app.state, KernelState::Running { .. })
        && !app.runtime.stale()
        && fits_status(&segments, &rates, area.width)
    {
        rates
    } else {
        String::new()
    };
    let width = area.width.saturating_sub(rates.cell_width());
    let config_name = app
        .config_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let profile = display_text(data.active_profile.as_deref().unwrap_or(&config_name));
    let profile = privacy::display(&profile, app.privacy_mask);
    let prefix = "  │  ";
    let available = width.saturating_sub(status_width(&segments) + prefix.cell_width());
    if !profile.is_empty() && available >= 8 {
        segments.push(Span::styled(
            format!("{prefix}{}", elide(&profile, available)),
            Style::default().fg(Color::Gray),
        ));
    }
    segments.push(Span::raw(rates));
    let status = Line::from(segments);
    let shortcut_width = EXIT_KEYS.cell_width() + 2;
    let show_exit_keys = app.page != Page::Dashboard
        && !app.help
        && app.confirm.is_none()
        && app.management.modal.is_none()
        && active_search(app).is_none();
    let area = if show_exit_keys
        && status.width() + usize::from(shortcut_width) <= usize::from(area.width)
    {
        let [status, shortcuts] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(shortcut_width)])
                .areas(area);
        frame.render_widget(Line::raw(EXIT_KEYS).right_aligned(), shortcuts);
        status
    } else {
        area
    };
    frame.render_widget(status, area);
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

fn status_width(segments: &[Span<'_>]) -> u16 {
    segments.iter().map(|span| span.content.cell_width()).sum()
}

fn fits_status(segments: &[Span<'_>], extra: &str, width: u16) -> bool {
    status_width(segments) + extra.cell_width() <= width
}

pub(super) fn elide(text: &str, width: u16) -> String {
    if text.cell_width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let span = Span::raw(text);
    let mut remaining = width - "…".cell_width();
    let mut result = String::new();
    for grapheme in span.styled_graphemes(Style::default()) {
        let cells = grapheme.symbol.cell_width();
        if cells > remaining {
            break;
        }
        result.push_str(grapheme.symbol);
        remaining -= cells;
    }
    result.push('…');
    result
}

pub(super) fn column(text: &str, width: u16) -> String {
    let mut text = elide(text, width);
    text.push_str(&" ".repeat(usize::from(width - text.cell_width())));
    text
}

fn draw_tabs(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let titles = if area.width >= 77 {
        [
            "1 Dashboard",
            "2 Proxies",
            "3 Profiles",
            "4 Rules",
            "5 Connections",
            "6 Logs",
            "0 Settings",
        ]
    } else if area.width >= 53 {
        [
            "1 Dash", "2 Proxy", "3 Files", "4 Rules", "5 Conn", "6 Logs", "0 Setup",
        ]
    } else {
        ["1", "2", "3", "4", "5", "6", "0"]
    };
    let mut x = area.left();
    let divider = if area.width < 13 { "" } else { " " };
    let mut segments = Vec::new();
    for (page, title) in Page::ALL.into_iter().zip(titles) {
        let width = title.len() as u16;
        let style = if page == app.page {
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        segments.push(Span::styled(title, style));
        segments.push(Span::raw(divider));
        let hit = Rect { x, width, ..area }.intersection(area);
        if !hit.is_empty() {
            app.hits.0.push((hit, Hit::Page(page)));
        }
        x = x.saturating_add(width + divider.len() as u16);
    }
    frame.render_widget(Line::from(segments), area);
}

fn draw_dashboard(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let mut details = vec![
        detail("Status", kernel_status(&app.state).0),
        detail("Version", app.version.as_deref().unwrap_or("Unavailable")),
    ];
    if let KernelState::Running { since, .. } = app.state {
        if let Some((health, color)) = app.runtime.health_label() {
            details.push(detail(
                "Clash API",
                Span::styled(health, Style::default().fg(color)),
            ));
        }
        let seconds = since.elapsed().as_secs();
        let elapsed = format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
        details.push(detail("Uptime", elapsed));
        if let Some(bytes) = app.runtime.memory.or(app.memory) {
            details.push(detail(
                "Memory",
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)),
            ));
        }
    }
    if matches!(app.state, KernelState::Stopped | KernelState::Failed) {
        let snapshot = &app.management.snapshot;
        if app.version.is_some() {
            let next = if snapshot.has_config {
                "s Start sing-box"
            } else if snapshot.profiles.is_empty() {
                "3 Profiles · A Create a profile"
            } else {
                "3 Profiles · → then Enter to apply"
            };
            details.push(Line::styled(next, Style::default().fg(Color::LightBlue)));
        }
        if snapshot.subscriptions.is_empty()
            && snapshot.local_nodes == 0
            && (!snapshot.has_config || snapshot.active_profile.is_some())
        {
            details.push(Line::styled(
                "3 Profiles · a Import a subscription",
                Style::default().fg(Color::Gray),
            ));
        }
    }
    details.push(detail(
        "Config",
        privacy::display(
            &display_text(&app.config_path.to_string_lossy()),
            app.privacy_mask,
        )
        .into_owned(),
    ));
    let (kernel, network, traffic, quotas) = if area.width >= 58 && area.height >= 9 {
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(51), Constraint::Min(0)]).areas(area);
        let [kernel, network] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(5)]).areas(left);
        let quota_height = if app.management.snapshot.subscriptions.is_empty() {
            0
        } else {
            (right.height / 3).max(3)
        };
        let [traffic, quotas] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(quota_height)]).areas(right);
        (kernel, network, traffic, quotas)
    } else {
        let [kernel, traffic, network] = Layout::vertical([
            Constraint::Length((area.height / 2).max(3)),
            Constraint::Fill(1),
            Constraint::Length(u16::from(area.height >= 12) * 4),
        ])
        .areas(area);
        (kernel, network, traffic, Rect::default())
    };
    let inner = panel(frame, kernel, " Kernel ");
    if !inner.is_empty() {
        let [actions, info] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        draw_kernel_actions(frame, actions, &mut app.hits);
        if let Some(release) = &app.management.snapshot.release {
            details.insert(2, detail("Latest", display_text(release)));
        }
        frame.render_widget(Paragraph::new(details).wrap(Wrap { trim: true }), info);
    }
    if !traffic.is_empty() {
        runtime::draw_traffic(frame, traffic, &app.runtime);
    }
    if !network.is_empty() {
        manage::draw_network(frame, network, app);
    }
    if !quotas.is_empty() {
        manage::draw_overview(frame, quotas, &app.management.snapshot);
    }
}

fn draw_kernel_actions(frame: &mut Frame<'_>, area: Rect, hits: &mut HitMap) {
    let labels = if area.width >= 39 {
        ["[U] Download / update", "[u] Check release"]
    } else if area.width >= 30 {
        ["[U] Download", "[u] Check release"]
    } else {
        ["[U] Download", "[u] Check"]
    };
    let style = Style::default().fg(Color::Cyan);
    let mut column = area.x;
    for (text, hit) in labels
        .into_iter()
        .zip([Hit::DownloadKernel, Hit::CheckKernelRelease])
    {
        let width = (text.len() as u16).min(area.right().saturating_sub(column));
        if width == 0 {
            break;
        }
        let button = Rect::new(column, area.y, width, 1);
        frame.render_widget(Line::styled(text, style), button);
        hits.0.push((button, hit));
        column = button.right().saturating_add(1);
    }
}

fn detail<'a>(label: &'a str, value: impl Into<Span<'a>>) -> Line<'a> {
    Line::from(vec![
        Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        value.into(),
    ])
}

fn draw_logs(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let title = if app.logs.pause_at.is_some() {
        " Kernel output · paused "
    } else if let Some(level) = app.logs.level {
        return draw_log_entries(frame, area, app, format!(" Kernel output · {level} "));
    } else if app.logs.following() {
        " Kernel output "
    } else {
        " Kernel output · scrolled "
    };
    draw_log_entries(frame, area, app, title);
}

fn draw_log_entries(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &mut App,
    title: impl Into<Line<'static>>,
) {
    let inner = panel(frame, area, title);
    let horizontal = app.logs.horizontal;
    let privacy_mask = app.privacy_mask;
    let entries = app.logs.visible(inner.height);
    let lines = if entries.is_empty() {
        vec![Line::raw(
            if app.logs.query.is_empty() && app.logs.level.is_none() {
                "No kernel output"
            } else {
                "No matching output"
            },
        )]
    } else {
        entries
            .into_iter()
            .map(|entry| {
                let color = match entry.label.as_str() {
                    "stdout" => Color::Cyan,
                    "stderr" => Color::Yellow,
                    level => log_color(level),
                };
                Line::from(vec![
                    Span::styled(entry.label.as_str(), Style::default().fg(color)),
                    Span::raw("  "),
                    Span::raw(entry.display(privacy_mask)),
                ])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines).scroll((0, horizontal)), inner);
}

fn active_search(app: &App) -> Option<&str> {
    match app.page {
        Page::Proxies if app.runtime.proxies.search.active => {
            Some(&app.runtime.proxies.search.query)
        }
        Page::Connections if app.runtime.connections.search.active => {
            Some(&app.runtime.connections.search.query)
        }
        Page::Logs if app.logs.searching => Some(&app.logs.query),
        _ => None,
    }
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &App, has_rows: bool) {
    let style = Style::default().fg(Color::Gray);
    if let Some(query) = active_search(app) {
        let keys = if area.width >= 34 {
            "Enter Apply  Esc Clear"
        } else {
            "Esc Clear"
        };
        let [hints, input] = Layout::horizontal([
            Constraint::Length(keys.cell_width() + 2),
            Constraint::Min(0),
        ])
        .areas(area);
        frame.render_widget(Line::raw(keys).style(style), hints);
        let query = if app.privacy_mask && !query.is_empty() {
            format!("/{}▏", privacy::HIDDEN)
        } else {
            format!("/{}▏", display_text(query))
        };
        let offset = query.cell_width().saturating_sub(input.width);
        frame.render_widget(
            Paragraph::new(query).style(style).scroll((0, offset)),
            input,
        );
        return;
    }

    let filter = match app.page {
        Page::Proxies => &app.runtime.proxies.search.query,
        Page::Connections => &app.runtime.connections.search.query,
        Page::Logs => &app.logs.query,
        _ => "",
    };
    let kernel_action = if matches!(
        app.state,
        KernelState::Running { .. } | KernelState::Starting
    ) {
        "x Stop"
    } else {
        "s Start"
    };
    let actions: String = match app.page {
        Page::Proxies => {
            let focus = if app.runtime.proxies.focus_nodes {
                "← Groups"
            } else {
                "→/Enter Nodes  ↑/↓ Move"
            };
            let single = if app.runtime.proxies.focus_nodes && has_rows {
                "  Enter Select  t Test  s Sort"
            } else if has_rows {
                "  t Test"
            } else {
                ""
            };
            let group = if app.runtime.has_proxy_group_nodes() {
                "  T Group"
            } else {
                ""
            };
            format!("{focus}{single}{group}  / Search  R Refresh")
        }
        Page::Connections => {
            let pause = if app.runtime.connections.paused {
                "Resume"
            } else {
                "Pause"
            };
            let can_disconnect_filtered = app.runtime.connections.can_disconnect_filtered();
            let selected = match (has_rows, can_disconnect_filtered, area.width < 92) {
                (true, true, true) => "s Sort  x Close  ",
                (true, _, _) => "s Sort  x Disconnect  ",
                _ => "",
            };
            let filtered = if can_disconnect_filtered {
                "D Filtered  "
            } else {
                ""
            };
            format!("{selected}{filtered}X All  Space {pause}  / Search")
        }
        Page::Profiles if app.management.focus_profiles => {
            "← Subscriptions  Enter Apply  A New profile  e Edit  p Preview".into()
        }
        Page::Profiles => "→ Profiles  a Add subscription  r Refresh  Space Toggle  e Edit".into(),
        Page::Rules => "a Routing/rule sets  d DNS  n Inbounds  R Refresh".into(),
        Page::Settings => "n Network  e Edit settings  M Mirror  u/U Check/download".into(),
        Page::Dashboard if area.width < 74 => {
            format!("{EXIT_KEYS}  {kernel_action}  U Download  F2 Doctor")
        }
        Page::Dashboard => {
            format!("{EXIT_KEYS}  {kernel_action}  v Check  U Download  F2 Doctor  F8 Mask")
        }
        Page::Logs => "d/i/w/e Levels  Space Pause  / Search  E Export  C Copy".into(),
    };
    let help = "  ? Help";
    let clear = if filter.is_empty() {
        ""
    } else if actions.cell_width() + "Esc Clear filter  ".cell_width() + help.cell_width()
        > area.width
    {
        "Esc Clear  "
    } else {
        "Esc Clear filter  "
    };
    let actions = format!("{clear}{actions}");
    let text = if area.width >= 24 {
        let width = area.width.saturating_sub(help.cell_width());
        format!("{}{help}", elide(&actions, width))
    } else {
        elide(&actions, area.width)
    };
    frame.render_widget(Line::raw(text).style(style), area);
}

pub(super) fn panel(frame: &mut Frame<'_>, area: Rect, title: impl Into<Line<'static>>) -> Rect {
    if area.width < 4 || area.height < 3 {
        return area;
    }
    draw_panel(frame, area, Block::bordered().title(title))
}

fn draw_panel(frame: &mut Frame<'_>, area: Rect, block: Block<'_>) -> Rect {
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

pub(super) fn focus_panel(frame: &mut Frame<'_>, area: Rect, title: &str, focused: bool) -> Rect {
    if area.width < 4 || area.height < 3 {
        return area;
    }
    let (label, style) = if focused {
        (
            format!(" ▸ {title} "),
            Style::default().fg(Color::LightBlue),
        )
    } else {
        (format!(" {title} "), Style::default().fg(Color::DarkGray))
    };
    draw_panel(
        frame,
        area,
        Block::bordered()
            .title(Span::styled(label, style))
            .border_style(style),
    )
}

pub(super) fn focus_row(selected: bool, focused: bool) -> Style {
    match (selected, focused) {
        (true, true) => Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        (true, false) => Style::default().add_modifier(Modifier::BOLD),
        (false, _) => Style::default(),
    }
}

pub(super) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.min(height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn draw_help(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let keys = match app.page {
        Page::Dashboard => {
            "u / U           Check / download sing-box\ns / x / r       Start / Stop / Restart kernel\nm               Cycle routing mode\nL / T / P       LAN / TUN / System proxy"
        }
        Page::Proxies if app.runtime.proxies.focus_nodes => {
            "←               Focus groups\nEnter           Select node\ns               Sort nodes\nt / T           Test node / whole group\nR               Refresh runtime data\nx / r           Stop / Restart kernel\n/ / Esc         Search / Clear filter"
        }
        Page::Proxies => {
            "→ / Enter       Focus nodes\ns               Sort nodes\nt / T           Test node / whole group\nR               Refresh runtime data\nx / r           Stop / Restart kernel\n/ / Esc         Search / Clear filter"
        }
        Page::Profiles if app.management.focus_profiles => {
            "←               Focus subscriptions\nEnter           Apply profile\nA / a           New profile / Add subscription\ne / x / o       Edit / Delete / Edit native JSON\ni / p / B       Import node / Preview / Roll back\ns               Start kernel"
        }
        Page::Profiles => {
            "→ / Enter       Focus profiles, then apply\na / A           Add subscription / New profile\ne / x           Edit / Delete subscription\nr / Space       Refresh / Toggle subscription\ni / p / B       Import node / Preview / Roll back\ns               Start kernel"
        }
        Page::Rules => {
            "a / d / n       Edit routing / DNS / inbounds\nR               Refresh runtime rules\ns / x / r       Start / Stop / Restart kernel"
        }
        Page::Connections => {
            "s               Sort by rate, traffic, age, rule or host\nSpace           Pause or resume updates\nx / D / X       Disconnect selected / filtered / all\n/ / Esc         Search / Clear filter\nr               Restart kernel"
        }
        Page::Logs => {
            "d / i / w / e   Toggle debug / info / warning / error\nSpace           Pause or resume following\n← / →           Scroll horizontally\n/ / Esc         Search / Clear filter\nE / C           Export / copy matching log entries\ns / x / r       Start / Stop / Restart kernel"
        }
        Page::Settings => {
            "n               Edit network settings\ne / M           Edit settings / Toggle download mirror\nu / U           Check / download sing-box\n← / →           Scroll horizontally\ns / x / r       Start / Stop / Restart kernel"
        }
    };
    let exits = if cfg!(target_os = "linux") {
        "q               Exit UI and keep sing-box running\nQ / Ctrl+C      Stop sing-box and exit"
    } else {
        "q / Q / Ctrl+C  Stop sing-box and exit"
    };
    let height = 9 + (exits.lines().count() + keys.lines().count()) as u16;
    let popup = centered(area, 62, height);
    frame.render_widget(Clear, popup);
    let inner = panel(frame, popup, " Shortcuts ");
    frame.render_widget(
        Paragraph::new(format!("? / Esc         Close help\n1–6 / 0         Open page / Settings\nTab / h / l     Switch tab\n↑↓ / j/k / g/G  Move / Jump\nv               Check configuration\nF2 / F8         Diagnostics / Privacy mask\n{exits}\n\n{keys}")),
        inner,
    );
}

fn draw_toast(frame: &mut Frame<'_>, area: Rect, toast: &Toast, privacy_mask: bool) {
    let (label, color) = match toast.level {
        NoticeLevel::Info => (" Notice ", Color::LightBlue),
        NoticeLevel::Warning => (" Warning ", Color::Yellow),
        NoticeLevel::Error => (" Error ", Color::Red),
    };
    let width = area.width.min(62);
    let max_rows = usize::from(area.height.saturating_sub(4).min(5));
    if width < 4 || max_rows == 0 || toast.text.is_empty() {
        return;
    }
    let text = privacy::display(&toast.text, privacy_mask);
    let lines = toast_lines(&text, width - 2, max_rows);
    let height = lines.len() as u16 + 2;
    let popup = Rect::new(
        area.right() - width,
        area.bottom() - height - 1,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines.into_iter().map(Line::raw).collect::<Vec<_>>()).block(
            Block::bordered()
                .title(label)
                .border_style(Style::default().fg(color)),
        ),
        popup,
    );
}

fn toast_lines(text: &str, width: u16, limit: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let text = display_text(line);
        let span = Span::raw(text);
        let mut row = String::new();
        let mut remaining = width;
        for grapheme in span.styled_graphemes(Style::default()) {
            let cells = grapheme.symbol.cell_width();
            let (symbol, cells) = if cells > width {
                ("…", 1)
            } else {
                (grapheme.symbol, cells)
            };
            if cells > remaining {
                lines.push(std::mem::take(&mut row));
                if lines.len() == limit {
                    break;
                }
                remaining = width;
            }
            row.push_str(symbol);
            remaining -= cells;
        }
        if lines.len() == limit {
            break;
        }
        lines.push(row);
        if lines.len() == limit {
            break;
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::{
        clash_api::{self, Group, Node},
        management,
        ui::app::Action,
    };

    #[test]
    fn dashboard_download_button_opens_confirmation() {
        for (width, height) in [(80, 24), (24, 8)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let (button, _) = app
                .hits
                .0
                .iter()
                .find(|(_, hit)| matches!(hit, Hit::DownloadKernel))
                .unwrap();
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: button.x,
                row: button.y,
                modifiers: KeyModifiers::NONE,
            };
            assert!(matches!(app.mouse(click), Action::Continue));
            assert!(app.confirm.is_some());
            assert!(matches!(
                app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Action::Manage(management::Command::InstallUpdate)
            ));
        }
    }

    #[test]
    fn attached_kernel_pid_and_exit_keys_are_visible() {
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        let mut app = App::new("config.json".into());
        app.state = KernelState::Running {
            pid: 12_345,
            since: std::time::Instant::now(),
            attached: true,
        };
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let status = "Running (PID 12345) · Attached";
        assert!(row(buffer, 0).contains(status));
        assert!(!row(buffer, 0).contains(EXIT_KEYS));
        assert!((2..23).any(|y| row(buffer, y).contains(status)));
        assert!(row(buffer, 23).contains(EXIT_KEYS));

        app.page = Page::Settings;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row(terminal.backend().buffer(), 0).contains(EXIT_KEYS));
    }

    #[test]
    fn dashboard_marks_previous_samples_during_reconnect() {
        use crate::clash_api::{Event, Health, Traffic};

        for (width, height) in [(80, 24), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.state = KernelState::Running {
                pid: 123,
                since: std::time::Instant::now(),
                attached: true,
            };
            app.runtime_event(Event::Reset { controller: true });
            app.runtime_event(Event::Health(Health::Online));
            app.runtime_event(Event::Traffic(Traffic { up: 21, down: 8 }));
            app.runtime_event(Event::Health(Health::Reconnecting));

            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(row(terminal.backend().buffer(), 0).contains("Reconnecting..."));
            assert!(
                (2..height)
                    .any(|y| row(terminal.backend().buffer(), y).contains("Traffic · stale"))
            );

            app.runtime_event(Event::Health(Health::Unauthorized));
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(row(terminal.backend().buffer(), 0).contains("API unauthorized"));

            app.runtime_event(Event::Health(Health::Online));
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(!(0..height).any(|y| row(terminal.backend().buffer(), y).contains("stale")));
        }
    }

    #[test]
    fn focus_changes_move_the_border_and_expose_the_correct_action() {
        for (width, height) in [(80, 24), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.runtime_event(clash_api::Event::Groups(vec![Group {
                name: "Main".into(),
                current: "Direct".into(),
                kind: "Selector".into(),
                nodes: vec![Node {
                    name: "Direct".into(),
                    kind: "Direct".into(),
                    delay: None,
                }],
            }]));
            for (page, active, inactive, left_hint, right_hint) in [
                (
                    Page::Proxies,
                    "Groups",
                    "Nodes",
                    "→/Enter Nodes",
                    "Enter Select",
                ),
                (
                    Page::Profiles,
                    "Subscriptions",
                    "Profiles",
                    "r Refresh",
                    "Enter Apply",
                ),
            ] {
                app.page = page;
                for (key, active_title, inactive_title, shown, absent) in [
                    (KeyCode::Left, active, inactive, left_hint, right_hint),
                    (KeyCode::Right, inactive, active, right_hint, left_hint),
                ] {
                    app.key(KeyEvent::new(key, KeyModifiers::NONE));
                    terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                    let buffer = terminal.backend().buffer();
                    let title = row(buffer, 2);
                    let footer = row(buffer, height - 1);
                    assert!(title.contains(&format!("▸ {active_title}")));
                    assert!(!title.contains(&format!("▸ {inactive_title}")));
                    let borders = (0..width)
                        .map(|x| &buffer[(x, 2)])
                        .filter(|cell| cell.symbol() == "┌")
                        .map(|cell| cell.fg)
                        .collect::<Vec<_>>();
                    let expected_colors = if key == KeyCode::Left {
                        [Color::LightBlue, Color::DarkGray]
                    } else {
                        [Color::DarkGray, Color::LightBlue]
                    };
                    assert_eq!(borders, expected_colors);
                    assert!(footer.contains(shown), "{footer}");
                    assert!(!footer.contains(absent), "{footer}");
                }
            }
        }
    }

    #[test]
    fn search_retains_its_keys_and_isolates_page_shortcuts() {
        for page in [Page::Proxies, Page::Connections, Page::Logs] {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = page;
            let press = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::NONE));
            press(&mut app, KeyCode::Char('/'));
            for ch in "东京 Very long query / "
                .repeat(6)
                .chars()
                .chain("q6?".chars())
            {
                assert!(matches!(
                    press(&mut app, KeyCode::Char(ch)),
                    Action::Continue
                ));
            }
            assert!(app.page == page);
            assert!(!app.help);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let footer = row(terminal.backend().buffer(), 23);
            assert!(footer.contains("Enter Apply  Esc Clear"), "{footer}");
            assert!(footer.contains("q6?▏"), "{footer}");
            press(&mut app, KeyCode::Enter);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(row(terminal.backend().buffer(), 23).contains("Esc Clear"));
            press(&mut app, KeyCode::Esc);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(!row(terminal.backend().buffer(), 23).contains("Esc Clear"));
        }
    }

    #[test]
    fn preview_draws_in_content_and_matches_keyboard_priority() {
        for (width, height) in [(80, 24), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = Page::Profiles;
            app.help = true;
            app.management
                .event(management::Event::Preview("{ \"tag\": \"东京\" }".into()));
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let buffer = terminal.backend().buffer();
            assert!(row(buffer, 0).contains("boxtui"));
            assert!(row(buffer, 1).contains("Dashboard"));
            assert!(row(buffer, height - 1).trim().is_empty());
            assert!((2..height - 1).any(|y| row(buffer, y).contains("Preview")));
            assert!(!(2..height - 1).any(|y| row(buffer, y).contains("Shortcuts")));

            app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(app.management.modal.is_none());
            assert!(app.help);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(
                (2..height - 1).any(|y| row(terminal.backend().buffer(), y).contains("Shortcuts"))
            );
        }
    }

    fn row(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    #[test]
    fn elision_respects_cells_and_keeps_graphemes_intact() {
        let text = "日e\u{301}👩‍💻語";
        assert_eq!(elide(text, 0), "");
        assert_eq!(elide(text, 2), "…");
        assert_eq!(elide(text, 4), "日e\u{301}…");
        assert_eq!(elide(text, 6), "日e\u{301}👩‍💻…");
        assert_eq!(column(text, 5), "日e\u{301}… ");
    }

    #[test]
    fn privacy_masks_previously_received_log_and_toast_at_both_sizes() {
        use crate::core::{Event, LogStream};

        for (width, height) in [(80, 24), (120, 36)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = Page::Logs;
            app.event(Event::Log(
                LogStream::Stdout,
                "connecting to example.test".into(),
            ));
            app.notify(
                NoticeLevel::Warning,
                "could not reach https://private.example/path".into(),
            );
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let before = (0..height)
                .map(|y| row(terminal.backend().buffer(), y))
                .collect::<String>();
            assert!(before.contains("example.test"));
            assert!(before.contains("private.example"));

            app.set_privacy(true);
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let after = (0..height)
                .map(|y| row(terminal.backend().buffer(), y))
                .collect::<String>();
            assert!(after.contains("Privacy"));
            assert!(after.contains("connecting to [hidden]"));
            assert!(!after.contains("example.test"));
            assert!(!after.contains("private.example"));
        }
    }

    #[test]
    fn dashboard_footer_keeps_context_and_shortcuts_at_eighty_columns() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = App::new("config.json".into());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let stopped = row(terminal.backend().buffer(), 23);
        assert!(stopped.contains("s Start"), "{stopped}");
        app.state = KernelState::Running {
            pid: 17,
            since: std::time::Instant::now(),
            attached: false,
        };
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let running = row(terminal.backend().buffer(), 23);
        for key in ["x Stop", "F2 Doctor", "F8 Mask", "? Help"] {
            assert!(running.contains(key), "{running}");
        }
    }

    #[test]
    fn every_page_resizes_through_tiny_terminal_dimensions() {
        for page in Page::ALL {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = page;
            for (width, height) in [(80, 24), (12, 4), (1, 1), (120, 36), (24, 8)] {
                terminal.backend_mut().resize(width, height);
                terminal.draw(|frame| draw(frame, &mut app)).unwrap();
                if width <= 12 {
                    assert!(app.hits.0.is_empty());
                }
            }
        }
    }

    #[test]
    fn draws_help_and_logs_in_small_terminals() {
        for (width, height) in [(1, 1), (9, 4), (20, 8)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = Page::Logs;
            app.notify(NoticeLevel::Error, "Configuration check failed".into());
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            app.help = true;
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        }
    }
}
