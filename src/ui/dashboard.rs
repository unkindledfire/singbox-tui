use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    text::{Line, Span},
};

use crate::{
    config::KernelVersion,
    core::{Command, KernelState},
    privacy,
};

use super::{
    actions::Id,
    app::{Action, App, Page, display_text},
    design::{EmptyState, Theme, focus_panel, focus_row, home_path, middle_elide, panel, toggle},
    manage, runtime,
    view::{column, elide},
};

pub(super) fn draw_dashboard(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let running = matches!(app.state, KernelState::Running { .. });
    if app.read_only() {
        draw_service(frame, area, app);
        return;
    }
    let snapshot = &app.management.snapshot;
    let quota_count = snapshot
        .subscriptions
        .iter()
        .filter(|sub| sub.enabled)
        .count();
    let quick_start = QuickStep::for_app(app);
    let guide_height = if quick_start.is_empty() {
        0
    } else {
        quick_start.len() as u16 + 2
    };
    let kernel_height = if running { 6 } else { 4 };

    if area.width >= 72 && area.height >= 15 {
        let [left, _, right] = Layout::horizontal([
            Constraint::Percentage(47),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        let (kernel, rest) = split_top(left, kernel_height);
        let network_height = if running {
            rest.height.saturating_sub(guide_height + 5).max(3)
        } else {
            3
        };
        let (network, rest) = split_top(rest, network_height);
        let (guide, rest) = split_top(rest, guide_height);
        let (shell, _) = split_top(rest, 5);

        draw_kernel(frame, kernel, app);
        manage::draw_network(frame, network, app);
        draw_quick_start(frame, guide, &quick_start, app.quick_index);
        draw_shell_proxy(frame, shell, app);

        let min_traffic_height = if running { 11 } else { 5 };
        let desired_quota_height = 2 + snapshot
            .subscriptions
            .iter()
            .filter(|s| s.enabled)
            .map(|s| {
                if s.used.is_some() && s.total.is_some_and(|v| v > 0) {
                    2
                } else {
                    1
                }
            })
            .sum::<usize>();
        let quota_height = if quota_count == 0 {
            0
        } else {
            desired_quota_height.min(usize::from(right.height.saturating_sub(min_traffic_height)))
                as u16
        };
        let [traffic, quotas] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(quota_height)]).areas(right);
        draw_traffic(frame, traffic, app, running);
        if quota_count != 0 && quotas.height >= 3 {
            manage::draw_overview(frame, quotas, snapshot);
        }
    } else {
        let (kernel, rest) = split_top(area, kernel_height);
        draw_kernel(frame, kernel, app);
        // Reserve the guide first on very short screens. When the network
        // rows fit, keep the same card order as the two-column layout.
        let show_network = rest.height >= 3 + guide_height;
        let (network, rest) = split_top(rest, if show_network { 3 } else { 0 });
        if show_network {
            manage::draw_network(frame, network, app);
        }
        let (guide, rest) = split_top(rest, guide_height);
        draw_quick_start(frame, guide, &quick_start, app.quick_index);
        let show_shell = rest.height >= 9;
        let (shell, rest) = split_top(rest, if show_shell { 5 } else { 0 });
        draw_shell_proxy(frame, shell, app);
        let (traffic, quotas) = split_top(rest, if running { 9 } else { 5 });
        draw_traffic(frame, traffic, app, running);
        if quota_count != 0 && quotas.height >= 3 {
            manage::draw_overview(frame, quotas, snapshot);
        }
    }
}

fn draw_service(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::core::ownership::{EXTERNAL_UNIT, RuntimeOwnership};
    let inner = panel(frame, area, " Access · Read-only config · F4 Service ");
    let active = matches!(app.flow.owner, RuntimeOwnership::ExternalService { .. });
    let mut lines = vec![
        Line::styled(app.flow.owner.label(), Theme::WARN),
        Line::raw(if active {
            "systemd owns this kernel. Exiting only closes the UI."
        } else {
            "Cannot establish exclusive control. Check ownership before making changes."
        }),
        Line::raw(""),
        Line::raw(format!("systemctl status {EXTERNAL_UNIT}")),
        Line::raw(format!("journalctl -u {EXTERNAL_UNIT} -f")),
    ];
    if active {
        lines.push(Line::raw(format!("sudo systemctl restart {EXTERNAL_UNIT}")));
    }
    lines.push(Line::styled(
        "F4 Service & logs   F2 Doctor   q Exit TUI",
        Theme::key(),
    ));
    frame.render_widget(
        ratatui::widgets::Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
        inner,
    );
}

fn draw_shell_proxy(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if area.height < 3 {
        return;
    }
    let inner = panel(frame, area, " Shell Proxy ");
    let mut rows = if cfg!(windows) {
        vec![Line::from(vec![
            Span::styled("System proxy  ", Theme::LABEL),
            toggle(app.management.snapshot.system_proxy),
        ])]
    } else {
        let status = if app.privacy_mask {
            privacy::HIDDEN
        } else {
            app.flow.shell_env.unwrap_or("—")
        };
        let color = match status {
            "Conflict" | "Partial" => Theme::WARN,
            "Matched" => Theme::OK,
            _ => Theme::TEXT,
        };
        vec![Line::from(vec![
            Span::styled("Shell Env  ", Theme::LABEL),
            Span::styled(status, color),
        ])]
    };
    if cfg!(windows) && Id::ShellProxy.unavailable(app).is_none() {
        rows.push(shell_hint("P", "Toggle System Proxy"));
    } else if Id::CopyProxy.unavailable(app).is_none() {
        rows.push(shell_hint("c", "Copy Env"));
    } else if app.privacy_mask {
        rows.push(shell_hint("F8", "Privacy mask"));
    }
    if Id::SpawnProxyShell.unavailable(app).is_none() {
        rows.push(shell_hint("Ctrl+O", "Spawn Proxy Shell"));
    } else if matches!(app.state, KernelState::Running { .. }) {
        rows.push(Line::styled("Mixed listener unverified", Theme::WARN));
        if rows.len() <= 2 {
            rows.push(shell_hint("F2", "Doctor"));
        }
    } else {
        rows.push(Line::styled("Waiting for the kernel", Theme::MUTED));
    }
    for (offset, line) in rows.into_iter().take(usize::from(inner.height)).enumerate() {
        frame.render_widget(
            line,
            Rect::new(inner.x, inner.y + offset as u16, inner.width, 1),
        );
    }
}

fn shell_hint(key: &'static str, label: &'static str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("[{key}]"), Theme::key()),
        Span::raw(" "),
        Span::raw(label),
    ])
}

fn split_top(area: Rect, height: u16) -> (Rect, Rect) {
    let height = height.min(area.height);
    (
        Rect { height, ..area },
        Rect::new(area.x, area.y + height, area.width, area.height - height),
    )
}

fn draw_kernel(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let inner = panel(frame, area, " Kernel ");
    if inner.is_empty() {
        return;
    }

    let labels = inner.width.saturating_sub(2).min(9);
    let width = inner.width.saturating_sub(labels + 2);
    let row = |name: &str, value: Span<'static>| {
        Line::from(vec![
            Span::styled(column(name, labels), Theme::MUTED),
            Span::raw("  "),
            value,
        ])
    };

    let version = app.management.kernel_version.as_deref();
    let update = available_release(version, app.management.snapshot.release.as_deref())
        .map(|release| format!("→ {release}"));
    let version = display_text(
        version
            .map(version_number)
            .filter(|text| !text.is_empty())
            .unwrap_or("Unavailable"),
    );
    let mut version_row = row("Version", Span::raw(elide(&version, width)));
    if let Some(update) =
        update.filter(|update| version.cell_width() + 2 + update.cell_width() <= width)
    {
        let value = column(&version, width - update.cell_width());
        version_row = row("Version", Span::raw(value));
        version_row.spans.push(Span::styled(update, Theme::WARN));
    }
    let mut lines = vec![version_row];

    let path = display_text(&home_path(&app.config_path));
    let path = privacy::display(&path, app.privacy_mask);
    lines.push(row("Config", Span::raw(middle_elide(&path, width))));

    if let KernelState::Running { since, .. } = app.state {
        let seconds = since.elapsed().as_secs();
        let uptime = format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
        lines.push(row("Uptime", Span::raw(elide(&uptime, width))));
        let memory = app
            .runtime
            .memory
            .or(app.memory)
            .map_or_else(|| "—".into(), runtime::bytes);
        lines.push(row("Memory", Span::raw(elide(&memory, width))));
    }

    for (offset, line) in lines
        .into_iter()
        .take(usize::from(inner.height))
        .enumerate()
    {
        let row = Rect::new(inner.x, inner.y + offset as u16, inner.width, 1);
        frame.render_widget(line, row);
    }
}

fn version_number(text: &str) -> &str {
    let text = text.trim();
    let text = text.strip_prefix("sing-box version ").unwrap_or(text);
    let text = text.split_whitespace().next().unwrap_or_default();
    text.strip_prefix('v').unwrap_or(text)
}

pub(super) fn available_release<'a>(
    current: Option<&str>,
    latest: Option<&'a str>,
) -> Option<&'a str> {
    let current = version_number(current?);
    let latest = version_number(latest?);
    newer_release(current, latest).then_some(latest)
}

fn newer_release(current: &str, release: &str) -> bool {
    let (Some(current_version), Some(release_version)) =
        (KernelVersion::parse(current), KernelVersion::parse(release))
    else {
        return false;
    };
    release_version > current_version
        || (release_version == current_version
            && current
                .split('+')
                .next()
                .is_some_and(|text| text.contains('-'))
            && !release.contains('-'))
}

fn draw_traffic(frame: &mut Frame<'_>, area: Rect, app: &App, running: bool) {
    if area.is_empty() {
        return;
    }
    if running {
        runtime::draw_traffic(frame, area, &app.runtime);
        return;
    }
    let inner = panel(frame, area, " Traffic ");
    if matches!(app.state, KernelState::Starting) {
        EmptyState::new("Kernel starting", "Waiting for traffic samples", None).draw(frame, inner);
    } else {
        EmptyState::stopped("Start sing-box to see live rates").draw(frame, inner);
    }
}

#[derive(Clone, Copy)]
enum QuickStep {
    Import,
    Resume,
    Install,
    Advanced,
    StartKernel,
}

impl QuickStep {
    fn for_app(app: &App) -> Vec<Self> {
        let data = &app.management.snapshot;
        if app.read_only() {
            return Vec::new();
        }
        if data.quick_pending {
            return vec![Self::Resume, Self::Advanced];
        }
        let managed = data.profiles.iter().any(|p| p.active && !p.raw);
        let empty = data.subscriptions.is_empty() && data.local_nodes == 0;
        if empty && (!data.has_config || managed) {
            let mut steps = vec![Self::Import];
            if !data.kernel_available && app.management.kernel_version.is_none() {
                steps.push(Self::Install);
            }
            steps.push(Self::Advanced);
            return steps;
        }
        if !data.has_config {
            return vec![Self::Advanced, Self::Import];
        }
        if matches!(app.state, KernelState::Stopped | KernelState::Failed) {
            return vec![Self::StartKernel];
        }
        Vec::new()
    }

    fn label(self) -> &'static str {
        match self {
            Self::Import => "Quick Import · Enter",
            Self::Resume => "Resume import",
            Self::Install => "Install stable sing-box",
            Self::Advanced => "Manage profiles · 3",
            Self::StartKernel => "Start sing-box",
        }
    }

    fn execute(self, app: &mut App) -> Action {
        match self {
            Self::Import | Self::Resume => app.quick_import(),
            Self::Install => app.kernel_update(true),
            Self::Advanced => {
                app.page = Page::Profiles;
                app.management.focus_profiles = true;
                Action::Continue
            }
            Self::StartKernel => Action::Send(Command::Start),
        }
    }
}

pub(super) fn quick_key(app: &mut App, code: KeyCode) -> Option<Action> {
    if !matches!(
        code,
        KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') | KeyCode::Enter
    ) {
        return None;
    }
    let steps = QuickStep::for_app(app);
    let last = steps.len().checked_sub(1)?;
    app.quick_index = app.quick_index.min(last);
    match code {
        KeyCode::Up | KeyCode::Char('k') => {
            app.quick_index = app.quick_index.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.quick_index = (app.quick_index + 1).min(last);
        }
        KeyCode::Enter => {
            return Some(steps[app.quick_index].execute(app));
        }
        _ => unreachable!(),
    }
    Some(Action::Continue)
}

fn draw_quick_start(frame: &mut Frame<'_>, area: Rect, steps: &[QuickStep], index: usize) {
    if area.is_empty() || steps.is_empty() {
        return;
    }
    let inner = focus_panel(frame, area, "Quick Start", true);
    let list_height = inner.height;
    let selected = index.min(steps.len() - 1);
    let first = (selected + 1).saturating_sub(usize::from(list_height));
    for (row, (index, step)) in steps
        .iter()
        .enumerate()
        .skip(first)
        .take(usize::from(list_height))
        .enumerate()
    {
        let label = format!("{}. {}", index + 1, step.label());
        let area = Rect::new(inner.x, inner.y + row as u16, inner.width, 1);
        frame.render_widget(
            Line::styled(
                column(&label, inner.width),
                focus_row(index == selected, true),
            ),
            area,
        );
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::management::SubscriptionSummary;

    #[test]
    fn dashboard_elides_paths_and_shows_only_a_newer_release() {
        let path = middle_elide("/home/user/a/very/long/日e\u{301}/path/config.json", 22);
        assert!(path.starts_with("/home/"));
        assert!(path.ends_with("config.json"));
        assert!(path.contains('…'));
        assert!(path.cell_width() <= 22);
        assert_eq!(version_number("sing-box version v1.14.12"), "1.14.12");
        assert!(newer_release("1.14.12", "1.14.13"));
        assert!(newer_release("1.14.13-rc.1", "1.14.13"));
        assert!(!newer_release("1.14.13", "1.14.13"));
        assert!(!newer_release("1.14.14", "1.14.13"));
    }

    #[test]
    fn quick_start_opens_guide_without_applying_a_profile() {
        let mut app = App::new("config.json".into());
        assert!(matches!(
            quick_key(&mut app, KeyCode::Enter),
            Some(Action::Continue)
        ));
        assert!(app.page == Page::Dashboard && app.flow_active());
        app.flow = Default::default();
        app.quick_index = 2;
        assert!(matches!(
            quick_key(&mut app, KeyCode::Enter),
            Some(Action::Continue)
        ));
        assert!(app.page == Page::Profiles && app.management.focus_profiles);
    }

    #[test]
    fn dashboard_has_distinct_compact_stopped_and_running_states() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut app = App::new("/some/long/path/to/a/profile/config.json".into());
        app.management.kernel_version = Some("sing-box version 1.14.12".into());
        app.management.snapshot.release = Some("1.14.13".into());
        app.runtime.event(crate::clash_api::Event::Groups(vec![
            crate::clash_api::Group {
                name: "proxy".into(),
                kind: "Selector".into(),
                current: "auto".into(),
                nodes: Vec::new(),
            },
            crate::clash_api::Group {
                name: "auto".into(),
                kind: "URLTest".into(),
                current: "node".into(),
                nodes: Vec::new(),
            },
        ]));

        let mut render = |app: &App| {
            terminal
                .draw(|frame| {
                    draw_dashboard(frame, Rect::new(0, 2, 80, 21), app);
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(80)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let stopped = render(&app);
        for text in [
            "Kernel stopped",
            "s Start",
            "Quick Start",
            "1. Quick Import",
            "2. Manage profiles",
            "→ 1.14.13",
        ] {
            assert!(stopped.contains(text), "{stopped}");
        }
        assert!(!stopped.contains("sing-box version"));
        assert!(!stopped.contains("Status"));
        assert!(stopped.contains("▶ Quick Start"));
        assert!(stopped.contains("Outbound"));
        assert!(stopped.contains("proxy → auto → node"));
        assert!(!stopped.contains("Enter Open"));
        assert!(stopped.lines().any(|line| line.starts_with('└')));
        let bottom = stopped.lines().nth(22).unwrap();
        assert!(
            bottom.starts_with(' ') && bottom.ends_with('┘'),
            "{stopped}"
        );

        app.state = KernelState::Running {
            pid: 1234,
            since: std::time::Instant::now(),
            attached: true,
        };

        app.management.snapshot.has_config = true;
        app.management
            .snapshot
            .subscriptions
            .push(SubscriptionSummary {
                name: "Provider".into(),
                enabled: true,
                nodes: 1,
                used: Some(256),
                total: Some(1024),
                expire: None,
                updated_at: None,
                needs_validation: false,
                ..SubscriptionSummary::default()
            });
        let running = render(&app);
        assert!(running.lines().nth(22).unwrap().ends_with('┘'));
        for text in ["Uptime", "Memory", "Subscription quotas"] {
            assert!(running.contains(text), "{running}");
        }
        assert!(!running.contains("Quick Start"));
        assert!(!running.contains("Kernel stopped"));
        assert!(!running.contains("Running (PID"));
        assert!(!running.contains("Clash API"));
    }

    #[test]
    fn dashboard_shell_card_owns_shortcuts_and_preserves_the_leaf_of_a_long_chain() {
        use crate::clash_api::{Event, Group};

        for (width, height) in [(80, 24), (120, 32), (160, 45)] {
            let mut app = App::new("config.json".into());
            app.event(crate::core::Event::State(KernelState::Running {
                pid: 42,
                since: std::time::Instant::now(),
                attached: true,
            }));
            let local = "127.0.0.1:2080".parse().unwrap();
            app.event(crate::core::Event::Access {
                mixed: Some((local, local)),
                tun: true,
            });
            app.management.snapshot.has_config = true;
            let leaf = format!("{}leaf-01", "东京 Tokyo ".repeat(10));
            app.runtime_event(Event::Groups(vec![
                Group {
                    name: "proxy".into(),
                    kind: "Selector".into(),
                    current: "auto".into(),
                    nodes: Vec::new(),
                },
                Group {
                    name: "auto".into(),
                    kind: "URLTest".into(),
                    current: leaf,
                    nodes: Vec::new(),
                },
            ]));
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| super::super::view::draw(frame, &mut app))
                .unwrap();
            let rows = terminal
                .backend()
                .buffer()
                .content()
                .chunks(usize::from(width))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>();
            let screen = rows.join("\n");
            for label in ["Network", "Shell Proxy", "[Ctrl+O] Spawn Proxy Shell"] {
                assert!(screen.contains(label), "{screen}");
            }
            if !cfg!(windows) {
                assert_eq!(screen.matches("Shell Env").count(), 1, "{screen}");
                assert_eq!(screen.matches("Copy Env").count(), 1, "{screen}");
            }
            assert!(!screen.contains(" Access "), "{screen}");
            let outbound = rows.iter().find(|row| row.contains("Outbound")).unwrap();
            assert!(
                outbound.contains('…') && outbound.contains("leaf-01"),
                "{screen}"
            );
        }
    }

    #[test]
    fn status_uses_runtime_access_at_all_sizes_and_tracks_privacy() {
        use crate::clash_api::{Event, Health, Mode, Traffic};

        for (width, height) in [(80, 24), (120, 32), (160, 45)] {
            let mut app = App::new("config.json".into());
            app.event(crate::core::Event::State(KernelState::Running {
                pid: 42,
                since: std::time::Instant::now(),
                attached: true,
            }));
            app.management.snapshot.active_profile = Some("private.example".into());
            app.management.snapshot.network.mixed_port = 9999;
            app.runtime_event(Event::Health(Health::Online));
            app.runtime_event(Event::Mode(Mode::Rule));
            app.runtime_event(Event::Traffic(Traffic {
                up: 2048,
                down: 8192,
            }));
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut status = |app: &App| {
                terminal
                    .draw(|frame| {
                        super::super::chrome::draw_status(frame, Rect::new(0, 0, width, 1), app)
                    })
                    .unwrap();
                terminal.backend().buffer().content()[..usize::from(width)]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
            };
            let pending = status(&app);
            assert!(
                pending.contains("TUN ?") && pending.contains("LAN ?"),
                "{pending}"
            );
            assert!(!pending.contains("9999"), "{pending}");
            app.event(crate::core::Event::Access {
                mixed: Some((
                    "0.0.0.0:2080".parse().unwrap(),
                    "127.0.0.1:2080".parse().unwrap(),
                )),
                tun: true,
            });
            let running = status(&app);
            for field in [
                "TUN ON",
                "LAN ON",
                "Rule",
                "Mixed :2080",
                "private",
                "↑",
                "↓",
                "q Quit",
            ] {
                assert!(running.contains(field), "{running}");
            }
            app.set_privacy(true);
            let masked = status(&app);
            for field in ["TUN ON", "Privacy", "q Quit"] {
                assert!(masked.contains(field), "{masked}");
            }
            assert!(!masked.contains("private"), "{masked}");
            app.event(crate::core::Event::State(KernelState::Stopped));
            let stopped = status(&app);
            assert!(
                stopped.contains("TUN OFF") && stopped.contains("LAN OFF"),
                "{stopped}"
            );
            assert!(!stopped.contains("2080"), "{stopped}");
        }
    }
}
