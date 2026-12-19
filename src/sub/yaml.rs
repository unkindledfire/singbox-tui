use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::options::{
    Fields, base, boolean, credential, hysteria_options, number, put, put_text, required,
    shadowsocks_plugin, text, tls, transport, tuic_options,
};

pub(super) fn parse(input: &str) -> Result<Vec<Value>> {
    let value: Value = serde_yaml::from_str(input).map_err(|error| {
        if let Some(location) = error.location() {
            anyhow::anyhow!(
                "invalid YAML at line {}, column {}",
                location.line(),
                location.column()
            )
        } else {
            anyhow::anyhow!("invalid YAML subscription")
        }
    })?;
    let items = match value {
        Value::Array(nodes) => nodes,
        Value::Object(mut root) => match root.remove("proxies") {
            Some(Value::Array(nodes)) => nodes,
            _ => bail!("YAML has no proxies list"),
        },
        _ => bail!("YAML has no proxies list"),
    };

    items
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            convert(value).with_context(|| format!("invalid YAML outbound {}", index + 1))
        })
        .collect()
}

fn convert(value: Value) -> Result<Value> {
    let item = value
        .as_object()
        .context("YAML outbound is not a mapping")?;
    let kind = match required(item, &["type"], "type")? {
        "ss" | "shadowsocks" => "shadowsocks",
        "hy2" | "hysteria2" => "hysteria2",
        "socks" | "socks5" | "socks4" | "socks4a" => "socks",
        "vmess" | "vless" | "trojan" | "tuic" | "http" => required(item, &["type"], "type")?,
        _ => bail!("unsupported YAML outbound type"),
    };
    let tag = required(item, &["name", "tag"], "name")?;
    let server = required(item, &["server"], "server")?;
    let port = number(item, &["port", "server_port"])
        .and_then(|value| u16::try_from(value).ok())
        .context("YAML outbound has no valid port")?;
    let mut node = base(kind, tag, server, port)?;
    match kind {
        "vless" | "vmess" | "tuic" => put(&mut node, "uuid", required(item, &["uuid"], "UUID")?),
        _ => {}
    }
    match kind {
        "trojan" | "tuic" | "hysteria2" => {
            put(
                &mut node,
                "password",
                credential(item, &["password"]).context("YAML outbound has no password")?,
            );
        }
        "http" | "socks" => {
            if let Some(password) = credential(item, &["password"]) {
                put(&mut node, "password", password);
            }
            put_text(&mut node, "username", text(item, &["username"]));
        }
        _ => {}
    }
    match kind {
        "vless" => {
            put_text(&mut node, "flow", text(item, &["flow"]));
            put_text(
                &mut node,
                "packet_encoding",
                text(item, &["packet-encoding", "packet_encoding"]),
            );
        }
        "vmess" => {
            put(
                &mut node,
                "security",
                text(item, &["cipher", "security"]).unwrap_or("auto"),
            );
            if let Some(alter) = number(item, &["alterId", "alter-id", "alter_id"]) {
                put(&mut node, "alter_id", alter);
            }
            put_text(
                &mut node,
                "packet_encoding",
                text(item, &["packet-encoding", "packet_encoding"]),
            );
            if let Some(value) = boolean(item, &["global-padding", "global_padding"]) {
                put(&mut node, "global_padding", value);
            }
            if let Some(value) = boolean(item, &["authenticated-length", "authenticated_length"]) {
                put(&mut node, "authenticated_length", value);
            }
        }
        "shadowsocks" => {
            let method = required(item, &["cipher", "method"], "cipher")?;
            put(&mut node, "method", method);
            if let Some(password) = credential(item, &["password"]) {
                put(&mut node, "password", password);
            } else if method != "none" {
                bail!("YAML outbound has no password");
            }
            if let Some(plugin) = text(item, &["plugin"]) {
                let options = item.get("plugin-opts").and_then(Value::as_object);
                let args = plugin_arguments(plugin, options)?;
                shadowsocks_plugin(&mut node, plugin, Some(&args))?;
            }
            if boolean(item, &["udp-over-tcp"]) == Some(true) {
                put(&mut node, "udp_over_tcp", json!({"enabled": true}));
            }
        }
        "hysteria2" => hysteria_options(&mut node, item)?,
        "tuic" => tuic_options(&mut node, item),
        "socks" => {
            let version = match text(item, &["type"]) {
                Some("socks4") => "4",
                Some("socks4a") => "4a",
                _ => "5",
            };
            put(&mut node, "version", version);
        }
        _ => {}
    }

    if kind != "shadowsocks" && kind != "socks" {
        let reality = item
            .get("reality-opts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let enable =
            boolean(item, &["tls"]).unwrap_or(matches!(kind, "trojan" | "hysteria2" | "tuic"));
        if let Some(tls) = tls("", enable, item, &reality)? {
            put(&mut node, "tls", tls);
        }
    }
    if matches!(kind, "vless" | "vmess" | "trojan") {
        let kind = text(item, &["network"]).unwrap_or_default();
        let opts = match kind {
            "ws" | "websocket" => "ws-opts",
            "grpc" => "grpc-opts",
            "http" => "http-opts",
            "h2" => "h2-opts",
            "httpupgrade" | "http-upgrade" => "http-upgrade-opts",
            _ => "",
        };
        let mut params = item
            .get(opts)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(Value::Array(paths)) = params.get("path")
            && let Some(path) = paths.first()
        {
            params.insert("path".to_owned(), path.clone());
        }
        if let Some(transport) = transport(kind, &params)? {
            put(&mut node, "transport", transport);
        }
    }
    if matches!(kind, "vless" | "vmess" | "trojan" | "shadowsocks" | "socks")
        && boolean(item, &["udp"]) == Some(false)
    {
        put(&mut node, "network", "tcp");
    }
    Ok(Value::Object(node))
}

fn plugin_arguments(plugin: &str, options: Option<&Fields>) -> Result<String> {
    let Some(options) = options else {
        return Ok(String::new());
    };
    let obfs = matches!(plugin, "obfs" | "obfs-local" | "simple-obfs");
    let mut args = Vec::new();
    for (key, value) in options {
        let key = match (obfs, key.as_str()) {
            (true, "mode") => "obfs",
            (true, "host") => "obfs-host",
            _ => key,
        };
        let part = match value {
            Value::String(value) if !key.contains([';', '=']) && !value.contains(';') => {
                format!("{key}={value}")
            }
            Value::Bool(true) => key.to_owned(),
            Value::Bool(false) => continue,
            _ => bail!("invalid Shadowsocks plugin option"),
        };
        args.push(part);
    }
    Ok(args.join(";"))
}
