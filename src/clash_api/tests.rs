use futures_util::SinkExt;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{accept_hdr_async, tungstenite::Message};

use super::*;

fn endpoint(listener: &TcpListener) -> Endpoint {
    Endpoint::from_config(&json!({
        "experimental": {
            "clash_api": {
                "external_controller": listener.local_addr().unwrap().to_string(),
                "secret": "testing",
            }
        }
    }))
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn controller_http_sends_auth_escaped_paths_queries_and_json_methods() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(endpoint(&listener)).unwrap();
    let server = tokio::spawn(async move {
        for (path, body, result) in [
            (
                "GET /proxies HTTP/1.1",
                "",
                r#"{"proxies":{"pick":{"type":"Selector","all":["a/b? ☃"],"now":"a/b? ☃"},"a/b? ☃":{"type":"Direct"}}}"#,
            ),
            ("PUT /proxies/pick HTTP/1.1", r#"{"name":"a/b? ☃"}"#, ""),
            ("PATCH /configs HTTP/1.1", r#"{"mode":"direct"}"#, ""),
            ("GET /configs HTTP/1.1", "", r#"{"mode":"Direct"}"#),
            (
                "GET /proxies/a%2Fb%3F%20%E2%98%83/delay?url=https%3A%2F%2Fexample.com%2Fping%3Fx%3D1&timeout=5000 HTTP/1.1",
                "",
                r#"{"delay":23}"#,
            ),
            ("DELETE /connections/abc HTTP/1.1", "", ""),
            ("DELETE /connections HTTP/1.1", "", ""),
            (
                "GET /rules HTTP/1.1",
                "",
                r#"{"rules":[{"type":"DomainSuffix","payload":"example.com","proxy":"direct"}]}"#,
            ),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), path);
            let mut length = 0;
            let mut authorized = false;
            loop {
                line.clear();
                socket.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.trim_end().split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                    if name.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == "Bearer testing";
                    }
                }
            }
            assert!(authorized);
            let mut bytes = vec![0; length];
            socket.read_exact(&mut bytes).await.unwrap();
            assert_eq!(std::str::from_utf8(&bytes).unwrap(), body);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{result}",
                result.len()
            );
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });

    time::timeout(Duration::from_secs(3), async {
        let groups = client.groups().await.unwrap();
        assert_eq!(groups[0].nodes[0].kind, "Direct");
        client.select("pick", "a/b? ☃").await.unwrap();
        assert_eq!(client.set_mode(Mode::Direct).await.unwrap(), Mode::Direct);
        assert_eq!(
            client
                .delay("a/b? ☃", "https://example.com/ping?x=1")
                .await
                .unwrap(),
            23
        );
        client.disconnect(Some("abc")).await.unwrap();
        client.disconnect(None).await.unwrap();
        let rules = client.rules().await.unwrap();
        assert_eq!(rules[0].payload, "example.com");
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn websocket_reconnects_and_authenticates_both_sessions() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(endpoint(&listener)).unwrap();
    let server = tokio::spawn(async move {
        for upload in [1, 2] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(
                socket,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request, response| {
                    assert_eq!(request.uri().path(), "/traffic");
                    assert!(request.uri().query().is_none());
                    assert_eq!(request.headers()["authorization"], "Bearer testing");
                    Ok(response)
                },
            )
            .await
            .unwrap();
            socket.send(Message::Text("invalid".into())).await.unwrap();
            socket
                .send(Message::Text(
                    format!(r#"{{"up":{upload},"down":5}}"#).into(),
                ))
                .await
                .unwrap();
            socket.close(None).await.unwrap();
        }
    });

    let (send, mut receive) = mpsc::channel(8);
    let (feeds, _) = watch::channel([Health::Connecting; FEED_COUNT]);
    let worker = client.watch(
        Feed::Traffic,
        Duration::from_secs(3),
        Event::Traffic,
        &send,
        &feeds,
    );
    let check = async {
        for upload in [1, 2] {
            let event = receive.recv().await.unwrap();
            assert!(matches!(event, Event::Traffic(Traffic { up, down: 5 }) if up == upload));
        }
        server.await.unwrap();
    };

    time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            () = worker => panic!("traffic stream ended before reconnecting"),
            () = check => {},
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn log_flood_leaves_space_for_control_and_redacts_known_secret() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(endpoint(&listener)).unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        for _ in 0..128 {
            socket
                .send(Message::Text(
                    r#"{"type":"debug","payload":"testing"}"#.into(),
                ))
                .await
                .unwrap();
        }
        socket.close(None).await.unwrap();
    });
    let (events, mut stream) = mpsc::channel(8);
    let (feeds, mut health) = watch::channel([Health::Connecting; FEED_COUNT]);
    let feed_task = client.watch(
        Feed::Logs,
        Duration::from_secs(3),
        Event::Log,
        &events,
        &feeds,
    );
    let check = async {
        health
            .wait_for(|states| states[Feed::Logs as usize] == Health::Reconnecting)
            .await
            .unwrap();
        assert!(events.capacity() > 0);
        events
            .try_send(Event::Health(Health::Reconnecting))
            .unwrap();
        assert!(matches!(
            stream.recv().await.unwrap(),
            Event::LogHealth(Health::Online)
        ));
        let mut logs = 0;
        let mut feed_stopped = false;
        loop {
            match stream.recv().await.unwrap() {
                Event::Log(line) => {
                    assert!(!feed_stopped);
                    assert_eq!(line.payload, "…");
                    logs += 1;
                }
                Event::LogHealth(Health::Reconnecting) => feed_stopped = true,
                Event::Health(Health::Reconnecting) => break,
                _ => panic!("unexpected event"),
            }
        }
        assert!(feed_stopped);
        assert!(logs > 0 && logs < 8);
        server.await.unwrap();
    };
    time::timeout(Duration::from_secs(3), async {
        tokio::select! {
            () = feed_task => panic!("log stream ended"),
            () = check => {}
        }
    })
    .await
    .unwrap();
}

#[derive(Clone, Copy)]
enum MockPhase {
    Online(u64),
    Slow(u64),
    Unavailable,
    Unauthorized,
}

struct MockController {
    endpoint: Endpoint,
    phase: watch::Sender<MockPhase>,
    requests: mpsc::UnboundedReceiver<String>,
    worker: tokio::task::JoinHandle<()>,
}

impl MockController {
    async fn start(initial: MockPhase) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = endpoint(&listener);
        let (phase, read_phase) = watch::channel(initial);
        let (requests, read_requests) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            let mut sockets = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        sockets.spawn(mock_request(socket, read_phase.clone(), requests.clone()));
                    }
                    joined = sockets.join_next(), if !sockets.is_empty() => {
                        joined.unwrap().unwrap();
                    }
                }
            }
        });
        Self {
            endpoint,
            phase,
            requests: read_requests,
            worker,
        }
    }
}

impl Drop for MockController {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

async fn mock_request(
    socket: TcpStream,
    mut phase: watch::Receiver<MockPhase>,
    requests: mpsc::UnboundedSender<String>,
) {
    let mut bytes = [0_u8; 1024];
    let request = loop {
        let length = socket.peek(&mut bytes).await.unwrap();
        if length == 0 {
            return;
        }
        let header = std::str::from_utf8(&bytes[..length]).unwrap();
        if let Some((line, _)) = header.split_once("\r\n") {
            break line.to_owned();
        }
        time::sleep(Duration::from_millis(1)).await;
    };
    let _ = requests.send(request.clone());
    let route = request.split_whitespace().nth(1).unwrap();
    let path = route.split('?').next().unwrap();
    let current = *phase.borrow_and_update();
    let sample = match current {
        MockPhase::Online(sample) | MockPhase::Slow(sample) => sample,
        MockPhase::Unavailable => {
            reply(socket, "503 Service Unavailable", "").await;
            return;
        }
        MockPhase::Unauthorized => {
            reply(socket, "401 Unauthorized", "").await;
            return;
        }
    };
    let payload = match path {
        "/connections" if route.contains('?') => Some(json!({ "uploadTotal": sample })),
        "/logs" => Some(json!({ "type": "info", "payload": format!("log {sample}") })),
        "/traffic" => Some(json!({ "up": sample, "down": 0 })),
        _ => None,
    };
    if let Some(payload) = payload {
        if let Ok(mut socket) = tokio_tungstenite::accept_async(socket).await {
            let _ = socket.send(Message::Text(payload.to_string().into())).await;
            tokio::select! {
                _ = phase.changed() => {},
                _ = socket.next() => {},
            }
        }
        return;
    }
    match path {
        "/memory" => reply(socket, "404 Not Found", "").await,
        "/proxies" => {
            if matches!(current, MockPhase::Slow(_)) {
                let _ = phase.changed().await;
            }
            let body = format!(r#"{{"proxies":{{"group-{sample}":{{"type":"Selector"}}}}}}"#);
            reply(socket, "200 OK", &body).await;
        }
        "/rules" => reply(socket, "200 OK", r#"{"rules":[]}"#).await,
        "/configs" => reply(socket, "200 OK", r#"{"mode":"rule"}"#).await,
        "/connections/test-id" => reply(socket, "204 No Content", "").await,
        "/proxies/fast/delay" => reply(socket, "200 OK", r#"{"delay":17}"#).await,
        "/proxies/timeout/delay" => {
            if matches!(current, MockPhase::Online(1)) {
                let _ = phase.changed().await;
            }
            reply(socket, "504 Gateway Timeout", "").await;
        }
        _ => reply(socket, "404 Not Found", "").await,
    }
}

async fn reply(socket: TcpStream, status: &str, body: &str) {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    while let Ok(length) = socket.read_line(&mut line).await {
        if length == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        line.clear();
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.get_mut().write_all(response.as_bytes()).await;
}

async fn wait_event(events: &mut mpsc::Receiver<Event>, mut accept: impl FnMut(Event) -> bool) {
    time::timeout(Duration::from_secs(5), async {
        while !accept(events.recv().await.expect("runtime event channel closed")) {}
    })
    .await
    .expect("mock runtime event timed out");
}

async fn wait_online(events: &mut mpsc::Receiver<Event>, sample: u64) {
    let (mut health, mut traffic, mut connections, mut log, mut groups) =
        (false, false, false, false, false);
    let log_message = format!("log {sample}");
    let group_name = format!("group-{sample}");
    wait_event(events, |event| {
        match event {
            Event::Health(Health::Online) => health = true,
            Event::Traffic(value) if value.up == sample => traffic = true,
            Event::Connections(value, _) if value.upload_total == sample => connections = true,
            Event::Log(value) if value.payload == log_message => log = true,
            Event::Groups(value) if value.first().is_some_and(|group| group.name == group_name) => {
                groups = true;
            }
            _ => {}
        }
        health && traffic && connections && log && groups
    })
    .await;
}

#[tokio::test]
async fn health_and_subscriptions_recover_from_outages_and_auth_failures() {
    let mock = MockController::start(MockPhase::Online(1)).await;
    let (_commands, command_rx) = mpsc::channel(8);
    let (lifecycle, lifecycle_rx) = mpsc::channel(8);
    let (events, mut stream) = mpsc::channel(32);
    let worker = tokio::spawn(run(
        command_rx,
        lifecycle_rx,
        events,
        Options {
            refresh: Duration::from_millis(250),
            ..Options::default()
        },
    ));
    lifecycle.send(Some(mock.endpoint.clone())).await.unwrap();
    wait_online(&mut stream, 1).await;
    mock.endpoint.readiness().await.unwrap();

    mock.phase.send(MockPhase::Unavailable).unwrap();
    wait_event(&mut stream, |event| {
        matches!(event, Event::Health(Health::Reconnecting))
    })
    .await;
    mock.phase.send(MockPhase::Unauthorized).unwrap();
    wait_event(&mut stream, |event| {
        matches!(event, Event::Health(Health::Unauthorized))
    })
    .await;
    let error = mock.endpoint.readiness().await.unwrap_err();
    assert_eq!(client::failure_health(&error), Health::Unauthorized);
    mock.phase.send(MockPhase::Online(2)).unwrap();
    wait_online(&mut stream, 2).await;

    drop(lifecycle);
    worker.await.unwrap().unwrap();
}

#[tokio::test]
async fn blocked_refresh_can_be_cancelled_by_commands_and_endpoint_changes() {
    let mut slow = MockController::start(MockPhase::Slow(1)).await;
    let fresh = MockController::start(MockPhase::Online(2)).await;
    let (commands, command_rx) = mpsc::channel(8);
    let (lifecycle, lifecycle_rx) = mpsc::channel(8);
    let (events, mut stream) = mpsc::channel(32);
    let worker = tokio::spawn(run(command_rx, lifecycle_rx, events, Options::default()));
    lifecycle.send(Some(slow.endpoint.clone())).await.unwrap();
    wait_event(&mut stream, |event| {
        matches!(event, Event::Reset { controller: true })
    })
    .await;
    wait_request(&mut slow.requests, "GET /proxies HTTP/1.1").await;

    commands
        .send(Command::Disconnect(Some("test-id".into())))
        .await
        .unwrap();
    // The old implementation waited for the eight-second HTTP request timeout.
    wait_request(&mut slow.requests, "DELETE /connections/test-id HTTP/1.1").await;
    wait_event(&mut stream, |event| matches!(event, Event::Notice(Ok(())))).await;
    wait_request(&mut slow.requests, "GET /proxies HTTP/1.1").await;

    lifecycle.send(Some(fresh.endpoint.clone())).await.unwrap();
    wait_event(&mut stream, |event| {
        matches!(event, Event::Reset { controller: true })
    })
    .await;
    slow.phase.send(MockPhase::Online(1)).unwrap();
    wait_event(&mut stream, |event| match event {
        Event::Groups(groups) => {
            assert!(groups.iter().all(|group| group.name != "group-1"));
            groups.iter().any(|group| group.name == "group-2")
        }
        _ => false,
    })
    .await;
    drop(lifecycle);
    worker.await.unwrap().unwrap();
}

async fn wait_request(requests: &mut mpsc::UnboundedReceiver<String>, expected: &str) {
    time::timeout(Duration::from_secs(3), async {
        while requests.recv().await.unwrap() != expected {}
    })
    .await
    .unwrap_or_else(|_| panic!("request was not started: {expected}"));
}

#[tokio::test]
async fn latency_reports_partial_progress_and_distinct_failures() {
    let mock = MockController::start(MockPhase::Online(1)).await;
    let client = Client::new(mock.endpoint.clone()).unwrap();
    let (progress, mut read_progress) = watch::channel(None);
    let tester = tokio::spawn(async move {
        measure(
            &client,
            vec![
                "fast".into(),
                "timeout".into(),
                "fast".into(),
                "failed".into(),
            ],
            "https://example.test/generate_204",
            &progress,
        )
        .await
        .unwrap()
    });
    time::timeout(
        Duration::from_secs(3),
        read_progress.wait_for(|state| *state == Some((2, 3))),
    )
    .await
    .unwrap()
    .unwrap();
    mock.phase.send(MockPhase::Online(2)).unwrap();
    let results = time::timeout(Duration::from_secs(3), tester)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(results.len(), 3);
    assert!(results.contains(&("fast".into(), DelayResult::Measured(17))));
    assert!(results.contains(&("timeout".into(), DelayResult::TimedOut)));
    assert!(results.contains(&("failed".into(), DelayResult::Failed)));
    assert_eq!(*read_progress.borrow(), Some((3, 3)));
}

#[tokio::test]
async fn filtered_disconnect_only_sends_explicit_ids_and_reports_partial_failure() {
    let mut mock = MockController::start(MockPhase::Online(1)).await;
    let client = Client::new(mock.endpoint.clone()).unwrap();
    assert!(disconnect_many(&client, vec![String::new()]).await.is_err());
    assert!(mock.requests.try_recv().is_err());

    let result = time::timeout(
        Duration::from_secs(3),
        disconnect_many(
            &client,
            vec![
                "test-id".into(),
                "missing".into(),
                "test-id".into(),
                String::new(),
            ],
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        result,
        Event::DisconnectComplete {
            closed: 1,
            failed: 1
        }
    ));
    let mut requests = Vec::new();
    while let Ok(request) = mock.requests.try_recv() {
        requests.push(request);
    }
    requests.sort_unstable();
    assert_eq!(
        requests,
        [
            "DELETE /connections/missing HTTP/1.1",
            "DELETE /connections/test-id HTTP/1.1",
        ]
    );
}
