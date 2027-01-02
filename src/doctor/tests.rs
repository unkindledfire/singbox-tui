use std::{
    cell::Cell,
    net::{IpAddr, SocketAddr},
};

use serde_json::json;

use super::*;
use crate::config::{Cli, CliCommand};
use clap::Parser;

#[test]
fn external_runtime_reports_authorization_and_service_commands() {
    let mut report = Report::default();
    report_ownership(
        &mut report,
        RuntimeOwnership::ExternalService { main_pid: Some(42) },
    );
    let text = report.to_string();
    assert!(text.contains("External Service · boxtui-core.service · PID 42 · F4 service controls"));
    assert!(text.contains("systemctl status boxtui-core.service"));
    assert!(text.contains("journalctl -u boxtui-core.service"));
    assert!(!text.contains("start the core with s"));
}

#[test]
fn conflicting_runtime_reports_both_owners() {
    let mut report = Report::default();
    report_ownership(
        &mut report,
        RuntimeOwnership::Conflict {
            managed_pid: Some(32),
            service_pid: Some(42),
        },
    );
    let text = report.to_string();
    assert!(text.contains("managed PID 32 and boxtui-core.service · PID 42"));
    assert!(text.contains("lifecycle controls unavailable"));
}

#[derive(Default)]
struct Mock {
    system: Cell<Option<System>>,
    api: Cell<Option<ApiHealth>>,
    requests: Cell<usize>,
}

impl Probe for Mock {
    async fn system(&self, _: Option<u32>, _: bool, _: &mut Report) -> System {
        self.system.take().unwrap_or_default()
    }

    async fn api(&self, address: SocketAddr, secret: &str) -> ApiHealth {
        assert_eq!(address, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(secret, "private-secret");
        self.requests.set(self.requests.get() + 1);
        self.api.take().unwrap_or(ApiHealth::Online)
    }
}

fn sample() -> NetworkConfig {
    NetworkConfig::from_json(&json!({
        "inbounds":[
            {"type":"mixed","listen":"127.0.0.1","listen_port":2080},
            {"type":"tun","interface_name":"sb-tun","address":["172.17.2.1/30","fd00::1/126"]},
        ],
        "experimental":{"clash_api":{"external_controller":"0.0.0.0:9090","secret":"private-secret"}}
    }))
}

async fn report_for(mock: &Mock, session: Session, config: &NetworkConfig) -> String {
    let mut report = Report::default();
    evaluate(mock, session, config, &mut report).await;
    report.to_string()
}

fn listeners(managed: Option<bool>, api_port: u16) -> Vec<Listener> {
    vec![
        Listener {
            address: ([127, 0, 0, 1], api_port).into(),
            managed,
        },
        Listener {
            address: "0.0.0.0:2080".parse().unwrap(),
            managed,
        },
    ]
}

#[test]
fn doctor_cli_preserves_options_and_does_not_create_or_update_settings() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("missing");
    let cli = Cli::try_parse_from([
        "boxtui",
        "--data-dir",
        data.to_str().unwrap(),
        "doctor",
        "--config",
        "custom.jsonc",
    ])
    .unwrap();
    assert!(matches!(cli.command, Some(CliCommand::Doctor)));
    let settings = config::inspect(cli).unwrap();
    assert!(settings.explicit_config);
    assert!(settings.config_path.ends_with("custom.jsonc"));
    assert!(!data.exists());

    fs::create_dir(&data).unwrap();
    let file = data.join("settings.toml");
    let original = b"# preserved\n[preferences]\nmixed_port = 2081\n";
    fs::write(&file, original).unwrap();
    let cli = Cli::try_parse_from([
        "boxtui",
        "doctor",
        "--data-dir",
        data.to_str().unwrap(),
        "--sing-box",
        "another-sing-box",
    ])
    .unwrap();
    assert!(
        config::inspect(cli)
            .unwrap()
            .sing_box
            .unwrap()
            .ends_with("another-sing-box")
    );
    assert_eq!(fs::read(file).unwrap(), original);
    assert!(!data.join("runtime").exists());
}

#[test]
fn overlap_handles_host_bits_and_both_families() {
    let prefix = |value: &str| value.parse::<Prefix>().unwrap();
    assert!(prefix("172.17.10.1/30").overlaps(prefix("172.17.0.1/16")));
    assert!(!prefix("172.18.10.1/30").overlaps(prefix("172.17.0.1/16")));
    assert!(!prefix("0.0.0.0/0").overlaps(prefix("::/0")));
    assert!(prefix("fd00::/0").overlaps(prefix("::1/128")));
    assert!(prefix("fd00::1/126").overlaps(prefix("fd00::3/128")));
    assert!(!prefix("fd00::1/126").overlaps(prefix("fd00::4/128")));
    assert!("fd00::/129".parse::<Prefix>().is_err());
}

#[tokio::test]
async fn diagnostics_detect_ipv6_and_foreign_cidr_but_exclude_active_tun() {
    let config = sample();
    let current = config.tun[0].prefixes[0];
    let mock = Mock {
        system: Cell::new(Some(System {
            interfaces: Some(vec![
                NetworkInterface {
                    name: "sb-tun".into(),
                    prefix: current,
                    tun: true,
                    ipv6_disabled: Some(true),
                },
                NetworkInterface {
                    name: "docker0".into(),
                    prefix: "172.17.0.1/16".parse().unwrap(),
                    tun: false,
                    ipv6_disabled: None,
                },
            ]),
            listeners: Some(listeners(Some(true), 9090)),
            ..System::default()
        })),
        ..Mock::default()
    };
    let report = report_for(&mock, Session::Running(100), &config).await;
    assert!(report.contains("1 overlaps"));
    assert!(report.contains("198.18.0.1/30"));
    assert!(report.contains("IPv6 is disabled"));
    assert!(report.contains("2080 belongs to managed sing-box"));
    assert!(report.contains("Authenticated /version"));
    assert_eq!(mock.requests.get(), 1);
}

#[tokio::test]
async fn api_probe_distinguishes_stopped_mismatch_environment_and_authentication() {
    let config = sample();
    let mock = Mock::default();
    for (session, managed, port, detail) in [
        (
            Session::Stopped,
            Some(false),
            9090,
            "No managed kernel is running",
        ),
        (
            Session::Running(42),
            Some(true),
            9990,
            "port or listener owner does not match",
        ),
        (Session::Running(42), None, 9090, "ownership unavailable"),
        (
            Session::Unverified,
            Some(false),
            9090,
            "identity could not be verified",
        ),
    ] {
        mock.system.set(Some(System {
            listeners: Some(listeners(managed, port)),
            proxy_env: true,
            ..System::default()
        }));
        let report = report_for(&mock, session, &config).await;
        assert!(report.contains(detail), "{report}");
        assert!(report.contains("boxtui uses direct Clash API requests"));
        assert!(!report.contains("private-secret"));
        assert_eq!(mock.requests.get(), 0);
    }
    for (health, detail) in [
        (ApiHealth::Authentication, "rejected authentication"),
        (ApiHealth::Timeout, "before timeout"),
        (ApiHealth::Refused, "refused the connection"),
        (ApiHealth::Unexpected, "compatible /version response"),
    ] {
        mock.api.set(Some(health));
        mock.system.set(Some(System {
            listeners: Some(listeners(Some(true), 9090)),
            ..System::default()
        }));
        let report = report_for(&mock, Session::Running(42), &config).await;
        assert!(report.contains(detail), "{report}");
        assert!(!report.contains("private-secret"));
    }
    assert_eq!(mock.requests.get(), 4);
}

#[tokio::test]
async fn api_probe_never_sends_credentials_to_an_ambiguous_listener() {
    let mock = Mock {
        system: Cell::new(Some(System {
            listeners: Some(vec![
                Listener {
                    address: "0.0.0.0:9090".parse().unwrap(),
                    managed: Some(true),
                },
                Listener {
                    address: "127.0.0.1:9090".parse().unwrap(),
                    managed: Some(false),
                },
            ]),
            ..System::default()
        })),
        ..Mock::default()
    };
    let report = report_for(&mock, Session::Running(42), &sample()).await;
    assert!(!report.contains("Authenticated /version"));
    assert_eq!(mock.requests.get(), 0);
}

#[tokio::test]
async fn version_probe_sends_authenticated_get_and_validates_response_shape() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
            assert!(request.len() < 4096);
        }
        let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /version http/1.1\r\n"));
        assert!(request.contains("\r\nauthorization: bearer fixture-secret\r\n"));
        let payload = r#"{"version":"1.14.10"}"#;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    assert!(probe::api(address, "fixture-secret").await == ApiHealth::Online);
    server.await.unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn proc_listener_parser_decodes_address_state_port_and_owner() {
    let row = |address: &str, state: &str, inode| {
        format!(
            "  1: {address} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000 1000 0 {inode} 2 ffffff"
        )
    };
    let ipv4 = if cfg!(target_endian = "little") {
        "0100007F"
    } else {
        "7F000001"
    };
    let ipv6 = if cfg!(target_endian = "little") {
        "00000000000000000000000001000000"
    } else {
        "00000000000000000000000000000001"
    };
    let text = format!(
        "header\n{}\n{}",
        row(&format!("{ipv4}:2382"), "0A", 123),
        row(&format!("{ipv4}:1234"), "01", 5)
    );
    let owned = std::collections::BTreeSet::from([123]);
    let sockets: Vec<_> = linux::parse_listeners(&text, Some(&owned), true).collect();
    assert_eq!(sockets.len(), 1);
    assert_eq!(sockets[0].address, "127.0.0.1:9090".parse().unwrap());
    assert_eq!(sockets[0].managed, Some(true));
    let text = format!("header\n{}", row(&format!("{ipv6}:0820"), "0A", 321));
    let listener = linux::parse_listeners(&text, None, true).next().unwrap();
    assert_eq!(
        listener.address.ip(),
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    );
    assert_eq!(listener.address.port(), 2080);
    assert_eq!(listener.managed, None);
}

#[cfg(target_os = "linux")]
#[test]
fn nftables_distinguishes_packet_capture_from_normal_nat() {
    let rules = json!({"nftables":[
        {"chain":{"family":"inet","table":"managed-fixture","name":"input","hook":"prerouting"}},
        {"rule":{"family":"inet","table":"managed-fixture","chain":"input","expr":[{"redirect":{"port":8080}}]}},
        {"rule":{"family":"inet","table":"sing-box","chain":"core","expr":[{"tproxy":{"port":2080}}]}},
        {"rule":{"family":"ip","table":"container-nat","chain":"forward","expr":[{"dnat":{"port":8080}}]}}
    ]});
    assert_eq!(linux::suspicious_rules(&rules, false), 2);
    assert_eq!(linux::suspicious_rules(&rules, true), 1);
}
