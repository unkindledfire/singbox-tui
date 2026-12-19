use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

pub(super) type Fields = Map<String, Value>;

pub(super) fn base(kind: &str, tag: &str, server: &str, port: u16) -> Result<Fields> {
    ensure!(
        !server.trim().is_empty() && port != 0,
        "invalid outbound server or port"
    );
    let tag = if tag.is_empty() {
        format!("{server}:{port}")
    } else {
        tag.to_owned()
    };
    Ok(Fields::from_iter([
        ("type".into(), kind.into()),
        ("tag".into(), tag.into()),
        ("server".into(), server.trim_matches(['[', ']']).into()),
        ("server_port".into(), port.into()),
    ]))
}

pub(super) fn put(object: &mut Fields, key: &str, value: impl Into<Value>) {
    object.insert(key.to_owned(), value.into());
}

pub(super) fn put_text(object: &mut Fields, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        put(object, key, value);
    }
}

pub(super) fn text<'a>(object: &'a Fields, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

pub(super) fn required<'a>(object: &'a Fields, keys: &[&str], field: &str) -> Result<&'a str> {
    text(object, keys).with_context(|| format!("outbound is missing {field}"))
}

pub(super) fn credential(object: &Fields, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| match object.get(*key)? {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    })
}

pub(super) fn number(object: &Fields, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
    })
}

pub(super) fn boolean(object: &Fields, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|key| {
        object.get(*key).and_then(|value| {
            value.as_bool().or_else(|| match value.as_str()? {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            })
        })
    })
}

pub(super) fn names(value: Option<&Value>) -> Vec<&str> {
    match value {
        Some(Value::String(names)) => names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect(),
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

pub(super) fn tls(
    security: &str,
    enabled: bool,
    params: &Fields,
    reality: &Fields,
) -> Result<Option<Value>> {
    let is_reality = security == "reality" || !reality.is_empty();
    match security {
        "" | "none" | "tls" | "reality" => {}
        _ => bail!("unsupported TLS security mode"),
    }
    if !enabled && !is_reality && security != "tls" {
        return Ok(None);
    }
    let mut tls = Fields::from_iter([("enabled".to_owned(), Value::Bool(true))]);
    put_text(
        &mut tls,
        "server_name",
        text(params, &["sni", "servername", "server-name", "peer"]),
    );
    for (key, aliases) in [
        (
            "insecure",
            &["allowInsecure", "insecure", "skip-cert-verify"][..],
        ),
        ("disable_sni", &["disable_sni", "disable-sni"]),
    ] {
        if let Some(value) = boolean(params, aliases) {
            put(&mut tls, key, value);
        }
    }
    let alpn = names(params.get("alpn"));
    if !alpn.is_empty() {
        put(&mut tls, "alpn", json!(alpn));
    }
    if let Some(fingerprint) =
        text(params, &["fp", "client-fingerprint"]).filter(|value| *value != "none")
    {
        put(
            &mut tls,
            "utls",
            json!({"enabled": true, "fingerprint": fingerprint}),
        );
    }
    if is_reality {
        let public_key = text(reality, &["public-key", "public_key"])
            .or_else(|| text(params, &["pbk", "publicKey"]))
            .context("Reality public key is missing")?;
        let short_id = text(reality, &["short-id", "short_id"])
            .or_else(|| text(params, &["sid", "shortId"]))
            .unwrap_or_default();
        if !tls.contains_key("utls") {
            put(
                &mut tls,
                "utls",
                json!({"enabled": true, "fingerprint": "chrome"}),
            );
        }
        put(
            &mut tls,
            "reality",
            json!({
                "enabled": true, "public_key": public_key, "short_id": short_id,
            }),
        );
    }
    Ok(Some(Value::Object(tls)))
}

pub(super) fn transport(kind: &str, params: &Fields) -> Result<Option<Value>> {
    let kind = match kind {
        "" | "tcp" | "raw" | "none" => {
            if text(params, &["headerType"]).is_some_and(|header| header != "none") {
                bail!("TCP header camouflage is unsupported");
            }
            return Ok(None);
        }
        "http" | "h2" => "http",
        "ws" | "websocket" => "ws",
        "grpc" => "grpc",
        "httpupgrade" | "http-upgrade" => "httpupgrade",
        "quic" => "quic",
        _ => bail!("unsupported outbound transport"),
    };
    let mut output = Fields::from_iter([("type".to_owned(), kind.into())]);
    let host = text(params, &["host"]);
    let path = text(params, &["path"]);
    match kind {
        "ws" => {
            let mut early_data = number(params, &["ed", "max-early-data", "max_early_data"]);
            let mut implicit_header = None;
            let path = path.map(|path| {
                let Some((base, query)) = path.split_once('?') else {
                    return path.to_owned();
                };
                let mut remaining = Vec::new();
                for part in query.split('&') {
                    if let Some(value) = part
                        .strip_prefix("ed=")
                        .and_then(|raw| raw.parse::<u64>().ok())
                    {
                        early_data.get_or_insert(value);
                        implicit_header = Some("Sec-WebSocket-Protocol");
                    } else {
                        remaining.push(part);
                    }
                }
                if remaining.is_empty() {
                    base.to_owned()
                } else {
                    format!("{base}?{}", remaining.join("&"))
                }
            });
            put_text(&mut output, "path", path.as_deref());
            if let Some(early_data) = early_data {
                ensure!(
                    u32::try_from(early_data).is_ok(),
                    "WebSocket early data is too large"
                );
                put(&mut output, "max_early_data", early_data);
                let header = text(
                    params,
                    &["eh", "early-data-header-name", "early_data_header_name"],
                )
                .or(implicit_header);
                put_text(&mut output, "early_data_header_name", header);
            }
        }
        "grpc" => {
            put_text(
                &mut output,
                "service_name",
                text(
                    params,
                    &["serviceName", "grpc-service-name", "service_name", "path"],
                )
                .map(|name| name.trim_start_matches('/')),
            );
            put_text(
                &mut output,
                "idle_timeout",
                text(params, &["idle-timeout", "idle_timeout"]),
            );
            put_text(
                &mut output,
                "ping_timeout",
                text(params, &["ping-timeout", "ping_timeout"]),
            );
            if let Some(value) =
                boolean(params, &["permit-without-stream", "permit_without_stream"])
            {
                put(&mut output, "permit_without_stream", value);
            }
        }
        "http" => {
            if let Some(host) = host {
                put(
                    &mut output,
                    "host",
                    json!(host.split(',').map(str::trim).collect::<Vec<_>>()),
                );
            } else if let Some(hosts @ Value::Array(_)) = params.get("host") {
                put(&mut output, "host", hosts.clone());
            }
            put_text(&mut output, "path", path);
            put_text(&mut output, "method", text(params, &["method"]));
        }
        "httpupgrade" => {
            put_text(&mut output, "host", host);
            put_text(&mut output, "path", path);
        }
        _ => {}
    }
    if matches!(kind, "http" | "httpupgrade" | "ws") {
        let mut headers = params
            .get("headers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if kind == "ws"
            && let Some(host) = host
        {
            headers.entry("Host").or_insert_with(|| host.into());
        }
        if !headers.is_empty() {
            put(&mut output, "headers", Value::Object(headers));
        }
    }
    Ok(Some(Value::Object(output)))
}

pub(super) fn hysteria_options(outbound: &mut Fields, params: &Fields) -> Result<()> {
    if let Some(obfs) = text(params, &["obfs"]).filter(|value| *value != "none") {
        ensure!(
            matches!(obfs, "salamander" | "gecko"),
            "unsupported Hysteria2 obfuscation"
        );
        let password = required(
            params,
            &["obfs-password", "obfsPassword"],
            "obfuscation password",
        )?;
        put(
            outbound,
            "obfs",
            json!({"type": obfs, "password": password}),
        );
    }
    if let Some(ports) = text(params, &["mport", "ports", "server_ports"]) {
        let ranges = ports
            .split(',')
            .map(str::trim)
            .map(port_range)
            .collect::<Result<Vec<_>>>()?;
        put(outbound, "server_ports", json!(ranges));
    }
    for (key, aliases) in [
        ("up_mbps", &["up", "up_mbps"][..]),
        ("down_mbps", &["down", "down_mbps"]),
    ] {
        let speed = number(params, aliases).or_else(|| {
            let value = text(params, aliases)?
                .trim()
                .trim_end_matches("Mbps")
                .trim()
                .parse::<u64>()
                .ok()?;
            Some(value)
        });
        if let Some(speed) = speed {
            put(outbound, key, speed);
        }
    }
    duration(
        outbound,
        "hop_interval",
        params,
        &["hopInterval", "hop-interval", "hop_interval"],
    );
    duration(
        outbound,
        "hop_interval_max",
        params,
        &["hopIntervalMax", "hop-interval-max", "hop_interval_max"],
    );
    Ok(())
}

fn port_range(range: &str) -> Result<String> {
    let port = |raw: &str| -> Result<u16> {
        let port = raw
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("invalid port hopping value"))?;
        ensure!(port != 0, "port hopping requires nonzero ports");
        Ok(port)
    };
    let (first, last) = if let Some((first, last)) = range.split_once(['-', ':']) {
        (port(first)?, port(last)?)
    } else {
        let port = port(range)?;
        (port, port)
    };
    ensure!(first <= last, "port hopping range is reversed");
    Ok(format!("{first}:{last}"))
}

fn duration(outbound: &mut Fields, key: &str, params: &Fields, aliases: &[&str]) {
    if let Some(seconds) = number(params, aliases) {
        put(outbound, key, format!("{seconds}s"));
    } else {
        put_text(outbound, key, text(params, aliases));
    }
}

pub(super) fn tuic_options(outbound: &mut Fields, params: &Fields) {
    for (key, aliases) in [
        (
            "congestion_control",
            &[
                "congestion_control",
                "congestion-controller",
                "congestion-control",
            ][..],
        ),
        ("udp_relay_mode", &["udp_relay_mode", "udp-relay-mode"]),
    ] {
        put_text(outbound, key, text(params, aliases));
    }
    for (key, aliases) in [
        (
            "zero_rtt_handshake",
            &["zero_rtt_handshake", "reduce-rtt", "reduce_rtt"][..],
        ),
        ("udp_over_stream", &["udp_over_stream", "udp-over-stream"]),
    ] {
        if let Some(value) = boolean(params, aliases) {
            put(outbound, key, value);
        }
    }
    duration(
        outbound,
        "heartbeat",
        params,
        &["heartbeat", "heartbeat_interval", "heartbeat-interval"],
    );
}

pub(super) fn shadowsocks_plugin(
    outbound: &mut Fields,
    plugin: &str,
    options: Option<&str>,
) -> Result<()> {
    let plugin = match plugin {
        "obfs" | "obfs-local" | "simple-obfs" => "obfs-local",
        "v2ray-plugin" => "v2ray-plugin",
        _ => bail!("unsupported Shadowsocks plugin"),
    };
    put(outbound, "plugin", plugin);
    put_text(outbound, "plugin_opts", options);
    Ok(())
}
