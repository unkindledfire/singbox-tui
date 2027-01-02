use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Wrap},
};

use crate::{
    core::{KernelState, NoticeLevel},
    privacy,
};

use super::{
    app::{App, Page, Toast, display_text},
    chrome::{draw_footer, draw_status, draw_tabs},
    dashboard::draw_dashboard,
    design::{EmptyState, Hint, Theme, panel, titled_panel},
    manage, rules,
    runtime::{self, log_color},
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
    match app.page {
        Page::Dashboard => draw_dashboard(frame, content, app),
        Page::Proxies => {
            runtime::draw_proxies(frame, content, &mut app.runtime, &mut app.hits, app.state);
        }
        Page::Profiles => manage::draw_profiles(frame, content, &mut app.management, &mut app.hits),
        Page::Rules => rules::draw(frame, content, app),
        Page::Connections => {
            runtime::draw_connections(
                frame,
                content,
                &mut app.runtime,
                &mut app.hits,
                app.state,
                app.flow.running_lan.unwrap_or(false),
            );
        }
        Page::Logs => {
            draw_logs(frame, content, app);
        }
        Page::Settings => manage::draw_settings(frame, content, &mut app.management),
    }
    draw_footer(frame, footer, app);
    if super::onboarding::draw(frame, content, app) {
        return;
    }
    if let Some((message, _)) = &app.confirm {
        let popup = centered(content, 66, 6);
        frame.render_widget(Clear, popup);
        let inner = panel(frame, popup, " Confirm ");
        frame.render_widget(
            Paragraph::new(message.as_ref()).wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }
    if let Some(menu) = &app.menu {
        menu.draw(frame, content, app);
        return;
    }
    if let Some(modal) = &app.management.modal {
        manage::draw_modal(frame, content, modal, app.privacy_mask);
        return;
    }
    if app.help {
        draw_help(frame, content, app);
        return;
    }
    if let Some(toast) = &app.toast {
        draw_toast(frame, area, toast, app.privacy_mask);
    }
}

pub(super) fn kernel_status(state: &KernelState) -> (String, Color) {
    match state {
        KernelState::Stopped => ("Stopped".into(), Theme::ERROR),
        KernelState::Starting => ("Starting".into(), Theme::WARN),
        KernelState::Running { pid, attached, .. } => {
            let attached = if *attached { " · Attached" } else { "" };
            (format!("Running (PID {pid}){attached}"), Theme::OK)
        }
        KernelState::Failed => ("Failed".into(), Theme::ERROR),
    }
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

/// Keep complete graphemes at the cursor end of a long input or file path.
pub(super) fn tail(text: &str, width: u16) -> &str {
    let mut remaining = text.cell_width();
    let mut start = 0;
    for grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        if remaining <= width {
            break;
        }
        remaining = remaining.saturating_sub(grapheme.symbol.cell_width());
        start += grapheme.symbol.len();
    }
    &text[start..]
}

pub(super) fn column(text: &str, width: u16) -> String {
    let mut text = elide(text, width);
    text.push_str(&" ".repeat(usize::from(width - text.cell_width())));
    text
}

fn draw_logs(frame: &mut Frame<'_>, area: Rect, app: &mut App) -> bool {
    let logs = &mut app.logs;
    if let Some(detail) = &mut logs.detail {
        let inner = titled_panel(
            frame,
            area,
            " Log detail ",
            true,
            Line::styled(" ↑↓ Scroll · Esc Back ", Theme::MUTED),
        );
        let [heading, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
        let line = &detail.line;
        frame.render_widget(
            Line::styled(
                format!("{} · {}", line.label, line.source()),
                log_color(&line.level),
            ),
            heading,
        );
        if !body.is_empty() {
            let lines = wrapped_lines(line.display(app.privacy_mask), body.width, usize::MAX);
            let max_scroll = lines.len().saturating_sub(usize::from(body.height));
            detail.scroll = detail.scroll.min(max_scroll as u16);
            let lines = lines
                .into_iter()
                .skip(usize::from(detail.scroll))
                .take(usize::from(body.height))
                .map(Line::raw)
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(lines), body);
        }
        return true;
    }
    let rows = if area.width >= 5 && area.height >= 3 {
        area.height - 2
    } else {
        area.height
    };
    let level = logs.level;
    let paused = logs.pause_at.is_some();
    let horizontal = logs.horizontal;
    let filtered = !logs.query.is_empty() || level.is_some();
    let (entries, (position, count)) = logs.visible(rows);
    let mut badges = if matches!(app.state, KernelState::Running { .. }) {
        let (status, color) = if paused {
            (" PAUSED ", Theme::WARN)
        } else if position < count {
            (" SCROLLED ", Theme::LABEL)
        } else {
            (" FOLLOW ", Theme::OK)
        };
        let level_label = match level {
            Some("debug") => "Debug",
            Some("info") => "Info",
            Some("warning") => "Warn",
            Some("error") => "Error",
            _ => "All",
        };
        vec![
            Span::styled(
                format!(" Level: {level_label} "),
                Theme::tab(level.is_some()),
            ),
            Span::styled(status, color),
        ]
    } else {
        Vec::new()
    };
    if count > 0 {
        badges.push(Span::styled(format!(" {position}/{count} "), Theme::MUTED));
    }
    let inner = titled_panel(frame, area, " Logs ", true, Line::from(badges));
    if entries.is_empty() {
        let empty = if filtered {
            EmptyState::new(
                "No matching output",
                "Change the level or clear your search.",
                None,
            )
        } else if matches!(app.state, KernelState::Stopped | KernelState::Failed) {
            EmptyState::stopped("Start sing-box to see live logs.")
        } else {
            EmptyState::new("No output yet", "New log entries will appear here.", None)
        };
        empty.draw(frame, inner);
        return false;
    }
    let lines = entries
        .into_iter()
        .enumerate()
        .map(|(row, entry)| {
            let selected = row + 1 == position.min(usize::from(rows));
            let label_width = inner.width.min(9);
            let text = entry.display(app.privacy_mask);
            Line::from(vec![
                Span::styled(column(&entry.label, label_width), log_color(&entry.level)),
                Span::raw(log_window(text, horizontal, inner.width - label_width)),
            ])
            .style(super::design::focus_row(selected, true))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), inner);
    true
}

fn log_window(text: &str, offset: u16, width: u16) -> String {
    let mut skipped = 0_u16;
    let mut start = 0;
    for grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        if skipped >= offset {
            break;
        }
        skipped = skipped.saturating_add(grapheme.symbol.cell_width());
        start += grapheme.symbol.len();
    }
    elide(&text[start..], width)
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

fn draw_help(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let common: &[Hint] = &[
        ("1–7 / [ ] / Tab", "Switch page"),
        ("j/k / ↑↓", "Move or scroll"),
        ("g/G / Home/End", "First or last"),
        (":", "Actions · search all commands"),
        ("Esc", "Close or cancel"),
    ];
    let local: &[Hint] = match app.page {
        Page::Dashboard => &[("↑↓ / Enter", "Run a Quick Start step")],
        Page::Proxies => &[
            ("h/l / ←→", "Switch pane or browse nested groups"),
            ("/ / Esc", "Search or clear filter"),
        ],
        Page::Profiles => &[
            ("h/l / ←→", "Switch pane"),
            ("A", "New profile"),
            ("Delete", "Delete selected entry"),
        ],
        Page::Rules => &[("h/l / ←→", "Switch section")],
        Page::Connections => &[
            ("Enter", "View connection details"),
            ("/ / Esc", "Search or clear filter"),
            ("Delete", "Disconnect selected"),
        ],
        Page::Logs => &[
            ("Enter", "View log details"),
            ("h/l / ←→", "Pan"),
            ("/ / Esc", "Search or clear filter"),
            ("d/i/w/e", "Set log level"),
        ],
        Page::Settings => &[("Enter / Space", "Edit, run or toggle selected setting")],
    };
    let registered = super::actions::for_context(app)
        .map(|id| id.hint())
        .filter(|(key, _)| !key.is_empty());
    let rows = common
        .iter()
        .copied()
        .chain(local.iter().copied())
        .chain(registered)
        .map(|(keys, label)| {
            Line::from(vec![
                Span::styled(column(keys, 18), Theme::key()),
                Span::raw(label),
            ])
        })
        .collect::<Vec<_>>();
    let popup = centered(area, 66, (rows.len() + 2) as u16);
    frame.render_widget(Clear, popup);
    let inner = panel(frame, popup, " Shortcuts ");
    app.help_scroll = app
        .help_scroll
        .min((rows.len() as u16).saturating_sub(inner.height));
    frame.render_widget(Paragraph::new(rows).scroll((app.help_scroll, 0)), inner);
}

fn draw_toast(frame: &mut Frame<'_>, area: Rect, toast: &Toast, privacy_mask: bool) {
    let (label, color) = match toast.level {
        NoticeLevel::Info => (" Notice ", Theme::ACCENT),
        NoticeLevel::Warning => (" Warning ", Theme::WARN),
        NoticeLevel::Error => (" Error ", Theme::ERROR),
    };
    let width = area.width.min(62);
    let max_rows = usize::from(area.height.saturating_sub(4).min(5));
    if width < 6 || max_rows == 0 || toast.text.is_empty() {
        return;
    }
    let text = privacy::display(&toast.text, privacy_mask);
    let lines = wrapped_lines(&text, width - 4, max_rows);
    let height = lines.len() as u16 + 2;
    let popup = Rect::new(
        area.right() - width,
        area.bottom() - height - 1,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    let inner = panel(frame, popup, Line::from(Span::styled(label, color)));
    frame.render_widget(
        Paragraph::new(lines.into_iter().map(Line::raw).collect::<Vec<_>>()),
        inner,
    );
}

pub(super) fn wrapped_lines(text: &str, width: u16, limit: usize) -> Vec<String> {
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
        ui::app::{Action, Hit},
    };

    #[test]
    fn dashboard_actions_button_opens_searchable_kernel_maintenance() {
        for (width, height) in [(80, 24), (24, 8)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            let (button, _) = app
                .hits
                .0
                .iter()
                .find(|(_, hit)| matches!(hit, Hit::Actions))
                .unwrap();
            let click = MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: button.x,
                row: button.y,
                modifiers: KeyModifiers::NONE,
            };
            assert!(matches!(app.mouse(click), Action::Continue));
            assert!(app.menu.is_some());
            app.paste("check / update kernel");
            terminal.draw(|frame| draw(frame, &mut app)).unwrap();
            assert!(matches!(
                app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Action::KernelMaintenance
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
        assert!(row(buffer, 0).contains("q Quit"));
        assert!(!(2..23).any(|y| row(buffer, y).contains("Running (PID 12345)")));
        assert!(!row(buffer, 23).contains("q Quit"));

        app.page = Page::Settings;
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert!(row(terminal.backend().buffer(), 0).contains("q Quit"));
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
            app.state = KernelState::Running {
                pid: 42,
                since: std::time::Instant::now(),
                attached: false,
            };
            app.runtime_event(clash_api::Event::Health(clash_api::Health::Online));
            app.management
                .snapshot
                .profiles
                .push(management::ProfileSummary {
                    name: "Main".into(),
                    active: true,
                    raw: false,
                    ..Default::default()
                });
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
                    "h/l Switch pane",
                    "Enter Select",
                ),
                (
                    Page::Profiles,
                    "Subscriptions",
                    "Profiles",
                    "a Add",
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
                    assert!(title.contains(&format!("▶ {active_title}")));
                    assert!(!title.contains(&format!("▶ {inactive_title}")));
                    let borders = (0..width)
                        .map(|x| &buffer[(x, 2)])
                        .filter(|cell| cell.symbol() == "┌")
                        .map(|cell| cell.fg)
                        .collect::<Vec<_>>();
                    let expected_colors = if key == KeyCode::Left {
                        [Theme::ACCENT, Theme::MUTED]
                    } else {
                        [Theme::MUTED, Theme::ACCENT]
                    };
                    assert_eq!(borders, expected_colors);
                    assert!(footer.contains(shown), "{footer}");
                    if page != Page::Profiles || key == KeyCode::Left {
                        assert!(!footer.contains(absent), "{footer}");
                    }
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
                .chain("q6?:".chars())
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
            assert!(footer.contains("Enter Apply · Esc Clear"), "{footer}");
            assert!(footer.contains("q6?:▏"), "{footer}");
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
            assert!(row(buffer, height - 1).contains("Esc Back"));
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
    fn logs_render_truncation_focus_and_private_details_at_supported_sizes() {
        use crate::core::{Event, LogStream};

        for (width, height) in [(80, 24), (120, 32), (160, 45)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut app = App::new("config.json".into());
            app.page = Page::Logs;
            app.state = KernelState::Running {
                pid: 42,
                since: std::time::Instant::now(),
                attached: false,
            };
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            for _ in 0..height {
                app.event(Event::Log(LogStream::Stderr, "DEBUG[0000] before".into()));
            }
            let long = format!("INFO[0000] {} end on sample.example", "节点".repeat(100));
            app.event(Event::Log(LogStream::Stderr, long));
            let draw_logs_text = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        draw_logs(frame, area, app);
                    })
                    .unwrap();
                (0..height)
                    .map(|y| row(terminal.backend().buffer(), y))
                    .collect::<String>()
            };
            let text = draw_logs_text(&mut app, &mut terminal);
            assert!(text.contains("▶ Logs") && text.contains("FOLLOW"));
            assert!(text.contains('…') && !text.contains("end on sample.example"));
            app.key(key(KeyCode::Up));
            let text = draw_logs_text(&mut app, &mut terminal);
            assert!(text.contains("SCROLLED"));
            assert!(text.contains(&format!("{height}/{}", height + 1)));
            app.key(key(KeyCode::End));
            app.key(key(KeyCode::Enter));
            let text = draw_logs_text(&mut app, &mut terminal);
            assert!(text.contains("Log detail") && text.contains("end on sample.example"));
            app.set_privacy(true);
            let text = draw_logs_text(&mut app, &mut terminal);
            assert!(!text.contains("sample.example"));
            app.key(key(KeyCode::Esc));
            assert!(draw_logs_text(&mut app, &mut terminal).contains("FOLLOW"));
        }
    }

    #[test]
    fn dashboard_footer_keeps_context_and_shortcuts_at_eighty_columns() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = App::new("config.json".into());
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let stopped = row(terminal.backend().buffer(), 23);
        assert!(stopped.starts_with("s Start · i Quick Import"), "{stopped}");
        assert!(stopped.ends_with(": Actions · ? Help"));
        app.management.snapshot.has_config = true;
        app.state = KernelState::Running {
            pid: 17,
            since: std::time::Instant::now(),
            attached: false,
        };
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let running = row(terminal.backend().buffer(), 23);
        for key in [
            "x Stop",
            "T Toggle TUN",
            "L Toggle LAN",
            ": Actions",
            "? Help",
        ] {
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
