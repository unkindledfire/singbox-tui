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
    core::{Event, KernelState, LogStream, NoticeLevel},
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

fn seeded_app() -> App {
    let mut app = App::new("/data/boxtui/runtime/config.json".into());
    app.event(Event::Version("1.14.10".into()));
    app.event(Event::State(KernelState::Running {
        pid: 12345,
        since: Instant::now(),
        attached: true,
    }));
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
    app.management.event(management::Event::Snapshot(Snapshot {
        subscriptions: vec![
            SubscriptionSummary {
                name: "海外 Overseas".into(),
                enabled: true,
                nodes: 42,
                used: 28 * GIB,
                total: Some(100 * GIB),
                expire: Some(1_893_456_000),
                updated_at: Some(1_800_000_000),
                needs_validation: false,
            },
            SubscriptionSummary {
                name: "备用 Backup".into(),
                enabled: false,
                nodes: 3,
                used: 0,
                total: None,
                expire: None,
                updated_at: None,
                needs_validation: false,
            },
        ],
        profiles: vec![
            ProfileSummary {
                name: "日常 Daily".into(),
                active: true,
                raw: false,
            },
            ProfileSummary {
                name: "本地 Local".into(),
                active: false,
                raw: true,
            },
        ],
        active_profile: Some("日常 Daily".into()),
        has_config: true,
        data_dir: "/data/boxtui".into(),
        mixed_port: 2080,
        api_port: 9090,
        has_api_secret: true,
        delay_url: "https://probe.example.test/generate_204".into(),
        refresh_seconds: 3,
        kernel: "/usr/local/bin/sing-box".into(),
        local_nodes: 2,
        release: Some("1.14.11".into()),
        ..Snapshot::default()
    }));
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
    press(app, KeyCode::Char('a'));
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
        used: 0,
        total: None,
        expire: None,
        updated_at: Some(1_800_000_000),
        needs_validation: false,
    });
    app.management_event(management::Event::Snapshot(snapshot));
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
            Some('a') => assert!(app.management.modal.is_some()),
            Some('?') => assert!(app.help),
            None | Some('j') => {
                let action = app.key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
                let expected = if interaction.is_none() { 2 } else { 1 };
                assert!(
                    matches!(action, Action::Manage(management::Command::RefreshSubscription(index))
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
        let image = capture(&mut app, "filtered-disconnect", "D Filtered", width, height);
        assert!(image.lines().last().unwrap().contains("/ Search"));
        press(&mut app, KeyCode::Char('D'));
        capture(
            &mut app,
            "filtered-confirmation",
            "Disconnect 1 matching connection?",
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
    assert!(
        output.contains(expected),
        "{name} at {width}x{height} needs {expected:?}"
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
    for (width, height) in [(80, 24), (120, 36)] {
        let mut app = seeded_app();
        let render = |app: &mut App, name, expected| capture(app, name, expected, width, height);
        for (page, name, expected) in [
            (Page::Dashboard, "dashboard", "海外 Overseas"),
            (Page::Proxies, "proxies", "timeout"),
            (Page::Profiles, "profiles", "42 nodes"),
            (Page::Rules, "rules", "DomainSuffix"),
            (Page::Connections, "connections", "Destination"),
            (Page::Logs, "logs", "handshake expired"),
            (Page::Settings, "settings", "/data/boxtui"),
        ] {
            app.page = page;
            let image = render(&mut app, name, expected);
            if matches!(page, Page::Dashboard) {
                let quota = image
                    .lines()
                    .find(|line| line.contains("海外 Overseas"))
                    .unwrap();
                assert_eq!(quota.contains("72.0 GiB"), width == 120);
                assert!(image.contains("72.0 GiB") && image.contains("2030-01-01"));
                let network = image.lines().find(|line| line.contains("L LAN")).unwrap();
                let proxy = if cfg!(windows) {
                    "P System proxy"
                } else {
                    "P Shell proxy"
                };
                assert!(network.contains(&format!("L LAN  T TUN  {proxy}")));
                assert!(!network.contains("m Mode"));
            }
        }

        app.page = Page::Proxies;
        press(&mut app, KeyCode::Right);
        render(&mut app, "proxies-node-focus", "timeout");
        app.runtime_event(clash_api::Event::Busy(Some("Testing latency…")));
        let image = render(&mut app, "proxies-testing", "Testing latency…");
        assert!(image.lines().next().unwrap().contains("Testing latency…"));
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
        assert!(footer.contains("T Group"));
        for unavailable in ["Enter Select", "t Test", "s Sort"] {
            assert!(!footer.contains(unavailable), "{footer}");
        }
        assert_eq!(image.matches("Esc Clear filter").count(), 1);
        press(&mut app, KeyCode::Esc);
        let image = render(&mut app, "proxies-filter-cleared", "Enter Select");
        let footer = image.lines().last().unwrap();
        assert!(
            footer.contains("t Test") && footer.contains("T Group") && footer.contains("R Refresh")
        );

        app.page = Page::Connections;
        press(&mut app, KeyCode::Char('/'));
        for ch in "nothing matches".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        let image = render(&mut app, "connections-filter", "No matching connections");
        let footer = image.lines().last().unwrap();
        assert!(footer.contains("Esc Clear filter") && footer.contains("/ Search"));
        assert!(!footer.contains("Disconnect"));
        assert_eq!(image.matches("Esc Clear filter").count(), 1);
        press(&mut app, KeyCode::Char(' '));
        let image = render(&mut app, "connections-paused-filter", "Space Resume");
        assert!(image.lines().last().unwrap().contains("Esc Clear filter"));
        press(&mut app, KeyCode::Esc);
        let image = render(&mut app, "connections-filter-cleared", "x Disconnect");
        assert!(image.lines().last().unwrap().contains("Space Resume"));

        app.page = Page::Profiles;
        press(&mut app, KeyCode::Right);
        render(&mut app, "profiles-profile-focus", "日常 Daily");
        press(&mut app, KeyCode::Char('a'));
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
        render(&mut app, "help", "Refresh / Toggle subscription");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Char('?'));
        render(&mut app, "help-profile-focus", "Apply profile");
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
        assert_eq!(header.contains("Chain"), width == 120, "{header}");
        let first_connection = image.lines().nth(4).unwrap();
        assert!(first_connection.contains("1.0 MiB") && first_connection.contains("12.0 MiB"));
        press(&mut app, KeyCode::Char('X'));
        render(&mut app, "confirm", "Disconnect all active connections?");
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
        assert!(status.contains("PID 12345") && status.contains("Attached"));
        assert!(status.contains("Rule") && status.contains(":2080") && status.contains("…"));
        assert_eq!(status.contains("↑"), width == 120);
        if width == 120 {
            assert!(status.contains("↑ 56.0 KiB/s  ↓ 448.0 KiB/s"));
        }
        let mut quota_rows = image
            .lines()
            .skip_while(|row| !row.contains("Subscription quotas"))
            .skip(1);
        let quota_name = quota_rows.next().unwrap();
        let quota_details = quota_rows.next().unwrap();
        assert!(quota_name.contains("东京 Tokyo") && quota_name.contains('…'));
        assert!(quota_details.contains("72.0 GiB") && quota_details.contains("2030-01-01"));
        assert!(!image.contains("commands"));
        assert!(!status.contains("Stop/exit"));

        app.page = Page::Proxies;
        let image = render(&mut app, "long-proxies", "timeout");
        let first = image.lines().nth(3).unwrap();
        let second = image.lines().nth(4).unwrap();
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
                used: 0,
                total: Some(ordinal * GIB),
                expire: Some(1_893_456_000),
                updated_at: None,
                needs_validation: false,
            })
            .collect();
        let image = render(&mut app, "many-quotas", "Subscription quotas");
        for ordinal in 1..=visible_quotas {
            assert!(
                image.lines().any(|line| {
                    line.contains(&format!("{ordinal}.0 GiB")) && line.contains("2030-01-01")
                }),
                "{image}"
            );
        }

        let mut importer = seeded_app();
        submit_fixture_import(&mut importer);
        render(&mut importer, "import-progress", "Importing subscription");
        finish_fixture_import(&mut importer);
        let image = render(
            &mut importer,
            "import-complete",
            "Imported 测试 Lab · 7 nodes",
        );
        assert!(image.contains("→ then Enter to apply"));
        assert!(!image.contains("Importing subscription"));

        let mut empty = App::new("/data/boxtui/runtime/config.json".into());
        let image = render(&mut empty, "empty-dashboard", "Stopped");
        assert!(!image.contains(":0"));
        assert!(image.contains("Mixed port —"));
        empty.page = Page::Proxies;
        let image = render(&mut empty, "empty-proxies", "1 Dashboard · s Start");
        assert_eq!(image.matches("1 Dashboard · s Start").count(), 1);
        assert!(!image.lines().last().unwrap().contains("t Test"));
        assert!(!image.lines().last().unwrap().contains("T Group"));
        press(&mut empty, KeyCode::Right);
        let image = render(&mut empty, "empty-proxies-node-focus", "← Groups");
        assert!(!image.lines().last().unwrap().contains("Enter Select"));
        empty.page = Page::Profiles;
        let image = render(&mut empty, "empty-profiles", "a Import a subscription");
        assert!(image.contains("A Create a profile"));
        empty.page = Page::Connections;
        let image = render(&mut empty, "empty-connections", "1 Dashboard · s Start");
        assert!(!image.lines().last().unwrap().contains("Disconnect"));

        empty.event(Event::State(app.state));
        render(
            &mut empty,
            "connections-unavailable",
            "Clash API is unavailable",
        );
        empty.runtime_event(clash_api::Event::Reset { controller: true });
        render(
            &mut empty,
            "connections-loading",
            "Waiting for connections…",
        );
        empty.runtime_event(clash_api::Event::Connections(
            Connections::default(),
            Instant::now(),
        ));
        render(&mut empty, "connections-idle", "No active connections");
        empty.page = Page::Proxies;
        render(&mut empty, "proxies-loading", "Waiting for strategy");
        empty.runtime_event(clash_api::Event::Groups(Vec::new()));
        render(&mut empty, "proxies-no-groups", "No strategy groups");

        empty.page = Page::Dashboard;
        empty.event(Event::State(KernelState::Stopped));
        empty.event(Event::Version("1.14.10".into()));
        empty.management.snapshot.has_config = true;
        render(&mut empty, "dashboard-ready", "s Start sing-box");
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
        let image = render(&mut empty, "dashboard-update-complete", "s Start sing-box");
        assert!(!image.contains("Checking for updates…"));

        let mut busy = seeded_app();
        busy.event(Event::State(KernelState::Running {
            pid: 1_234_567,
            since: Instant::now(),
            attached: true,
        }));
        busy.runtime_event(clash_api::Event::Mode(Mode::Global));
        busy.management.snapshot.mixed_port = 65535;
        busy.management.snapshot.lan = true;
        busy.event(Event::CheckingConfig(true));
        let label = if width == 80 {
            "Checking config…"
        } else {
            "Checking configuration…"
        };
        let image = render(&mut busy, "busy-attached-check", label);
        let status = image.lines().next().unwrap();
        for detail in ["PID 1234567", "Attached", "Global", ":65535", "LAN", label] {
            assert!(status.contains(detail), "{status}");
        }
        busy.event(Event::CheckingConfig(false));
        busy.management_event(management::Event::Busy(Some("Fetching subscriptions…")));
        let label = if width == 80 {
            "Fetching subs…"
        } else {
            "Fetching subscriptions…"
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
