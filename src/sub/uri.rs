use anyhow::{Context, Result, bail, ensure};
use percent_encoding::percent_decode_str;
use serde_json::Value;
use url::Url;

use super::{
    format::decode,
    options::{
        Fields, base, hysteria_options, number, put, put_text, shadowsocks_plugin, text, tls,
        transport, tuic_options,
    },
};

pub(super) fn parse(input: &str) -> Result<Value> {
    let (scheme, body) = input
        .split_once("://")
        .context("outbound URI has no scheme")?;
    let fields = match scheme {
        "ss" => shadowsocks(body)?,
        "vmess" if !body.contains('@') => vmess_share(body)?,
        "vless" | "vmess" | "trojan" | "hy2" | "hysteria2" | "tuic" => parse_url(input)?,
        _ => bail!("unsupported outbound URI scheme"),
    };
    Ok(Value::Object(fields))
}

fn parse_url(input: &str) -> Result<Fields> {
    let (address, ports) = hopping_address(input);
    let url = Url::parse(&address).map_err(|_| anyhow::anyhow!("invalid outbound URI address"))?;
    let mut params = query(&url);
    if let Some(ports) = ports {
        params.entry("mport").or_insert_with(|| ports.into());
    }
    let kind = match url.scheme() {
        "hy2" => "hysteria2",
        kind => kind,
    };
    let host = url.host_str().context("outbound URI has no host")?;
    let port = url
        .port()
        .or_else(|| matches!(kind, "trojan" | "hysteria2" | "tuic").then_some(443))
        .context("outbound URI has no port")?;
    let tag = decoded(url.fragment().unwrap_or_default())?;
    let auth = decoded(url.username())?;
    let mut node = base(kind, &tag, host, port)?;
    match kind {
        "vless" | "vmess" | "tuic" => {
            ensure!(!auth.is_empty(), "outbound URI has no UUID");
            put(&mut node, "uuid", auth);
        }
        "trojan" | "hysteria2" => {
            let auth = if let Some(password) = url.password() {
                format!("{auth}:{}", decoded(password)?)
            } else {
                auth
            };
            ensure!(!auth.is_empty(), "outbound URI has no password");
            put(&mut node, "password", auth);
        }
        _ => {}
    }

    match kind {
        "vless" => {
            ensure!(
                text(&params, &["encryption"]).is_none_or(|value| value == "none"),
                "VLESS encryption option is unsupported"
            );
            put_text(&mut node, "flow", text(&params, &["flow"]));
            put_text(
                &mut node,
                "packet_encoding",
                text(&params, &["packetEncoding", "packet-encoding"]),
            );
        }
        "vmess" => {
            put_text(&mut node, "security", text(&params, &["encryption", "scy"]));
            if let Some(alter) = number(&params, &["alterId", "aid"]) {
                put(&mut node, "alter_id", alter);
            }
        }
        "hysteria2" => hysteria_options(&mut node, &params)?,
        "tuic" => {
            let password = decoded(url.password().context("TUIC URI has no password")?)?;
            ensure!(!password.is_empty(), "TUIC URI has no password");
            put(&mut node, "password", password);
            tuic_options(&mut node, &params);
        }
        _ => {}
    }

    let security = text(&params, &["security", "tls"]).unwrap_or_default();
    let tls_default = matches!(kind, "trojan" | "tuic" | "hysteria2") && security != "none";
    if let Some(tls) = tls(security, tls_default, &params, &Fields::new())? {
        put(&mut node, "tls", tls);
    }
    if text(&params, &["pinSHA256", "pin-sha256"]).is_some() {
        bail!("certificate fingerprint pinning is unsupported in outbound URI imports");
    }
    if matches!(kind, "vless" | "vmess" | "trojan")
        && let Some(transport) = transport(
            text(&params, &["type", "network"]).unwrap_or_default(),
            &params,
        )?
    {
        put(&mut node, "transport", transport);
    }
    Ok(node)
}

fn vmess_share(body: &str) -> Result<Fields> {
    let (body, fragment) = body.split_once('#').unwrap_or((body, ""));
    let input = decode(body).context("invalid VMess share payload")?;
    let params: Fields =
        serde_json::from_slice(&input).map_err(|_| anyhow::anyhow!("invalid VMess share JSON"))?;
    let host = text(&params, &["add"]).context("VMess share has no server")?;
    let tag = match text(&params, &["ps"]) {
        Some(name) => name.to_owned(),
        None => decoded(fragment)?,
    };
    let port = number(&params, &["port"])
        .and_then(|value| u16::try_from(value).ok())
        .context("VMess share has no valid port")?;
    let mut node = base("vmess", &tag, host, port)?;
    put(
        &mut node,
        "uuid",
        text(&params, &["id"]).context("VMess share has no UUID")?,
    );
    put(
        &mut node,
        "security",
        text(&params, &["scy"]).unwrap_or("auto"),
    );
    if let Some(alter) = number(&params, &["aid"]) {
        put(&mut node, "alter_id", alter);
    }
    if let Some(tls) = tls(
        text(&params, &["tls"]).unwrap_or_default(),
        false,
        &params,
        &Fields::new(),
    )? {
        put(&mut node, "tls", tls);
    }
    let mut params = params;
    if let Some(header) = params.get("type").cloned() {
        params.insert("headerType".to_owned(), header);
    }
    if let Some(transport) = transport(text(&params, &["net"]).unwrap_or_default(), &params)? {
        put(&mut node, "transport", transport);
    }
    Ok(node)
}

fn shadowsocks(body: &str) -> Result<Fields> {
    let (body, fragment) = body.split_once('#').unwrap_or((body, ""));
    let (body, params) = body.split_once('?').unwrap_or((body, ""));
    let tag = decoded(fragment)?;
    let modern = body.rsplit_once('@');
    let (credentials, server) = if let Some((credentials, server)) = modern {
        let credentials = decoded(credentials)?;
        let credentials = if credentials.contains(':') {
            credentials
        } else {
            String::from_utf8(decode(&credentials)?)
                .map_err(|_| anyhow::anyhow!("invalid Shadowsocks credentials"))?
        };
        (credentials, server.to_owned())
    } else {
        let decoded = String::from_utf8(decode(body)?)
            .map_err(|_| anyhow::anyhow!("invalid Shadowsocks share payload"))?;
        let (credentials, server) = decoded
            .rsplit_once('@')
            .context("Shadowsocks URI has no server")?;
        (credentials.to_owned(), server.to_owned())
    };
    let (method, password) = credentials
        .split_once(':')
        .context("Shadowsocks URI has no cipher or password")?;
    ensure!(!method.is_empty(), "Shadowsocks cipher is empty");
    let url = Url::parse(&format!("ss://{server}"))
        .map_err(|_| anyhow::anyhow!("invalid Shadowsocks address"))?;
    let host = url.host_str().context("Shadowsocks URI has no host")?;
    let port = url.port().context("Shadowsocks URI has no port")?;
    let mut node = base("shadowsocks", &tag, host, port)?;
    put(&mut node, "method", method);
    put(&mut node, "password", password);
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        if key == "plugin" {
            let (plugin, options) = value
                .split_once(';')
                .map_or((value.as_ref(), None), |(plugin, args)| {
                    (plugin, Some(args))
                });
            shadowsocks_plugin(&mut node, plugin, options)?;
        }
    }
    Ok(node)
}

fn query(url: &Url) -> Fields {
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
        .collect()
}

fn hopping_address(input: &str) -> (std::borrow::Cow<'_, str>, Option<&str>) {
    if input.starts_with("hysteria2://") || input.starts_with("hy2://") {
        let authority_end = input.find(['?', '#']).unwrap_or(input.len());
        let authority = &input[..authority_end];
        if let Some((front, ports)) = authority.rsplit_once(':')
            && ports.contains([',', '-'])
            && ports
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b',' | b'-'))
        {
            let first_port = ports.split([',', '-']).next().unwrap_or("443");
            return (
                format!("{front}:{first_port}{}", &input[authority_end..]).into(),
                Some(ports),
            );
        }
    }
    (input.into(), None)
}

fn decoded(input: &str) -> Result<String> {
    percent_decode_str(input)
        .decode_utf8()
        .map(|value| value.into_owned())
        .context("invalid URI text encoding")
}
