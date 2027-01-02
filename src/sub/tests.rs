use std::{io::Write, process::Command};

use base64::{Engine as _, engine::general_purpose};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

const ID: &str = "b5b24764-2076-4615-b8dd-688ba9fbe810";
const KEY: &str = "CQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn fixtures() -> Vec<String> {
    let vmess = general_purpose::STANDARD.encode(
        json!({
            "ps":"VMess WS","add":"127.0.0.1","port":"4444","id":ID,"aid":"0","scy":"auto",
            "net":"ws","path":"/ws?ed=1024","host":"gateway.example","tls":"tls","sni":"gateway.example","alpn":"http/1.1",
        }).to_string(),
    );
    let ss = general_purpose::URL_SAFE_NO_PAD.encode("aes-128-gcm:demo-fixture-pass");
    vec![
        format!("vless://{ID}@127.0.0.1:443?encryption=none&security=reality&pbk={KEY}&sid=0188&fp=chrome&flow=xtls-rprx-vision&sni=example.org#Reality"),
        format!("vmess://{vmess}"),
        "trojan://p%40ss@127.0.0.1:444?security=tls&type=grpc&serviceName=relay%2Fdemo&sni=gateway.example#Trojan".into(),
        format!("ss://{ss}@127.0.0.1:445/#SS"),
        "hysteria2://one%3Atwo@127.0.0.1:443,8443-8444?obfs=salamander&obfs-password=orange&sni=example.org#Hy2".into(),
        format!("tuic://{ID}:fixture-pass@[::1]:447?congestion_control=bbr&udp_relay_mode=quic&sni=example.org&alpn=h3#TUIC"),
    ]
}

#[test]
fn converts_base64_uri_list_with_current_protocol_fields() -> Result<()> {
    let fixtures = fixtures().join("\r\n");
    let base64 = general_purpose::STANDARD.encode(fixtures);
    let mut wrapped = String::new();
    for chunk in base64.as_bytes().chunks(48) {
        wrapped.push_str(std::str::from_utf8(chunk)?);
        wrapped.push('\n');
    }
    let nodes = format::parse(&wrapped)?;
    assert_eq!(nodes.len(), 6);
    assert_eq!(
        nodes[0],
        json!({
            "type":"vless","tag":"Reality","server":"127.0.0.1","server_port":443,"uuid":ID,
            "flow":"xtls-rprx-vision","tls":{
                "enabled":true,"server_name":"example.org","utls":{"enabled":true,"fingerprint":"chrome"},
                "reality":{"enabled":true,"public_key":KEY,"short_id":"0188"}
            }
        })
    );
    assert_eq!(nodes[1]["alter_id"], 0);
    assert_eq!(nodes[1]["tls"]["alpn"], json!(["http/1.1"]));
    assert_eq!(
        nodes[1]["transport"],
        json!({
            "type":"ws","path":"/ws","headers":{"Host":"gateway.example"},
            "max_early_data":1024,"early_data_header_name":"Sec-WebSocket-Protocol"
        })
    );
    assert_eq!(nodes[2]["password"], "p@ss");
    assert_eq!(nodes[2]["transport"]["service_name"], "relay/demo");
    assert_eq!(nodes[3]["method"], "aes-128-gcm");
    assert_eq!(nodes[3]["password"], "demo-fixture-pass");
    assert_eq!(nodes[4]["server_ports"], json!(["443:443", "8443:8444"]));
    assert_eq!(nodes[4]["password"], "one:two");
    assert_eq!(nodes[4]["obfs"]["password"], "orange");
    assert_eq!(nodes[5]["server"], "::1");
    assert_eq!(nodes[5]["congestion_control"], "bbr");
    assert_eq!(nodes[5]["tls"]["alpn"], json!(["h3"]));
    Ok(())
}

#[test]
fn imports_native_and_legacy_shares_without_echoing_sensitive_values() -> Result<()> {
    let native = format::parse(
        r#"{"outbounds":[{"type":"direct"},{"type":"direct","tag":"local","tcp_fast_open":true}]}"#,
    )?;
    assert_eq!(native[0]["tag"], "direct-1");
    assert_eq!(native[1]["tcp_fast_open"], true);
    let fallback = format::parse(r#"[{"type":"direct"},{"type":"direct","tag":"direct-1"}]"#)?;
    assert_eq!(fallback[0]["tag"], "direct-2");

    let encoded =
        general_purpose::STANDARD_NO_PAD.encode("aes-128-gcm:fixture-pass:[x]@127.0.0.1:443");
    let node = format::parse(&format!("ss://{encoded}#encoded%20name"))?.remove(0);
    assert_eq!(node["tag"], "encoded name");
    assert_eq!(node["password"], "fixture-pass:[x]");

    let error = format::parse("trojan://DO-NOT-PRINT@127.0.0.1:443?type=invalid").unwrap_err();
    assert!(!format!("{error:#}").contains("DO-NOT-PRINT"));
    Ok(())
}

#[test]
fn yaml_maps_reality_grpc_hopping_and_plugin_options() -> Result<()> {
    let input = format!(
        r#"
proxies:
  - name: vision
    type: vless
    server: 127.0.0.1
    port: 443
    uuid: {ID}
    flow: xtls-rprx-vision
    servername: gateway.example
    reality-opts:
      public-key: {KEY}
      short-id: "0188"
  - name: ws
    type: vmess
    server: 127.0.0.1
    port: "444"
    uuid: {ID}
    cipher: auto
    network: ws
    ws-opts:
      path: /relay
      headers:
        Host: gateway.example
  - name: grpc
    type: trojan
    server: 127.0.0.1
    port: 443
    password: demo-fixture-pass
    network: grpc
    grpc-opts:
      grpc-service-name: relay
  - name: ss
    type: ss
    server: 127.0.0.1
    port: 445
    password: demo-fixture-pass
    cipher: aes-128-gcm
    udp: false
    plugin: obfs
    plugin-opts:
      mode: http
      host: gateway.example
  - name: hy2
    type: hysteria2
    server: 127.0.0.1
    port: 446
    ports: 7800-7802
    hop-interval: 30
    up: 80 Mbps
    password: fixture-pass
    skip-cert-verify: false
  - name: tuic
    type: tuic
    server: 127.0.0.1
    port: 447
    uuid: {ID}
    password: fixture-pass
    alpn: [h3]
    reduce-rtt: true
"#
    );
    let nodes = format::parse(&input)?;
    assert_eq!(nodes[0]["tls"]["reality"]["public_key"], KEY);
    assert_eq!(nodes[0]["tls"]["utls"]["fingerprint"], "chrome");
    assert_eq!(nodes[1]["transport"]["headers"]["Host"], "gateway.example");
    assert_eq!(nodes[2]["transport"]["service_name"], "relay");
    assert_eq!(nodes[3]["plugin"], "obfs-local");
    assert_eq!(nodes[3]["network"], "tcp");
    assert_eq!(
        nodes[3]["plugin_opts"],
        "obfs-host=gateway.example;obfs=http"
    );
    assert_eq!(nodes[4]["server_ports"], json!(["7800:7802"]));
    assert_eq!(nodes[4]["hop_interval"], "30s");
    assert_eq!(nodes[4]["up_mbps"], 80);
    assert_eq!(nodes[5]["zero_rtt_handshake"], true);
    assert_eq!(nodes[5]["tls"]["alpn"], json!(["h3"]));
    Ok(())
}

#[test]
fn filters_and_prefixes_a_group_without_leaving_stale_references() -> Result<()> {
    let mut store = Store::default();
    store.upsert(None, Subscription {
        name: "work".into(), url:"https://example.org/list".into(), prefix:"work/".into(),
        include:Some("west|pool|trial".into()), exclude:Some("trial".into()),
        nodes: vec![
            json!({"type":"direct","tag":"west"}),
            json!({"type":"direct","tag":"trial"}),
            json!({"type":"selector","tag":"pool","outbounds":["west","trial"],"default":"trial"}),
        ],
        ..Subscription::default()
    })?;
    let nodes = store.active_outbounds(&["work".into()])?;
    assert_eq!(
        nodes,
        vec![
            json!({"type":"direct","tag":"work/west"}),
            json!({"type":"selector","tag":"work/pool","outbounds":["work/west"]}),
        ]
    );
    assert!(
        store
            .active_outbounds(&["different source".into()])?
            .is_empty()
    );
    store.subscriptions[0].enabled = false;
    assert!(store.active_outbounds(&[])?.is_empty());
    Ok(())
}

#[test]
fn persists_edits_import_and_removal_with_refresh_schedule() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("subscriptions.json");
    let mut store = Store::load(&path)?;
    let source = Subscription {
        name: "work".into(),
        url: "https://example.org/list".into(),
        refresh_minutes: Some(2),
        updated_at: Some(10),
        ..Subscription::default()
    };
    store.upsert(None, source)?;
    assert!(store.due(129).is_empty());
    assert_eq!(store.due(130), [0]);
    store.subscriptions[0].last_attempt = Some(130);
    assert!(store.due(131).is_empty());
    assert_eq!(store.import_local(r#"{"type":"direct","tag":"local"}"#)?, 1);
    let mut edit = store.subscriptions[0].clone();
    edit.url = "https://example.net/another-list".into();
    store.upsert(Some(0), edit)?;
    assert_eq!(store.due(131), [0]);
    store.save(&path)?;
    let mut store = Store::load(&path)?;
    assert_eq!(
        store.subscriptions[0].url,
        "https://example.net/another-list"
    );
    assert_eq!(
        store.active_outbounds(&[])?,
        [json!({"type":"direct","tag":"local"})]
    );
    store.remove(0)?;
    store.save(&path)?;
    assert!(Store::load(&path)?.subscriptions.is_empty());
    Ok(())
}

#[test]
fn imported_outbounds_avoid_occupied_tags_and_rewrite_references() -> Result<()> {
    let existing = Subscription {
        name: "Existing".into(),
        url: "https://example.org/existing".into(),
        prefix: "New: ".into(),
        nodes: vec![json!({"type":"direct","tag":"shared"})],
        ..Subscription::default()
    };
    let mut store = Store {
        subscriptions: vec![existing],
        local_nodes: vec![json!({"type":"direct","tag":"shared"})],
    };
    store.insert_imported(Subscription {
        name: "New".into(),
        url: "https://example.org/new".into(),
        nodes: vec![
            json!({"type":"direct","tag":"shared"}),
            json!({"type":"direct","tag":"direct"}),
            json!({"type":"selector","tag":"selection","outbounds":["shared","direct"],"default":"direct"}),
            json!({"type":"socks","tag":"node","detour":"shared"}),
        ],
        ..Subscription::default()
    })?;
    assert_eq!(store.subscriptions[1].prefix, "New (2): ");
    let nodes = store.active_outbounds(&[])?;
    assert_eq!(nodes[0]["tag"], "shared");
    assert_eq!(nodes[1]["tag"], "New: shared");
    assert_eq!(nodes[2]["tag"], "New (2): shared");
    assert_eq!(nodes[3]["tag"], "New (2): direct");
    assert_eq!(
        nodes[4]["outbounds"],
        json!(["New (2): shared", "New (2): direct"])
    );
    assert_eq!(nodes[4]["default"], "New (2): direct");
    assert_eq!(nodes[5]["detour"], "New (2): shared");
    Ok(())
}

#[test]
fn usage_header_handles_extensions_overflow_and_unlimited_values() {
    assert_eq!(
        Usage::parse("upload=11; download=29; total=100; expire=1700000000; extra=2"),
        Some(Usage {
            upload: Some(11),
            download: Some(29),
            total: Some(100),
            expire: Some(1700000000)
        }),
    );
    assert_eq!(
        Usage::parse("Total=0; expire=0; upload=18446744073709551616"),
        Some(Usage {
            expire: Some(0),
            ..Usage::default()
        }),
    );
    assert_eq!(Usage::parse("x=100; broken; total=unknown"), None);
}

#[test]
fn outbound_counts_separate_roles_and_honor_filters() {
    let source = Subscription {
        exclude: Some("^exclude".into()),
        prefix: "Lab ".into(),
        nodes: vec![
            json!({"type":"trojan","tag":"Proxy"}),
            json!({"type":"vless","tag":"exclude me"}),
            json!({"type":"selector","tag":"Strategy","outbounds":["Proxy"]}),
            json!({"type":"direct","tag":"Local"}),
            json!({"type":"custom","tag":"Custom"}),
        ],
        ..Subscription::default()
    };
    assert_eq!(
        source.outbound_counts().unwrap(),
        OutboundCounts {
            proxies: 1,
            groups: 1,
            builtins: 1,
            unknown: 1
        }
    );
    let outbounds = source.outbounds().unwrap();
    assert_eq!(outbounds[1]["outbounds"], json!(["Lab Proxy"]));
}

#[tokio::test]
async fn refresh_passes_custom_agent_through_explicit_proxy_and_keeps_cache_on_failure()
-> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        for success in [true, false] {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            loop {
                let mut buf = [0; 2048];
                let bytes = socket.read(&mut buf).await?;
                if bytes == 0 {
                    anyhow::bail!("unexpected request end");
                }
                request.extend_from_slice(&buf[..bytes]);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8(request)?.to_ascii_lowercase();
            assert!(
                head.starts_with(
                    "get http://proxy-fixture.test/sub?fixture-pass=hidden http/1.1\r\n"
                )
            );
            assert!(head.contains("\r\nuser-agent: boxtui-test-agent\r\n"));
            if success {
                let body = r#"[{"type":"direct","tag":"downloaded"}]"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nSubscription-UserInfo: upload=2; download=3; total=9\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await?;
                socket.write_all(body.as_bytes()).await?;
            } else {
                socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
            }
        }
        Ok::<_, anyhow::Error>(())
    });
    let mut store = Store::default();
    store.upsert(
        None,
        Subscription {
            name: "fixture".into(),
            url: "http://proxy-fixture.test/sub?fixture-pass=hidden".into(),
            proxy: Some(format!("http://{address}")),
            user_agent: Some("boxtui-test-agent".into()),
            ..Subscription::default()
        },
    )?;
    store
        .refresh(0, Some("http://unused.test:1"), async {
            panic!("explicit proxy must bypass the fallback chain")
        })
        .await?;
    let source = &store.subscriptions[0];
    assert_eq!(source.nodes[0]["tag"], "downloaded");
    assert_eq!(source.usage.and_then(|usage| usage.total), Some(9));
    assert!(source.updated_at.is_some());
    let error = store
        .refresh(0, Some("http://unused.test:1"), async {
            panic!("explicit proxy must bypass the fallback chain")
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("500"));
    assert!(!format!("{error:#}").contains("fixture-pass=hidden"));
    assert_eq!(store.subscriptions[0].nodes[0]["tag"], "downloaded");
    server.await??;
    Ok(())
}

#[tokio::test]
async fn fallback_walks_bootstrap_managed_mixed_and_direct_in_order() -> Result<()> {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let bootstrap = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = TcpListener::bind("127.0.0.1:0").await?;
    let direct = TcpListener::bind("127.0.0.1:0").await?;
    let bootstrap_proxy = format!("http://{}", bootstrap.local_addr()?);
    let mixed_address = mixed.local_addr()?;
    let url = format!("http://{}/subscription", direct.local_addr()?);
    let response_nodes = r#"[{"type":"direct","tag":"downloaded-direct"}]"#;
    let fixture = tokio::spawn(async move {
        for (server, expects_proxy, status, body) in [
            (bootstrap, true, "200 OK", "{}"),
            (mixed, true, "502 Bad Gateway", ""),
            (direct, false, "200 OK", response_nodes),
        ] {
            let (mut socket, _) = server.accept().await?;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut chunk = [0; 1024];
                let read = socket.read(&mut chunk).await?;
                anyhow::ensure!(read > 0, "incomplete fixture request");
                head.extend_from_slice(&chunk[..read]);
            }
            let expected: &[u8] = if expects_proxy {
                b"GET http://"
            } else {
                b"GET /subscription "
            };
            assert!(head.starts_with(expected));
            socket.write_all(format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await?;
        }
        Ok::<_, anyhow::Error>(())
    });

    let mut store = Store::default();
    store.upsert(
        None,
        Subscription {
            name: "fallback".into(),
            url,
            ..Default::default()
        },
    )?;
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        store.refresh(
            0,
            Some(&bootstrap_proxy),
            std::future::ready(Some(mixed_address)),
        ),
    )
    .await??;
    assert_eq!(store.subscriptions[0].nodes[0]["tag"], "downloaded-direct");
    fixture.await??;
    Ok(())
}

#[test]
fn subscriptions_awaiting_validation_are_readable_but_excluded_from_profiles() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("subscriptions.json");
    let mut old: Store = serde_json::from_value(json!({
        "subscriptions": [{
            "name": "old",
            "url": "https://old.test/list",
            "nodes": [{"type":"direct","tag":"old"}]
        }]
    }))?;
    assert!(!old.subscriptions[0].needs_validation);
    old.upsert(
        None,
        Subscription {
            name: "pending".into(),
            url: "https://pending.test/list".into(),
            needs_validation: true,
            nodes: vec![json!({"type":"direct","tag":"pending"})],
            ..Default::default()
        },
    )?;
    old.save(&path)?;
    let mut loaded = Store::load(&path)?;
    assert!(loaded.subscriptions[1].needs_validation);
    assert_eq!(
        loaded
            .active_outbounds(&[])?
            .iter()
            .map(|node| &node["tag"])
            .collect::<Vec<_>>(),
        vec!["old"]
    );
    let dns = json!({"servers":[{"type":"local","tag":"custom-dns"}], "final":"custom-dns"});
    let probe = loaded.probe_config(1, directory.path(), dns.clone(), Some(json!("custom-dns")))?;
    let probe: serde_json::Value = serde_json::from_slice(&probe.bytes)?;
    assert_eq!(probe["outbounds"][0]["tag"], "pending");
    assert_eq!(probe["dns"], dns);
    assert_eq!(probe["route"]["default_domain_resolver"], "custom-dns");
    loaded.subscriptions[1].needs_validation = false;
    assert_eq!(
        loaded.active_outbounds(&["pending".into()])?[0]["tag"],
        "pending"
    );
    Ok(())
}

#[test]
fn probe_checks_unfiltered_nodes_and_references() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = Store::default();
    store.upsert(
        None,
        Subscription {
            name: "candidate".into(),
            url: "https://candidate.test/list".into(),
            exclude: Some("bad".into()),
            nodes: vec![
                json!({"type":"direct","tag":"valid"}),
                json!({"type":"direct","tag":"bad","detour":"missing"}),
            ],
            ..Default::default()
        },
    )?;
    let error = store
        .probe_config(0, directory.path(), json!({}), None)
        .err()
        .expect("probe checks excluded nodes");
    assert!(error.to_string().contains("missing tag"));
    assert_eq!(store.active_outbounds(&[])?.len(), 1);
    Ok(())
}

#[test]
#[ignore = "set BOXTUI_TEST_SING_BOX to an official sing-box executable and run with --ignored"]
fn converted_protocols_pass_actual_kernel_check() -> Result<()> {
    let binary = std::env::var_os("BOXTUI_TEST_SING_BOX").context("set BOXTUI_TEST_SING_BOX")?;
    let mut nodes = format::parse(&fixtures().join("\n"))?;
    nodes[0]["server"] = json!("node.fixture.test");
    nodes[0]["domain_resolver"] = json!("custom-dns");
    let store = Store {
        subscriptions: vec![Subscription {
            nodes,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut config = NamedTempFile::new()?;
    let probe = store.probe_config(
        0,
        config.path().parent().context("fixture path parent")?,
        json!({"servers":[{"type":"local","tag":"custom-dns"}],"final":"custom-dns"}),
        Some(json!("custom-dns")),
    )?;
    config.write_all(&probe.bytes)?;
    config.flush()?;
    let result = Command::new(binary)
        .arg("check")
        .arg("-c")
        .arg(config.path())
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}
