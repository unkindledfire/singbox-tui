use std::{fs, path::Path, time::Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::CellWidth};
use tokio::sync::mpsc;

use super::{
    Services,
    app::{Action, Page},
    apply, view,
};
use crate::{
    clash_api::{self, Connection, Connections, Group, Mode, Node, Rule, Traffic},
    core::{Event, ExitMode, KernelState, LogStream, NoticeLevel},
    management::{self, ProfileSummary, Snapshot, SubscriptionSummary},
};

use super::app::App;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const LONG_LABEL: &str =
    "东京 Tokyo · 低延迟线路 / 企业网络与远程协作专用节点 / International Business";
const SAMPLE_PREVIEW: &str = r#"{
  "inbounds": [
    { "type": "mixed", "tag": "mixed-in", "listen": "127.0.0.1", "listen_port": 2080 }
  ],
  "outbounds": [
    { "type": "selector", "tag": "日常 Daily", "outbounds": ["东京 Tokyo", "direct"] },
    { "type": "direct", "tag": "direct" }
  ],
  "route": { "final": "日常 Daily" }
}"#;

pub(super) fn seeded_app() -> App {
    let mut app = App::new("/data/boxtui/runtime/config.json".into());
    app.event(Event::Version("1.14.10".into()));
    app.event(Event::State(KernelState::Running {
        pid: 12345,
        since: Instant::now(),
        attached: true,
    }));
    app.event(Event::RunningSummary(crate::config::summary::RunningSummary::from_config(&serde_json::json!({
        "inbounds":[{"type":"mixed","listen":"127.0.0.1","listen_port":2080}],
        "route":{"rules":[{"clash_mode":"Direct","outbound":"direct"},{"clash_mode":"Global","outbound":"proxy"}],"final":"proxy"}
    }))));
    app.detach_available = cfg!(target_os = "linux");
    let mixed = "127.0.0.1:2080".parse().unwrap();
    app.event(Event::Access {
        mixed: Some((mixed, mixed)),
        tun: false,
    });
    app.runtime_event(clash_api::Event::Reset { controller: true });
    app.runtime_event(clash_api::Event::Health(clash_api::Health::Online));
    app.runtime_event(clash_api::Event::Mode(Mode::Rule));
    app.runtime_event(clash_api::Event::Memory(24 * MIB));
    let nodes = [
        ("东京 Tokyo", "VLESS", Some(44)),
        ("新加坡 Singapore", "Hysteria2", Some(235)),
        ("法兰克福 Frankfurt", "Trojan", Some(682)),
        ("纽约 New York", "VMess", None),
        ("直连 Direct", "Direct", None),
    ]
    .map(|(name, kind, delay)| Node {
        name: name.into(),
        kind: kind.into(),
        delay,
    });
    app.runtime_event(clash_api::Event::Groups(vec![
        Group {
            name: "日常 Daily".into(),
            kind: "Selector".into(),
            nodes: nodes.to_vec(),
            current: nodes[0].name.clone(),
        },
        Group {
            name: "自动 Auto".into(),
            kind: "URLTest".into(),
            nodes: nodes[..3].to_vec(),
            current: nodes[0].name.clone(),
        },
    ]));
    app.runtime_event(clash_api::Event::Delays(vec![(
        nodes[3].name.clone(),
        clash_api::DelayResult::TimedOut,
    )]));
    app.toast = None;

    let connections = [
        ("document.example.test", "tcp", "DomainSuffix", "日常 Daily"),
        ("192.0.2.1", "udp", "IPCIDR", "直连 Direct"),
        ("api.service.example.test", "tcp", "Match", "自动 Auto"),
    ]
    .map(|(host, network, rule, chain)| {
        let mut connection = Connection {
            id: host.into(),
            upload: MIB,
            download: 12 * MIB,
            rule: rule.into(),
            rule_payload: host.into(),
            chains: vec![chain.into()],
            ..Connection::default()
        };
        connection.metadata.host = host.into();
        connection.metadata.network = network.into();
        connection.metadata.destination_port = "443".into();
        connection
    });
    app.runtime_event(clash_api::Event::Connections(
        Connections {
            download_total: 36 * MIB,
            upload_total: 3 * MIB,
            connections: connections.into(),
        },
        Instant::now(),
    ));
    for sample in [30, 12, 4, 6, 72, 3, 42, 16, 64, 22, 60, 54, 27, 32, 28] {
        app.runtime_event(clash_api::Event::Traffic(Traffic {
            up: sample * 2048,
            down: sample * 16_384,
        }));
    }
    app.runtime_event(clash_api::Event::Rules(
        [
            ("DomainSuffix", "example.test", "日常 Daily"),
            ("IPCIDR", "192.0.2.0/24", "直连 Direct"),
            ("Match", "", "自动 Auto"),
        ]
        .map(|(kind, payload, proxy)| Rule {
            kind: kind.into(),
            payload: payload.into(),
            proxy: proxy.into(),
        })
        .into(),
    ));
    app.event(Event::Log(
        LogStream::Stdout,
        "INFO mixed listener bound to 127.0.0.1:2080".into(),
    ));
    app.event(Event::Log(
        LogStream::Stderr,
        "WARN outbound 测速 timeout".into(),
    ));
    app.event(Event::Log(
        LogStream::Stderr,
        "ERROR connection handshake expired".into(),
    ));
    app.management
        .event(management::Event::Snapshot(Box::new(Snapshot {
            subscriptions: vec![
                SubscriptionSummary {
                    name: "海外 Overseas".into(),
                    enabled: true,
                    nodes: 42,
                    used: Some(28 * GIB),
                    total: Some(100 * GIB),
                    expire: Some(1_893_456_000),
                    updated_at: Some(1_800_000_000),
                    needs_validation: false,
                    ..Default::default()
                },
                SubscriptionSummary {
                    name: "备用 Backup".into(),
                    enabled: false,
                    nodes: 3,
                    used: Some(0),
                    total: None,
                    expire: None,
                    updated_at: None,
                    needs_validation: false,
                    ..Default::default()
                },
            ],
            profiles: vec![
                ProfileSummary {
                    name: "日常 Daily".into(),
                    path: "/data/boxtui/profiles/日常 Daily.toml".into(),
                    details: Some(management::ProfileDetails {
                        subscriptions: vec!["海外 Overseas".into()],
                        nodes: Some(42),
                        routing: "Shared",
                        dns: "Shared",
                        inbounds: "Mixed".into(),
                    }),
                    active: true,
                    raw: false,
                },
                ProfileSummary {
                    name: "本地 Local".into(),
                    path: "/data/boxtui/profiles/本地 Local.toml".into(),
                    active: false,
                    raw: true,
                    ..Default::default()
                },
            ],
            active_profile: Some("日常 Daily".into()),
            has_config: true,
            data_dir: "/data/boxtui".into(),
            network: crate::config::NetworkSettings {
                mixed_port: 2080,
                ..Default::default()
            },
            controller: Some(crate::config::summary::Controller {
                address: "127.0.0.1:9090".into(),
                loopback: true,
                authenticated: true,
            }),
            delay_url: "https://probe.example.test/generate_204".into(),
            refresh_seconds: 3,
            kernel: "/usr/local/bin/sing-box".into(),
            local_nodes: 2,
            release: Some("1.14.11".into()),
            ..Snapshot::default()
        })));
    app
}

fn press(app: &mut App, code: KeyCode) {
    let modifiers = match code {
        KeyCode::Char(ch) if ch.is_ascii_uppercase() => KeyModifiers::SHIFT,
        _ => KeyModifiers::NONE,
    };
    let (core_commands, _) = mpsc::channel(1);
    let (runtime_commands, _) = mpsc::channel(1);
    let (_, runtime_events) = mpsc::channel(1);
    let (management_commands, _) = mpsc::channel(1);
    let (_, management_events) = mpsc::channel(1);
    let services = Services::new(
        runtime_commands,
        runtime_events,
        management_commands,
        management_events,
        false,
    );
    let action = app.key(KeyEvent::new(code, modifiers));
    assert!(apply(action, app, &core_commands, &services, &mut None).is_none());
}

const IMPORT_NAME: &str = "测试 Lab";

fn submit_fixture_import(app: &mut App) {
    let (commands, _core_requests) = mpsc::channel(1);
    let (runtime_commands, _runtime_requests) = mpsc::channel(1);
    let (_, runtime_events) = mpsc::channel(1);
    let (management_commands, mut requests) = mpsc::channel(1);
    let (_, management_events) = mpsc::channel(1);
    let services = Services::new(
        runtime_commands,
        runtime_events,
        management_commands,
        management_events,
        false,
    );
    app.page = Page::Profiles;
    press(app, KeyCode::Left);
    app.management.add_subscription();
    app.management.paste(IMPORT_NAME);
    press(app, KeyCode::Enter);
    app.management.paste("https://example.test/nodes");
    let action = app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(apply(action, app, &commands, &services, &mut None).is_none());
    assert!(matches!(requests.try_recv(),
        Ok(management::Command::ImportSubscription { name, url })
            if name == IMPORT_NAME && url == "https://example.test/nodes"
    ));
}

fn finish_fixture_import(app: &mut App) {
    let mut snapshot = std::mem::take(&mut app.management.snapshot);
    snapshot.subscriptions.push(SubscriptionSummary {
        name: IMPORT_NAME.into(),
        enabled: true,
        nodes: 7,
        used: Some(0),
        total: None,
        expire: None,
        updated_at: Some(1_800_000_000),
        needs_validation: false,
        ..Default::default()
    });
    app.management_event(management::Event::Snapshot(Box::new(snapshot)));
    app.management_event(management::Event::SubscriptionImported {
        name: IMPORT_NAME.into(),
        message: format!("Imported {IMPORT_NAME} · 7 nodes"),
    });
}

#[test]
fn import_completion_preserves_navigation_and_modal_focus() {
    for interaction in [None, Some('j'), Some('2'), Some('a'), Some('?')] {
        let mut app = seeded_app();
        submit_fixture_import(&mut app);
        if let Some(key) = interaction {
            press(&mut app, KeyCode::Char(key));
        }
        finish_fixture_import(&mut app);
        assert!(app.pending_import_focus.is_none());
        assert!(
            app.toast
                .as_ref()
                .is_some_and(|toast| toast.text.contains("7 nodes"))
        );
        match interaction {
            Some('2') => assert!(app.page == Page::Proxies),
            Some('a') => assert!(app.flow_active()),
            Some('?') => assert!(app.help),
            None | Some('j') => {
                let action = app.key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
                let expected = if interaction.is_none() { 2 } else { 1 };
                assert!(
                    matches!(action, Action::Manage(management::Command::EditSubscription(index))
                    if index == expected)
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn filtered_disconnect_shows_count_and_invalidates_confirmation_when_controller_changes() {
    for (width, height) in [(80, 24), (120, 36)] {
        let mut app = seeded_app();
        app.page = Page::Connections;
        press(&mut app, KeyCode::Char('/'));
        for ch in "doc".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        let image = capture(&mut app, "filtered-disconnect", ": Actions", width, height);
        assert!(image.lines().last().unwrap().contains("Esc Clear filter"));
        press(&mut app, KeyCode::Char(':'));
        app.paste("close filtered");
        capture(
            &mut app,
            "filtered-menu",
            "Disconnect matching / all",
            width,
            height,
        );
        press(&mut app, KeyCode::Enter);
        capture(
            &mut app,
            "filtered-confirmation",
            "Disconnect matching 1 connection?",
            width,
            height,
        );
        app.runtime_event(clash_api::Event::Reset { controller: true });
        assert!(app.confirm.is_none());
    }
}

fn capture(app: &mut App, name: &str, expected: &str, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut output = String::new();
    for y in 0..height {
        let mut row = String::new();
        let mut x = 0;
        while x < width {
            let symbol = buffer[(x, y)].symbol();
            row.push_str(symbol);
            // A rendered wide grapheme already occupies its continuation cells.
            x += symbol.cell_width().max(1);
        }
        assert_eq!(
            row.cell_width(),
            width,
            "{name} at {width}x{height}, row {y}"
        );
        output.push_str(row.trim_end());
        output.push('\n');
    }
    let footer = output.lines().last().unwrap();
    assert!(footer.ends_with(": Actions · ? Help"), "{name}: {footer}");
    assert_eq!(footer.cell_width(), width, "{name}: {footer}");
    let local = footer.trim_end_matches(": Actions · ? Help").trim();
    assert!(local.split(" · ").count() <= 5, "{name}: {local}");
    assert!(!local.contains(": Actions"), "{name}: {local}");
    for banned in [
        "q/Q",
        "a/A",
        "u/U",
        "u / U",
        "a / A",
        "q / Q",
        "[D]ebug",
        "[W]arn",
        "Stop/exit",
    ] {
        assert!(!output.contains(banned), "{name}: {banned}");
    }
    assert!(
        output.contains(expected),
        "{name} at {width}x{height} needs {expected:?}\n{output}"
    );

    if let Ok(batch) = std::env::var("BOXTUI_UX_SNAPSHOTS") {
        assert!(
            !batch.is_empty()
                && batch
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "use a short batch name such as before or after"
        );
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/ux")
            .join(batch);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join(format!("{name}-{width}x{height}.txt")),
            &output,
        )
        .unwrap();
    }
    output
}

#[test]
fn review_frames() {
    for (width, height) in [(80, 24), (120, 32), (120, 36), (160, 45)] {
        let mut app = seeded_app();
        let render = |app: &mut App, name, expected| capture(app, name, expected, width, height);
        for (page, name, expected) in [
            (Page::Dashboard, "dashboard", "海外 Overseas"),
            (Page::Proxies, "proxies", "timeout"),
            (Page::Profiles, "profiles", "42 nodes"),
            (Page::Rules, "rules", "DomainSuffix"),
            (Page::Connections, "connections", "Destination"),
            (Page::Logs, "logs", "handshake expired"),
            (Page::Settings, "settings", "Network & TUN"),
        ] {
            app.page = page;
            let image = render(&mut app, name, expected);
            if page == Page::Settings {
                press(&mut app, KeyCode::End);
                let bottom = render(&mut app, "settings-bottom", "/data/boxtui");
                assert!(bottom.contains("Local nodes"));
                press(&mut app, KeyCode::Home);
            }
            if matches!(page, Page::Dashboard) {
                assert!(image.contains("72.0 GiB") && image.contains("2030-01-01"));
                assert!(
                    image.contains(":2080") && image.contains("TUN OFF"),
                    "{image}"
                );
                let up = image
                    .lines()
                    .position(|l| l.contains("↑ Upload · peak"))
                    .unwrap();
                let down = image
                    .lines()
                    .position(|l| l.contains("↓ Download · peak"))
                    .unwrap();
                assert!(down > up + 1);
                assert!(image.contains("L Toggle LAN") && !image.contains("[U]"));
                assert!(!image.contains("Mixed port"));
                #[cfg(not(windows))]
                assert_eq!(image.matches("Copy Env").count(), 1);
                assert!(image.contains("→ 1.14.11"));
            }
        }

        app.page = Page::Proxies;
        press(&mut app, KeyCode::Right);
        render(&mut app, "proxies-node-focus", "timeout");
        app.runtime_event(clash_api::Event::Busy(Some("Testing latency…")));
        let image = render(&mut app, "proxies-testing", "Testing");
        assert!(image.lines().next().unwrap().contains("Testing"));
        app.runtime_event(clash_api::Event::Busy(None));
        app.runtime_event(clash_api::Event::Delays(vec![(
            "纽约 New York".into(),
            clash_api::DelayResult::TimedOut,
        )]));
        let image = render(&mut app, "proxies-test-complete", "1 tested · 1 timed out");
        assert!(!image.contains("Testing latency…"));
        app.toast = None;
        press(&mut app, KeyCode::Char('/'));
        for ch in "东京 Very long ".repeat(12).chars().chain("query".chars()) {
            press(&mut app, KeyCode::Char(ch));
        }
        render(&mut app, "proxies-search", "query▏");
        press(&mut app, KeyCode::Enter);
        let image = render(&mut app, "proxies-filter", "No matching nodes");
        let footer = image.lines().last().unwrap();
        assert!(footer.contains("Esc Clear filter") && footer.contains("? Help"));
        assert!(footer.contains(": Actions"));
        for unavailable in ["Enter Select", "t Test", "o Sort"] {
            assert!(!footer.contains(unavailable), "{footer}");
        }
        assert_eq!(image.matches("Esc Clear filter").count(), 1);
        press(&mut app, KeyCode::Esc);
        let image = render(&mut app, "proxies-filter-cleared", "Enter Select");
        let footer = image.lines().last().unwrap();
        assert!(
            footer.contains("t Test")
                && footer.contains(": Actions")
                && footer.contains("/ Search")
        );

        app.page = Page::Connections;
        press(&mut app, KeyCode::Char('/'));
        for ch in "nothing matches".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        let image = render(&mut app, "connections-filter", "No matching connections");
        let footer = image.lines().last().unwrap();
        assert!(footer.contains("Esc Clear filter") && footer.contains(": Actions"));
        assert!(!footer.contains("Disconnect"));
        assert_eq!(image.matches("Esc Clear filter").count(), 1);
        press(&mut app, KeyCode::Char(' '));
        let image = render(&mut app, "connections-paused-filter", "Space Resume");
        assert!(image.lines().last().unwrap().contains("Esc Clear filter"));
        press(&mut app, KeyCode::Esc);
        let image = render(&mut app, "connections-filter-cleared", "d Disconnect");
        assert!(image.lines().last().unwrap().contains("Space Resume"));

        app.page = Page::Profiles;
        press(&mut app, KeyCode::Right);
        render(&mut app, "profiles-profile-focus", "日常 Daily");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char(':'));
        app.paste("add subscription manually");
        render(&mut app, "add-menu", "Add subscription manually");
        press(&mut app, KeyCode::Enter);
        app.management.paste("  测试 Lab  ");
        render(&mut app, "import-name", "测试 Lab");
        press(&mut app, KeyCode::Enter);
        app.management.paste(&format!(
            "https://sub.example.test/{}?region=东京&profile=daily&channel=stable",
            "sample-segment/".repeat(12)
        ));
        render(&mut app, "import-url", "channel=stable");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Enter);
        app.management.paste("sub.example.test/目录");
        press(&mut app, KeyCode::Enter);
        render(&mut app, "import-invalid-url", "Enter a valid URL");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('?'));
        render(&mut app, "help", "Toggle subscription");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Char('?'));
        render(&mut app, "help-profile-focus", "Shortcuts");
        press(&mut app, KeyCode::Esc);
        app.management
            .event(management::Event::Preview(SAMPLE_PREVIEW.into()));
        render(&mut app, "preview", "\"type\": \"mixed\"");
        press(&mut app, KeyCode::Esc);
        app.notify(
            NoticeLevel::Error,
            "Configuration check failed\nroute: missing outbound 标记 / sample".into(),
        );
        render(&mut app, "error", "missing outbound 标记");
        app.notify(
            NoticeLevel::Error,
            format!("{} final marker", "检查失败".repeat(12)),
        );
        render(&mut app, "long-error", "final marker");
        app.toast = None;

        app.page = Page::Connections;
        let image = render(&mut app, "connections", "document.example.test:443");
        let header = image.lines().nth(3).unwrap();
        assert!(header.contains("Up") && header.contains("Down"), "{header}");
        assert!(header.contains("Chain"), "{header}");
        let first_connection = image.lines().nth(4).unwrap();
        assert!(first_connection.contains("1.0 MiB") && first_connection.contains("12.0 MiB"));
        press(&mut app, KeyCode::Char('D'));
        render(&mut app, "confirm", "Disconnect ALL");
        press(&mut app, KeyCode::Esc);

        let long_timeout = format!("纽约 New York · {LONG_LABEL}");
        for group in &mut app.runtime.groups {
            for node in &mut group.nodes {
                match node.name.as_str() {
                    "东京 Tokyo" => node.name = LONG_LABEL.into(),
                    "纽约 New York" => node.name = long_timeout.clone(),
                    _ => {}
                }
            }
            group.current = LONG_LABEL.into();
        }
        app.runtime_event(clash_api::Event::Delays(vec![(
            long_timeout,
            clash_api::DelayResult::TimedOut,
        )]));
        app.toast = None;
        app.management.snapshot.active_profile = Some(LONG_LABEL.into());
        app.management.snapshot.subscriptions[0].name = LONG_LABEL.into();
        app.management.snapshot.profiles[0].name = LONG_LABEL.into();
        app.page = Page::Dashboard;
        let image = render(&mut app, "long-dashboard", "2030-01-01");
        let status = image.lines().next().unwrap();
        if width == 120 {
            assert!(status.contains("PID 12345") && status.contains("Attached"));
        }
        assert!(status.contains("Rule") && status.contains(":2080") && status.contains("…"));
        assert!(status.contains("↑") && status.contains("↓") && status.contains("q Quit"));
        if width < 160 {
            assert!(status.contains("↑56K/s ↓448K/s"), "{status}");
        } else {
            assert!(status.contains("↑ 56.0 KiB/s  ↓ 448.0 KiB/s"), "{status}");
        }
        assert!(image.contains("东京 Tokyo") && image.contains("72.0 GiB"));
        assert!(image.contains("L Toggle LAN"));

        app.page = Page::Proxies;
        let image = render(&mut app, "long-proxies", "timeout");
        let first = image.lines().find(|line| line.contains("44 ms")).unwrap();
        let second = image.lines().find(|line| line.contains("235 ms")).unwrap();
        assert!(first.contains("…") && first.contains("VLESS"));
        let timeout = image.lines().find(|line| line.contains("timeout")).unwrap();
        assert!(timeout.contains("…") && timeout.contains("VMess"));
        assert_eq!(
            first[..first.find("44 ms").unwrap()].cell_width(),
            second[..second.find("235 ms").unwrap()].cell_width(),
            "{image}"
        );

        app.page = Page::Profiles;
        let image = render(&mut app, "long-profiles", "42 nodes");
        let first = image.lines().nth(3).unwrap();
        assert!(first.contains("managed") && first.matches('…').count() >= 2);

        app.page = Page::Dashboard;
        let visible_quotas = if width == 80 { 5 } else { 9 };
        app.management.snapshot.subscriptions = (1..=visible_quotas)
            .map(|ordinal| SubscriptionSummary {
                name: format!("{ordinal} {LONG_LABEL}"),
                enabled: true,
                nodes: 42,
                used: Some(0),
                total: Some(ordinal * GIB),
                expire: Some(1_893_456_000),
                updated_at: None,
                needs_validation: false,
                ..Default::default()
            })
            .collect();
        let image = render(&mut app, "many-quotas", "Subscription quotas");
        // A compact meter preserves every allowance when space is limited.
        for ordinal in 1..=visible_quotas {
            assert!(image.contains(&format!("{ordinal}.0 GiB")), "{image}");
        }
        assert_eq!(image.matches("2030-01-01").count(), visible_quotas as usize);

        let mut importer = seeded_app();
        submit_fixture_import(&mut importer);
        render(&mut importer, "import-progress", "Importing subscription");
        finish_fixture_import(&mut importer);
        let image = render(
            &mut importer,
            "import-complete",
            "Imported 测试 Lab · 7 nodes",
        );
        assert!(image.contains("press Enter to apply"));
        assert!(!image.contains("Importing subscription"));

        let mut empty = App::new("/data/boxtui/runtime/config.json".into());
        let image = render(&mut empty, "empty-dashboard", "Stopped");
        assert!(!image.contains(":0"));
        assert!(image.lines().next().unwrap().contains("TUN"));
        empty.page = Page::Proxies;
        let image = render(&mut empty, "empty-proxies", "Kernel stopped");
        assert_eq!(image.matches("Kernel stopped").count(), 1);
        assert!(!image.lines().last().unwrap().contains("t Test"));
        assert!(!image.lines().last().unwrap().contains("T Group"));
        press(&mut empty, KeyCode::Right);
        let image = render(&mut empty, "empty-proxies-node-focus", "s Start");
        assert!(!image.lines().last().unwrap().contains("Enter Select"));
        empty.page = Page::Profiles;
        let image = render(&mut empty, "empty-profiles", "a Add");
        assert!(image.contains("No profiles"));
        empty.page = Page::Connections;
        let image = render(&mut empty, "empty-connections", "Kernel stopped");
        assert!(!image.lines().last().unwrap().contains("Disconnect"));

        empty.event(Event::State(app.state));
        render(
            &mut empty,
            "connections-unavailable",
            "Clash API is unavailable",
        );
        empty.runtime_event(clash_api::Event::Reset { controller: true });
        render(&mut empty, "connections-loading", "Waiting for connections");
        empty.runtime_event(clash_api::Event::Connections(
            Connections::default(),
            Instant::now(),
        ));
        render(&mut empty, "connections-idle", "No active connections");
        empty.page = Page::Proxies;
        render(&mut empty, "proxies-loading", "Waiting for strategy");
        empty.runtime_event(clash_api::Event::Groups(Vec::new()));
        let image = render(&mut empty, "proxies-no-groups", "No strategy groups");
        assert!(!image.contains("▶"));

        empty.page = Page::Dashboard;
        empty.event(Event::State(KernelState::Stopped));
        empty.event(Event::Version("1.14.10".into()));
        empty.management.snapshot.has_config = true;
        render(&mut empty, "dashboard-ready", "s Start");
        empty.event(Event::CheckingConfig(true));
        let image = render(&mut empty, "dashboard-checking", "Checking configuration…");
        assert!(
            image
                .lines()
                .next()
                .unwrap()
                .contains("Checking configuration…")
        );
        empty.event(Event::CheckingConfig(false));
        empty.management_event(management::Event::Busy(Some("Checking for updates…")));
        let image = render(&mut empty, "dashboard-updating", "Checking for updates…");
        assert!(!image.contains("Checking configuration…"));
        empty.management_event(management::Event::Busy(None));
        let image = render(&mut empty, "dashboard-update-complete", "s Start");
        assert!(!image.contains("Checking for updates…"));

        let mut busy = seeded_app();
        busy.event(Event::State(KernelState::Running {
            pid: 1_234_567,
            since: Instant::now(),
            attached: true,
        }));
        busy.runtime_event(clash_api::Event::Mode(Mode::Global));
        busy.flow.running_port = Some(65535);
        busy.flow.running_lan = Some(true);
        busy.event(Event::Access {
            mixed: None,
            tun: true,
        });
        busy.event(Event::CheckingConfig(true));
        let label = if width == 80 {
            "Check…"
        } else {
            "Checking config"
        };
        let image = render(&mut busy, "busy-attached-check", label);
        let status = image.lines().next().unwrap();
        if width == 120 {
            assert!(status.contains("PID 1234567") && status.contains("Attached"));
        }
        for detail in ["Global", ":65535", "LAN", label] {
            assert!(status.contains(detail), "{status}");
        }
        busy.event(Event::CheckingConfig(false));
        busy.management_event(management::Event::Busy(Some("Fetching subscriptions…")));
        let label = if width == 80 {
            "Fetch…"
        } else {
            "Fetching subs"
        };
        let image = render(&mut busy, "busy-attached-fetch", label);
        let status = image.lines().next().unwrap();
        assert!(
            status.contains(label) && status.contains(":65535") && status.contains("LAN"),
            "{status}"
        );
        assert!(!status.contains("Checking"));
    }
}

#[test]
fn stopped_pages_keep_global_exits_and_offer_only_applicable_actions() {
    use crate::core::Command;
    let mut app = App::new("config.json".into());
    let mut exit_column = None;
    for (page, name) in Page::ALL.into_iter().zip([
        "dashboard",
        "proxies",
        "profiles",
        "rules",
        "connections",
        "logs",
        "settings",
    ]) {
        app.page = page;
        let screen = capture(&mut app, &format!("stopped-{name}"), "○ Stopped", 80, 24);
        let top = screen.lines().next().unwrap();
        let bottom = screen.lines().last().unwrap();
        let exit = top.find("q Quit").unwrap();
        assert_eq!(*exit_column.get_or_insert(exit), exit);
        assert!(!bottom.contains("q Quit") && !bottom.contains("Detach"));
        assert!(bottom.contains("? Help"), "{bottom}");
        if matches!(
            page,
            Page::Proxies | Page::Rules | Page::Connections | Page::Logs
        ) {
            assert!(screen.contains("Kernel stopped"), "{name}");
            assert!(bottom.contains("s Start"));
            for unavailable in ["Space Pause", "X Close all", "o Sort", "t Test"] {
                assert!(!bottom.contains(unavailable), "{bottom}");
            }
            assert!(matches!(
                app.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
                Action::Send(Command::Start)
            ));
        }
        if page == Page::Profiles {
            assert!(bottom.contains("a Add"));
            for unavailable in ["e Edit", "R Refresh", "Space Toggle"] {
                assert!(!bottom.contains(unavailable), "{bottom}");
            }
        }
    }
}

#[test]
fn running_shortcuts_sort_and_settings_accepts_only_seven() {
    let mut app = seeded_app();
    for page in [Page::Proxies, Page::Connections] {
        app.page = page;
        assert!(matches!(
            app.key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)),
            Action::Continue
        ));
        let screen = capture(&mut app, "sort", "Sort:", 80, 24);
        assert!(!screen.contains("Sort: Default") && !screen.contains("Sort: Kernel"));
    }
    app.page = Page::Dashboard;
    press(&mut app, KeyCode::Char('0'));
    assert!(app.page == Page::Dashboard);
    press(&mut app, KeyCode::Char('7'));
    assert!(app.page == Page::Settings);
    press(&mut app, KeyCode::Char(']'));
    assert!(app.page == Page::Dashboard);
    press(&mut app, KeyCode::Char('['));
    assert!(app.page == Page::Settings);
}

#[tokio::test]
async fn rule_sections_load_local_summaries_without_editing_or_showing_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("templates");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("dns.json"),
        r#"{"servers":[{"type":"local","tag":"system-resolver"}]}"#,
    )
    .unwrap();
    fs::write(dir.join("inbounds.json"),r#"[{"type":"mixed","tag":"local-in","listen_port":2180,"users":[{"password":"never-display"}]}]"#).unwrap();
    let mut app = App::new("config.json".into());
    app.management.snapshot.data_dir = temp.path().display().to_string();
    app.page = Page::Rules;
    let mut reader = super::rules::Reader::default();
    for (label, expected) in [("dns", "system-resolver"), ("inbounds", "local-in")] {
        assert!(matches!(
            app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
            Action::Continue
        ));
        reader.sync(&mut app);
        app.management.rules.rows = Some(reader.next().await);
        let image = capture(&mut app, label, expected, 80, 24);
        assert!(image.contains("Local template") && !image.contains("never-display"));
    }
    assert!(matches!(
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Action::Manage(management::Command::EditTemplate(
            management::Template::Inbounds
        ))
    ));
    assert!(matches!(
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        Action::Manage(management::Command::EditTemplate(
            management::Template::Routing
        ))
    ));
}

#[test]
fn logs_surface_level_and_pause_state_without_losing_stopped_history() {
    let mut app = seeded_app();
    app.page = Page::Logs;
    for level in ["Debug", "Info", "Warn"] {
        press(&mut app, KeyCode::Char('f'));
        capture(&mut app, "logs-filter", &format!("Level: {level}"), 80, 24);
    }
    press(&mut app, KeyCode::Char(' '));
    let screen = capture(&mut app, "logs-paused", "PAUSED", 80, 24);
    assert!(screen.contains("Level: Warn") && screen.contains("Space Resume"));
    for level in ["Error", "All"] {
        press(&mut app, KeyCode::Char('f'));
        capture(&mut app, "logs-filter", &format!("Level: {level}"), 80, 24);
    }
    press(&mut app, KeyCode::Char(' '));
    capture(&mut app, "logs-resumed", "FOLLOW", 80, 24);
    app.event(Event::State(KernelState::Stopped));
    let screen = capture(&mut app, "logs-after-stop", "handshake expired", 80, 24);
    assert!(!screen.contains("STOPPED") && !screen.contains("Level:"));
    assert!(screen.contains("s Start") && !screen.contains("Space Pause"));
}

#[test]
fn quit_is_explicit_when_running_and_never_leaks_to_the_page() {
    let mut app = seeded_app();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    for help in [false, true] {
        app.help = help;
        press(&mut app, KeyCode::Char('q'));
        let screen = capture(&mut app, "quit", "[x] Stop kernel & quit", 80, 24);
        if cfg!(target_os = "linux") {
            assert!(screen.contains("[Enter/b] Detach to Background (Keep Running)"));
        }
        press(&mut app, KeyCode::Char('3'));
        assert!(app.page == Page::Dashboard);
        press(&mut app, KeyCode::Esc);
        assert!(app.menu.is_none() && !app.help);
    }
    press(&mut app, KeyCode::Char('q'));
    assert!(matches!(
        app.key(key(KeyCode::Char('x'))),
        Action::Quit(ExitMode::Stop)
    ));
    #[cfg(target_os = "linux")]
    {
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(
            app.key(key(KeyCode::Enter)),
            Action::Quit(ExitMode::Detach)
        ));
    }
    app.event(Event::State(KernelState::Stopped));
    assert!(matches!(
        app.key(key(KeyCode::Char('q'))),
        Action::Quit(ExitMode::Detach)
    ));
    assert!(app.menu.is_none());
}

#[test]
fn global_actions_are_searchable_from_every_page_and_keep_update_confirmation() {
    let mut app = seeded_app();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    for page in Page::ALL {
        app.page = page;
        press(&mut app, KeyCode::Char('?'));
        capture(
            &mut app,
            &format!("help-{}", page as usize),
            "Actions · search",
            80,
            24,
        );
        press(&mut app, KeyCode::Esc);
        for (query, label) in [
            ("rn dctr", "Run Doctor"),
            ("privacy", "Toggle Privacy Mask"),
            ("vldte cfg", "Validate Config"),
            ("chk updt krnl", "Check / update kernel"),
        ] {
            press(&mut app, KeyCode::Char(':'));
            app.paste(query);
            capture(&mut app, "action-search", label, 80, 24);
            press(&mut app, KeyCode::Esc);
        }
        assert!(app.menu.is_none());
    }
    press(&mut app, KeyCode::Char(':'));
    app.paste("check / update kernel");
    assert!(matches!(app.key(enter), Action::KernelMaintenance));
    app.menu = Some(super::menu::Menu::maintenance());
    capture(&mut app, "kernel-menu", "Check for updates", 80, 24);
    assert!(matches!(
        app.key(enter),
        Action::Manage(management::Command::CheckUpdate)
    ));
    app.menu = Some(super::menu::Menu::maintenance());
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert!(app.confirm.is_some());
    assert!(matches!(
        app.key(enter),
        Action::Manage(management::Command::InstallUpdate)
    ));
}

#[test]
fn modifiers_are_scoped_and_group_testing_defaults_to_cancel() {
    let mut app = seeded_app();
    for page in Page::ALL {
        app.page = page;
        press(&mut app, KeyCode::Char('T'));
        assert!(
            matches!(app.menu, Some(super::menu::Menu::Tun(_)))
                || matches!(
                    app.confirm,
                    Some((_, Action::Manage(management::Command::ToggleTun(_))))
                )
        );
        press(&mut app, KeyCode::Esc);
        let shell = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(matches!(
            app.key(shell),
            Action::Terminal(super::TerminalTask::Shell(_))
        ));
        assert!(matches!(
            app.key(KeyEvent {
                kind: crossterm::event::KeyEventKind::Repeat,
                ..shell
            }),
            Action::Continue
        ));
        press(&mut app, KeyCode::Tab);
        assert!(app.page != page);
        press(&mut app, KeyCode::BackTab);
        assert!(app.page == page);
    }
    app.page = Page::Proxies;
    let group = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT);
    let Action::Confirm(message, clash_api::Command::Delay { nodes }) = app.key(group) else {
        panic!("missing confirmation")
    };
    assert!(message.contains(&nodes.len().to_string()));
    app.confirm = Some((
        message.into(),
        Action::Runtime(clash_api::Command::Delay { nodes }),
    ));
    press(&mut app, KeyCode::Enter);
    assert!(app.confirm.is_none());
    press(&mut app, KeyCode::Char('/'));
    press(&mut app, KeyCode::Char('T'));
    assert!(matches!(app.key(group), Action::Continue));
    assert!(app.searching() && app.menu.is_none() && app.confirm.is_none());
}

#[test]
fn service_actions_require_explicit_confirmation_and_known_ownership() {
    use crate::core::ownership::RuntimeOwnership;
    let mut app = App::new("config.json".into());
    app.flow.owner = RuntimeOwnership::ExternalService { main_pid: Some(81) };
    app.flow.service_installed = true;
    press(&mut app, KeyCode::F(4));
    capture(&mut app, "service", "PID 81", 80, 24);
    press(&mut app, KeyCode::Char('r'));
    assert!(app.explicit_confirm());
    press(&mut app, KeyCode::Enter);
    assert!(app.confirm.is_none() && app.terminal.is_none());
    app.flow.owner = RuntimeOwnership::Unknown;
    press(&mut app, KeyCode::F(4));
    press(&mut app, KeyCode::Char('x'));
    assert!(app.confirm.is_none() && app.terminal.is_none());
    assert!(matches!(app.request_quit(), Action::Quit(ExitMode::Detach)));
}

#[test]
fn panes_share_navigation_and_add_follows_focus() {
    let mut app = seeded_app();
    for page in [Page::Proxies, Page::Profiles] {
        app.page = page;
        for (key, right) in [
            (KeyCode::Left, false),
            (KeyCode::Right, true),
            (KeyCode::Left, false),
            (KeyCode::Char('l'), true),
            (KeyCode::Char('h'), false),
        ] {
            press(&mut app, key);
            assert!(app.page == page);
            assert_eq!(
                if page == Page::Proxies {
                    app.runtime.proxies.focus_nodes
                } else {
                    app.management.focus_profiles
                },
                right
            );
        }
    }
    press(&mut app, KeyCode::Char('i'));
    capture(&mut app, "raw-nodes", "Import raw nodes", 80, 24);
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Char('a'));
    capture(&mut app, "new-profile", "New profile", 80, 24);
}

#[test]
fn user_paths_are_compact_and_keep_the_original_file_targets() {
    let Some(home) = std::env::home_dir().filter(|p| p.is_absolute()) else {
        return;
    };
    let dir = home.join(".local/share/boxtui");
    let config = dir.join("runtime/config.json");
    let mut app = seeded_app();
    app.config_path = config.clone();
    app.management.snapshot.data_dir = dir.display().to_string();
    app.management.snapshot.kernel = home.join("bin/sing-box").display().to_string();
    app.management.snapshot.profiles[0].name = "home".into();
    app.management.snapshot.profiles[0].path = dir.join("profiles/home.toml");
    for (width, height) in [(80, 24), (120, 36)] {
        app.page = Page::Dashboard;
        let image = capture(&mut app, "home-dashboard", "~/", width, height);
        assert!(image.contains("config.json"));
        if width == 120 {
            assert!(image.contains("~/.local/share/boxtui/runtime/config.json"));
        } else {
            assert!(image.contains("~/…/runtime/config.json"));
        }
        app.page = Page::Profiles;
        let image = capture(&mut app, "home-profile", "~/", width, height);
        assert!(image.contains("home.toml"));
        assert!(!image.contains("Active · managed"));
        assert!(
            image
                .lines()
                .nth(usize::from(height - 7))
                .unwrap()
                .contains("──────")
        );
        app.page = Page::Settings;
        press(&mut app, KeyCode::Home);
        capture(&mut app, "home-settings", "~/bin/sing-box", width, height);
        press(&mut app, KeyCode::End);
        let image = capture(
            &mut app,
            "home-data",
            "~/.local/share/boxtui",
            width,
            height,
        );
        let footer = image.lines().last().unwrap();
        assert!(
            footer.contains("n Network") && !footer.contains("Enter Edit"),
            "{footer}"
        );
    }
    assert_eq!(app.config_path, config);
    assert_eq!(app.management.snapshot.data_dir, dir.display().to_string());
    if let Some(parent) = home.parent()
        && let Some(name) = home.file_name()
    {
        let sibling = parent.join(format!("{}-other", name.to_string_lossy()));
        assert_eq!(
            super::design::home_path(&sibling),
            sibling.display().to_string()
        );
    }
}

#[test]
fn settings_update_still_needs_explicit_confirmation() {
    let mut app = seeded_app();
    app.page = Page::Settings;
    for _ in 0..32 {
        if app.management.settings_hint() == Some(("Enter", "Update")) {
            break;
        }
        press(&mut app, KeyCode::Down);
    }
    let image = capture(&mut app, "settings-update", "Enter Update", 80, 24);
    assert!(image.contains("1.14.11 available"));
    assert!(!image.contains("Latest official release"));
    press(&mut app, KeyCode::Enter);
    assert!(matches!(
        app.confirm,
        Some((_, Action::Manage(management::Command::InstallUpdate)))
    ));
    press(&mut app, KeyCode::Esc);
    assert!(app.confirm.is_none());
    app.event(Event::Version("sing-box version 1.14.11".into()));
    let image = capture(&mut app, "settings-up-to-date", "Enter Check", 80, 24);
    assert!(!image.contains("1.14.11 available"));
}

#[test]
fn running_routes_and_controller_observations_have_distinct_lifetimes() {
    for (width, height) in [(80, 24), (120, 32), (160, 45)] {
        let mut app = seeded_app();
        app.page = Page::Rules;
        let config = serde_json::json!({"route":{
            "rules":[{"domain_suffix":"internal.example.test","outbound":"office"}],
            "rule_set":[{"type":"local","tag":"office-set"},{"type":"remote","tag":"remote-set","url":"https://user.invalid/hidden"}],
            "final":"office"
        }});
        app.event(Event::RunningSummary(
            crate::config::summary::RunningSummary::from_config(&config),
        ));
        let screen = capture(&mut app, "ordered-routes", "final → office", width, height);
        for label in [
            "Running config",
            "internal.example.test",
            "Rule Sets (2)",
            "Local",
            "Remote",
            "Controller · /rules (3)",
            "h/l Section",
        ] {
            assert!(screen.contains(label), "{screen}");
        }
        assert!(!screen.contains("user.invalid"));
        app.runtime_event(clash_api::Event::RulesUnavailable);
        let screen = capture(
            &mut app,
            "rules-unavailable",
            "/rules unavailable",
            width,
            height,
        );
        assert!(screen.contains("final → office") && !screen.contains("DomainSuffix"));
        app.set_privacy(true);
        assert!(
            !capture(&mut app, "private-routes", "Running config", width, height)
                .contains("internal.example.test")
        );
        app.event(Event::State(KernelState::Stopped));
        assert!(!capture(&mut app, "stopped-routes", "Stopped", width, height).contains("office"));
    }
}

#[test]
fn details_and_control_api_obey_privacy_in_all_layouts() {
    for (width, height) in [(80, 24), (120, 32), (160, 45)] {
        let mut app = seeded_app();
        app.page = Page::Connections;
        let list = capture(&mut app, "connection-keys", "Enter Detail", width, height);
        assert!(list.lines().last().unwrap().contains("D All"));
        press(&mut app, KeyCode::Enter);
        let detail = capture(
            &mut app,
            "connection-detail",
            "Connection details",
            width,
            height,
        );
        for label in [
            "Source",
            "Process",
            "Full chain",
            "Start time",
            "document.example.test",
        ] {
            assert!(detail.contains(label), "{detail}");
        }
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Repeat,
        );
        assert!(matches!(app.key(repeat), Action::Continue));
        assert!(app.runtime.connections.detail_open());
        app.set_privacy(true);
        assert!(
            !capture(
                &mut app,
                "private-detail",
                "Connection details",
                width,
                height
            )
            .contains("document.example.test")
        );
        press(&mut app, KeyCode::Esc);
        assert!(!app.runtime.connections.detail_open());
        app.set_privacy(false);
        app.page = Page::Settings;
        let endpoint = app.management.snapshot.controller.as_mut().unwrap();
        endpoint.authenticated = false;
        let settings = capture(&mut app, "api-loopback", "127.0.0.1:9090", width, height);
        assert!(settings.contains("Loopback only"));
        let endpoint = app.management.snapshot.controller.as_mut().unwrap();
        endpoint.address = "0.0.0.0:9090".into();
        endpoint.loopback = false;
        let settings = capture(&mut app, "api-external", "0.0.0.0:9090", width, height);
        assert!(settings.contains("No auth on non-loopback"));
        app.page = Page::Logs;
        let logs = capture(&mut app, "log-keys", "f Level", width, height);
        assert!(logs.contains("Enter Detail") && logs.contains("/ Search"));
    }
}

#[test]
fn details_keep_page_actions_and_search_inactive() {
    for page in [Page::Logs, Page::Connections] {
        let mut app = seeded_app();
        app.page = page;
        press(&mut app, KeyCode::Enter);
        for key in ['/', 'T', 'x', 'd', ':', '1'] {
            let action = app.key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
            assert!(matches!(action, Action::Continue));
            assert!(!app.searching() && app.menu.is_none() && app.confirm.is_none());
            assert!(app.page == page);
        }
        assert!(matches!(
            app.key(KeyEvent::new(KeyCode::F(8), KeyModifiers::NONE)),
            Action::Manage(management::Command::TogglePrivacy)
        ));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('/'));
        assert!(app.searching());
    }
}

#[test]
fn sensitive_settings_and_form_require_explicit_tun_confirmation() {
    for width in [80, 120, 160] {
        let mut app = seeded_app();
        app.page = Page::Settings;
        for _ in 0..4 {
            press(&mut app, KeyCode::Down);
        }
        for form in [false, true] {
            let key = if form {
                press(&mut app, KeyCode::Char('n'));
                let Some(super::manage::Modal::Form { input, .. }) = &mut app.management.modal
                else {
                    panic!("Missing network form")
                };
                let mut next = app.management.snapshot.network.clone();
                next.tun_auto_route = !next.tun_auto_route;
                next.allow_lan = true;
                input.text = toml::to_string_pretty(&next).unwrap();
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT)
            } else {
                KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)
            };
            assert!(matches!(app.key(key), Action::Continue));
            if crate::platform::remote_session() {
                assert!(matches!(app.menu, Some(super::menu::Menu::Tun(_))));
                press(&mut app, KeyCode::Esc);
            } else {
                assert!(app.explicit_confirm());
                let height = match width {
                    80 => 24,
                    120 => 32,
                    _ => 45,
                };
                let screen = capture(
                    &mut app,
                    "tun-setting-guard",
                    "Connections may drop",
                    width,
                    height,
                );
                assert!(screen.contains("Enter cancels"));
                if form {
                    assert!(screen.contains("LAN ON"), "{screen}");
                }
                assert!(matches!(
                    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                    Action::Continue
                ));
                assert!(app.confirm.is_none());
            }
        }
    }
}
