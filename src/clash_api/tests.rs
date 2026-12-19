use futures_util::SinkExt;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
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
    let worker = client.watch("traffic", &[], false, None, Event::Traffic, &send);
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
