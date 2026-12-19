use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Wrap},
};

use crate::core::{KernelState, NoticeLevel};

use super::{
    app::{App, Hit, HitMap, Page, Toast, display_text},
    manage,
    runtime::{self, bytes, log_color},
};

pub(super) fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let area = frame.area();
    let footer_height = u16::from(area.height > 3);
    let [status, tabs, content, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(footer_height),
    ])
    .areas(area);

    app.hits.0.clear();
    draw_status(frame, status, app);
    draw_tabs(frame, tabs, app);
    match app.page {
        Page::Dashboard => draw_dashboard(frame, content, app),
        Page::Proxies => runtime::draw_proxies(frame, content, &mut app.runtime, &mut app.hits),
        Page::Profiles => manage::draw_profiles(frame, content, &mut app.management, &mut app.hits),
        Page::Rules => manage::draw_rules(frame, content, &app.runtime.rules, &mut app.management),
        Page::Connections => {
            runtime::draw_connections(frame, content, &mut app.runtime, &mut app.hits)
        }
        Page::Logs => draw_logs(frame, content, app),
        Page::Settings => manage::draw_settings(frame, content, &mut app.management),
    }
    draw_footer(frame, footer, app);

    if app.help {
        draw_help(frame, area, app.page);
    } else if let Some((message, _)) = &app.confirm {
        let popup = centered(area, 58, 6);
        frame.render_widget(Clear, popup);
        let inner = panel(frame, popup, " Confirm ");
        frame.render_widget(
            Paragraph::new(format!("{message}\n\ny / Enter Confirm   Esc Cancel"))
                .wrap(Wrap { trim: false }),
            inner,
        );
    } else if let Some(modal) = &app.management.modal {
        manage::draw_modal(frame, area, modal);
    } else if let Some(toast) = &app.toast {
        draw_toast(frame, area, toast);
    }
}

fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let (name, color) = match app.state {
        KernelState::Stopped => ("Stopped", Color::DarkGray),
        KernelState::Starting => ("Starting", Color::Yellow),
        KernelState::Running { .. } => ("Running", Color::Green),
        KernelState::Failed => ("Failed", Color::Red),
    };
    let mut segments = vec![
        Span::styled(" boxtui ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {name}"), Style::default().fg(color)),
    ];
    if area.width >= 32 {
        let config_name = app.config_path.file_name().unwrap_or_default();
        segments.push(Span::raw(format!(
            "  │  {}",
            display_text(
                &app.management
                    .snapshot
                    .active_profile
                    .clone()
                    .unwrap_or_else(|| config_name.to_string_lossy().into_owned())
            )
        )));
    }
    if area.width >= 63 {
        let mode = app
            .runtime
            .mode
            .as_ref()
            .map_or_else(|| "—".to_owned(), ToString::to_string);
        let data = &app.management.snapshot;
        let lan = if data.lan { " · LAN" } else { "" };
        segments.push(Span::raw(format!(
            "  │  {mode}  :{}{lan}  │  ↑ {}/s  ↓ {}/s",
            data.mixed_port,
            bytes(app.runtime.traffic.up),
            bytes(app.runtime.traffic.down)
        )));
    }
    if app.management.busy || app.runtime.busy {
        segments.push(Span::styled(
            "  Working…",
            Style::default().fg(Color::Yellow),
        ));
    }
    frame.render_widget(Line::from(segments), area);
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
                .fg(Color::Cyan)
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
    let mut details = vec![detail(
        "Version",
        app.version.as_deref().unwrap_or("Unavailable"),
    )];
    if let KernelState::Running { pid, since } = app.state {
        let seconds = since.elapsed().as_secs();
        let elapsed = format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
        details.push(detail("PID", pid.to_string()));
        details.push(detail("Uptime", elapsed));
        if let Some(bytes) = app.runtime.memory.or(app.memory) {
            details.push(detail(
                "Memory",
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)),
            ));
        }
    }
    details.push(detail(
        "Config",
        display_text(&app.config_path.to_string_lossy()),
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
            details.insert(1, detail("Latest", display_text(release)));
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
    let entries = app.logs.visible(inner.height);
    let lines = if entries.is_empty() {
        vec![Line::raw(if app.logs.query.is_empty() {
            "No kernel output"
        } else {
            "No matching output"
        })]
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
                    Span::raw(&entry.text),
                ])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines).scroll((0, horizontal)), inner);
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let text = match app.page {
        Page::Proxies if app.runtime.proxies.search.active => format!(
            "/{}  Enter apply  Esc clear",
            app.runtime.proxies.search.query
        ),
        Page::Proxies => {
            "←/→ Groups/Nodes  Enter Select  s Sort  t/T Test  / Search  ? Help".into()
        }
        Page::Connections if app.runtime.connections.search.active => format!(
            "/{}  Enter apply  Esc clear",
            app.runtime.connections.search.query
        ),
        Page::Connections => "s Sort  x/X Disconnect  Space Pause  / Search  ? Help".into(),
        Page::Profiles => {
            "a Add subscription  A New profile  ←/→ Focus  e Edit  r Refresh  ? Help".into()
        }
        Page::Rules => "a Routing/rule sets  d DNS  n Inbounds  R Refresh  ? Help".into(),
        Page::Settings => "M Download mirror  e Edit settings  u Check  U Download  ? Help".into(),
        Page::Dashboard if area.width < 50 => "U Download  ? Help  q Quit".into(),
        Page::Dashboard => "s Start  x Stop  r Restart  v Check  m Mode  ? Help  q Quit".into(),
        Page::Logs if app.logs.searching => format!("/{}  Enter apply  Esc clear", app.logs.query),
        Page::Logs if !app.logs.query.is_empty() => {
            format!("Filter: {}  Esc clear  j/k scroll  ? Help", app.logs.query)
        }
        Page::Logs if area.width < 46 => "? Help  q Quit  / Search".into(),
        Page::Logs => "d/i/w/e Levels  Space Pause  / Search  E Export  ? Help".into(),
    };
    frame.render_widget(
        Line::raw(text).style(Style::default().fg(Color::Gray)),
        area,
    );
}

pub(super) fn panel(frame: &mut Frame<'_>, area: Rect, title: impl Into<Line<'static>>) -> Rect {
    if area.width < 4 || area.height < 3 {
        return area;
    }
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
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

fn draw_help(frame: &mut Frame<'_>, area: Rect, page: Page) {
    let keys = match page {
        Page::Dashboard => {
            "u / U           Check / download sing-box\ns / x / r       Start / Stop / Restart\nv               Check configuration\nm               Cycle routing mode\nL / T / P       LAN / TUN / System proxy"
        }
        Page::Proxies => {
            "← / →           Focus groups / nodes\nEnter           Pick node\ns               Cycle sort order\nt / T           Test node / whole group\n/               Search nodes\nR               Refresh runtime data"
        }
        Page::Profiles => {
            "← / →           Focus subscriptions / profiles\na / A           Add subscription / New profile\ne / x           Edit / Delete\nr / Space       Refresh / Toggle subscription\nEnter           Activate profile\no               Edit native JSON\ni / p / B / v   Import node / Preview / Roll back / Check"
        }
        Page::Rules => {
            "a / d / n       Edit routing / DNS / inbounds\nR               Refresh runtime rules"
        }
        Page::Connections => {
            "s               Sort by traffic or age\nSpace           Pause updates\nx / X           Disconnect selected / all\n/               Search connections"
        }
        Page::Logs => {
            "d / i / w / e   Toggle debug / info / warning / error\nSpace           Pause or resume following\n← / →           Scroll horizontally\n/               Search logs\nE               Export visible filter"
        }
        Page::Settings => {
            "e               Edit settings\nM               Toggle download mirror\nu / U           Check / download sing-box\n← / →           Scroll horizontally"
        }
    };
    let height = 8 + keys.lines().count() as u16;
    let popup = centered(area, 62, height);
    frame.render_widget(Clear, popup);
    let inner = panel(frame, popup, " Shortcuts ");
    frame.render_widget(
        Paragraph::new(format!("1–6 / 0         Open page / Settings\nTab / h / l     Switch tab\nj / k / g / G   Scroll / Jump\n? / Esc         Close help\nq / Ctrl+C      Quit\n\n{keys}")),
        inner,
    );
}

fn draw_toast(frame: &mut Frame<'_>, area: Rect, toast: &Toast) {
    let (label, color) = match toast.level {
        NoticeLevel::Info => (" Notice ", Color::Cyan),
        NoticeLevel::Warning => (" Warning ", Color::Yellow),
        NoticeLevel::Error => (" Error ", Color::Red),
    };
    let width = area.width.min(62);
    let lines: Vec<_> = toast.text.lines().map(display_text).collect();
    let rows = lines.iter().fold(0usize, |rows, line| {
        rows + line
            .chars()
            .count()
            .div_ceil(usize::from(width.saturating_sub(2).max(1)))
            .max(1)
    });
    let height = area.height.saturating_sub(2).min((rows.min(5) + 2) as u16);
    if width < 4 || height < 3 {
        return;
    }
    let popup = Rect::new(
        area.right() - width,
        area.bottom() - height - 1,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines.into_iter().map(Line::raw).collect::<Vec<_>>())
            .block(
                Block::bordered()
                    .title(label)
                    .border_style(Style::default().fg(color)),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::{management, ui::app::Action};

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
