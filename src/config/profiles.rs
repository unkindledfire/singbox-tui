use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Preferences, write_atomic};
use crate::sub::{OutboundKind, outbound_kind};

#[derive(Clone, Copy, Debug)]
pub enum Template {
    Routing,
    Dns,
    Inbounds,
}

impl Template {
    pub fn filename(self) -> &'static str {
        match self {
            Self::Routing => "route.json",
            Self::Dns => "dns.json",
            Self::Inbounds => "inbounds.json",
        }
    }

    fn default_value(self) -> Value {
        match self {
            Self::Routing => json!({
                "rules": [{"clash_mode":"Direct","action":"route","outbound":"direct"},
                          {"clash_mode":"Global","action":"route","outbound":"proxy"}],
                "default_domain_resolver": "local",
                "final": "proxy"
            }),
            Self::Dns => json!({
                "servers": [
                    {"type":"local","tag":"local"},
                    {
                        "type":"https",
                        "tag":"remote",
                        "server":"8.8.8.8",
                        "server_port":443,
                        "path":"/dns-query",
                        "tls":{"enabled":true,"server_name":"dns.google"},
                        "detour":"proxy"
                    }
                ],
                "final":"remote"
            }),
            Self::Inbounds => json!([]),
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Profile {
    pub raw_config: Option<PathBuf>,
    pub inject_api: bool,
    pub subscriptions: Vec<String>,
    pub urltest: bool,
    pub test_url: Option<String>,
    pub test_interval: Option<String>,
    pub regions: Vec<Region>,
    pub block_domains: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Region {
    pub name: String,
    pub pattern: String,
}

pub struct Entry {
    pub name: String,
    pub path: PathBuf,
}

impl Entry {
    pub fn read(&self) -> Result<Profile> {
        let source = fs::read_to_string(&self.path).context("Reading profile")?;
        toml::from_str(&source).map_err(|error| {
            let at = error.span().map(|span| span.start).unwrap_or_default();
            anyhow::anyhow!("Invalid profile near byte {at}")
        })
    }

    pub fn raw_path(&self, profile: &Profile) -> Option<PathBuf> {
        self.path
            .parent()
            .zip(profile.raw_config.as_ref())
            .map(|(directory, path)| directory.join(path))
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Selection {
    active: Option<String>,
    #[serde(default)]
    runtime_only: bool,
}

pub struct Library {
    pub profiles: PathBuf,
    pub templates: PathBuf,
}

impl Library {
    pub fn new(data: &Path) -> Self {
        Self {
            profiles: data.join("profiles"),
            templates: data.join("templates"),
        }
    }

    pub fn init(&self) -> Result<()> {
        fs::create_dir_all(&self.profiles)?;
        for template in [Template::Routing, Template::Dns, Template::Inbounds] {
            let path = self.templates.join(template.filename());
            if !path.try_exists()? {
                write_atomic(
                    &path,
                    &serde_json::to_vec_pretty(&template.default_value())?,
                )?;
            }
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for file in fs::read_dir(&self.profiles)? {
            let file = file?;
            let path = file.path();
            if !file.file_type()?.is_file()
                || path.extension().and_then(|ext| ext.to_str()) != Some("toml")
            {
                continue;
            }
            if let Some(name) = path.file_stem().and_then(|name| name.to_str())
                && valid_name(name)
            {
                entries.push(Entry {
                    name: name.into(),
                    path,
                });
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    pub fn create(&self, name: &str) -> Result<()> {
        let name = name.trim();
        ensure!(
            valid_name(name),
            "Use 1–48 letters, digits, spaces, underscores or hyphens for the profile name"
        );
        ensure!(
            !self
                .list()?
                .iter()
                .any(|entry| entry.name.eq_ignore_ascii_case(name)),
            "Profile already exists"
        );
        let path = self.profiles.join(format!("{name}.toml"));
        let text = concat!(
            "# Set raw_config to a native JSON file to use raw mode.\n",
            "# raw_config = \"my-config.json\"\n",
            "# Relative paths start in this directory.\n",
            "# Subscriptions are selected by name. An empty list uses all enabled sources.\n",
            "# [[regions]]\n# name = \"Europe\"\n# pattern = \"(?i)eu|europe\"\n",
        );
        let data = toml::to_string_pretty(&Profile {
            urltest: true,
            ..Profile::default()
        })?;
        write_atomic(&path, format!("{text}{data}").as_bytes())
    }

    pub fn active(&self) -> Result<Option<String>> {
        Ok(self.selection()?.active)
    }

    pub fn runtime_only(&self) -> Result<bool> {
        Ok(self.selection()?.runtime_only)
    }

    fn selection(&self) -> Result<Selection> {
        let path = self.profiles.join(".active.toml");
        match fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Selection::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn selection_update(&self, name: Option<&str>) -> Result<(PathBuf, Vec<u8>)> {
        let selection = Selection {
            active: name.map(str::to_owned),
            runtime_only: name.is_none(),
        };
        Ok((
            self.profiles.join(".active.toml"),
            toml::to_string(&selection)?.into_bytes(),
        ))
    }

    pub fn render(
        &self,
        entry: &Entry,
        preferences: &Preferences,
        sources: &crate::sub::Store,
    ) -> Result<Rendered> {
        let profile = entry.read()?;
        if let Some(path) = entry.raw_path(&profile) {
            return render_raw(&path, profile.inject_api, preferences);
        }
        self.render_managed(&profile, preferences, sources)
    }

    pub(crate) fn render_managed(
        &self,
        profile: &Profile,
        preferences: &Preferences,
        sources: &crate::sub::Store,
    ) -> Result<Rendered> {
        let templates = Templates {
            route: self.read_template(Template::Routing)?,
            dns: self.read_template(Template::Dns)?,
            inbounds: self.read_template(Template::Inbounds)?,
        };
        let nodes = sources.active_outbounds(&profile.subscriptions)?;
        ensure!(
            !nodes.is_empty()
                || sources
                    .active_subscriptions(&profile.subscriptions)
                    .next()
                    .is_none(),
            "No proxy outbounds match the active subscription filters"
        );
        let value = compile(preferences, profile, templates, nodes)?;
        Ok(Rendered {
            bytes: serde_json::to_vec_pretty(&value)?,
            working_dir: self.templates.clone(),
        })
    }

    fn read_template(&self, template: Template) -> Result<Value> {
        let name = template.filename();
        let path = self.templates.join(name);
        let bytes = fs::read(&path).with_context(|| format!("Reading {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid JSON in {}", path.display()))
    }
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ' ' | '-' | '_'))
        && !matches!(
            name.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
        )
        && !["COM", "LPT"].iter().any(|prefix| {
            name.len() == 4
                && name[..3].eq_ignore_ascii_case(prefix)
                && name.as_bytes()[3].is_ascii_digit()
        })
}

#[derive(Clone)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub working_dir: PathBuf,
}

pub fn render_raw(path: &Path, inject: bool, preferences: &Preferences) -> Result<Rendered> {
    let bytes = fs::read(path).context("Reading raw configuration")?;
    let working_dir = path
        .parent()
        .context("Raw configuration has no parent directory")?
        .to_owned();
    render_raw_bytes(bytes, working_dir, inject, preferences)
}

pub fn render_raw_bytes(
    mut bytes: Vec<u8>,
    working_dir: PathBuf,
    inject: bool,
    preferences: &Preferences,
) -> Result<Rendered> {
    if inject || !preferences.raw_network.is_empty() || preferences.tun_filter_ipv6 {
        let mut config = super::parse_native_json(&bytes).context("Invalid raw JSON")?;
        if inject {
            inject_api(&mut config, preferences)?;
        }
        apply_raw_network(&mut config, preferences)?;
        bytes = serde_json::to_vec_pretty(&config)?;
    }
    Ok(Rendered { bytes, working_dir })
}

struct Templates {
    route: Value,
    dns: Value,
    inbounds: Value,
}

fn compile(
    preferences: &Preferences,
    profile: &Profile,
    mut templates: Templates,
    mut nodes: Vec<Value>,
) -> Result<Value> {
    templates.dns = upgrade_dns_template(templates.dns);

    let inbounds = templates
        .inbounds
        .as_array_mut()
        .context("inbounds.json must be an array")?;
    ensure!(
        !inbounds
            .iter()
            .any(|inbound| matches!(inbound["type"].as_str(), Some("mixed" | "tun"))),
        "Mixed and TUN are configured in settings.toml"
    );
    inbounds.insert(
        0,
        json!({
            "type":"mixed", "tag":"mixed", "listen_port":preferences.mixed_port,
            "listen":if preferences.allow_lan {"0.0.0.0"} else {"127.0.0.1"}
        }),
    );
    if preferences.tun {
        inbounds.push(tun_inbound(preferences)?);
    }

    let outbounds = strategy(profile, preferences, &nodes)?;
    nodes.extend(outbounds);
    let route = templates
        .route
        .as_object_mut()
        .context("route.json must be an object")?;
    if templates.dns["final"] == "remote"
        && templates.dns["servers"]
            .as_array()
            .is_some_and(|servers| servers.iter().any(|server| server["tag"] == "local"))
        && route.get("default_domain_resolver").is_none()
    {
        route.insert("default_domain_resolver".into(), json!("local"));
    }
    if preferences.tun && preferences.tun_auto_route {
        route.insert("auto_detect_interface".into(), json!(true));
    }
    let rules = route
        .entry("rules")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("route.rules must be an array")?;
    if !profile.block_domains.is_empty() {
        rules.insert(
            0,
            json!({"domain_suffix":profile.block_domains,"action":"reject"}),
        );
    }

    let mut config = json!({
        "log":{"level":"info"}, "inbounds":templates.inbounds, "outbounds":nodes,
        "route":templates.route, "dns":templates.dns
    });
    inject_api(&mut config, preferences)?;
    Ok(config)
}

fn strategy(profile: &Profile, preferences: &Preferences, nodes: &[Value]) -> Result<Vec<Value>> {
    let mut used = HashSet::from(["direct", "proxy", "auto"]);
    let mut proxies = Vec::new();
    for node in nodes {
        let name = node["tag"]
            .as_str()
            .filter(|name| !name.is_empty())
            .context("Outbound tag is missing")?;
        ensure!(
            used.insert(name),
            "Duplicate or reserved outbound tag: {name}"
        );
        if outbound_kind(node) == OutboundKind::Proxy {
            proxies.push(name);
        }
    }
    ensure!(
        nodes.is_empty() || !proxies.is_empty(),
        "No usable proxy outbounds for the managed profile"
    );
    let mut all = vec![json!({"type":"direct","tag":"direct"})];
    let mut choices = Vec::new();
    if profile.urltest && !proxies.is_empty() {
        all.push(json!({
            "type":"urltest","tag":"auto","outbounds":proxies,
            "url":profile.test_url.as_ref().unwrap_or(&preferences.delay_url),
            "interval":profile.test_interval.as_deref().unwrap_or("3m")
        }));
        choices.push("auto");
    }
    for region in &profile.regions {
        ensure!(
            used.insert(region.name.as_str()),
            "Duplicate or reserved region tag"
        );
        let pattern = Regex::new(&region.pattern).context("Invalid region filter")?;
        let matches: Vec<_> = proxies
            .iter()
            .copied()
            .filter(|name| pattern.is_match(name))
            .collect();
        if !matches.is_empty() {
            all.push(json!({"type":"selector","tag":region.name,"outbounds":matches}));
            choices.push(region.name.as_str());
        }
    }
    choices.extend(proxies);
    choices.push("direct");
    all.push(json!({"type":"selector","tag":"proxy","outbounds":choices}));
    Ok(all)
}

fn upgrade_dns_template(dns: Value) -> Value {
    let legacy = json!({"servers":[{"type":"local","tag":"local"}],"final":"local"});
    if dns == legacy {
        Template::Dns.default_value()
    } else {
        dns
    }
}

fn inject_api(config: &mut Value, preferences: &Preferences) -> Result<()> {
    let root = config
        .as_object_mut()
        .context("Raw configuration must be a JSON object")?;
    let experimental = root
        .entry("experimental")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("experimental must be an object")?;
    let api = experimental
        .entry("clash_api")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("experimental.clash_api must be an object")?;
    if api
        .get("external_controller")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        api.insert(
            "external_controller".into(),
            json!(format!("127.0.0.1:{}", preferences.api_port)),
        );
    }
    api.entry("default_mode").or_insert_with(|| json!("rule"));
    if !preferences.api_secret.is_empty() {
        api.entry("secret")
            .or_insert_with(|| json!(preferences.api_secret));
    }
    Ok(())
}

pub fn redact_config(bytes: &[u8]) -> Result<String> {
    let mut config = super::parse_native_json(bytes)?;
    redact(&mut config);
    Ok(serde_json::to_string_pretty(&config)?)
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if matches!(
                    key.as_str(),
                    "secret"
                        | "uuid"
                        | "password"
                        | "private_key"
                        | "public_key"
                        | "short_id"
                        | "short_ids"
                        | "token"
                        | "auth"
                        | "username"
                        | "headers"
                        | "obfs_password"
                        | "plugin_opts"
                ) {
                    *value = json!("[redacted]");
                } else {
                    redact(value);
                }
            }
        }
        Value::Array(array) => array.iter_mut().for_each(redact),
        Value::String(text) if text.contains("://") => {
            *text = url::Url::parse(text)
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .map(|url| {
                    format!(
                        "{}://{}/…",
                        url.scheme(),
                        url.host_str().unwrap_or_default()
                    )
                })
                .unwrap_or_else(|| "[redacted]".into());
        }
        _ => {}
    }
}

pub fn has_mixed(rendered: &Rendered) -> bool {
    super::parse_native_json(&rendered.bytes).is_ok_and(|config| {
        config["inbounds"]
            .as_array()
            .is_some_and(|inbounds| inbounds.iter().any(|inbound| inbound["type"] == "mixed"))
    })
}

pub fn network_settings(rendered: &Rendered, preferences: &Preferences) -> super::NetworkSettings {
    let mut network = preferences.network();
    let Ok(config) = super::parse_native_json(&rendered.bytes) else {
        return network;
    };
    network.tun = false;
    network.allow_lan = false;
    network.mixed_port = 0;
    network.api_port = 0;
    if let Some(inbounds) = config["inbounds"].as_array() {
        if let Some(mixed) = inbounds.iter().find(|inbound| inbound["type"] == "mixed") {
            network.allow_lan = matches!(mixed["listen"].as_str(), None | Some("0.0.0.0" | "::"));
            if let Some(port) = port(&mixed["listen_port"]) {
                network.mixed_port = port;
            }
        }
        if let Some(tun) = inbounds.iter().find(|inbound| inbound["type"] == "tun") {
            network.tun = true;
            network.tun_auto_route = tun["auto_route"] == true;
            network.tun_auto_redirect = tun["auto_redirect"] == true;
            if let Some(stack @ ("system" | "mixed" | "gvisor")) = tun["stack"].as_str() {
                network.tun_stack = stack.into();
            }
            if let Some(address) = tun["address"].as_str() {
                network.tun_addresses = vec![address.into()];
            } else if let Some(addresses) = tun["address"].as_array() {
                network.tun_addresses = addresses
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
    }
    if let Some(port) = config
        .pointer("/experimental/clash_api/external_controller")
        .and_then(Value::as_str)
        .and_then(|address| address.rsplit_once(':'))
        .and_then(|(_, port)| port.parse::<u16>().ok())
    {
        network.api_port = port;
    }
    network
}

fn port(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|port| u16::try_from(port).ok())
}

fn apply_raw_network(config: &mut Value, preferences: &Preferences) -> Result<()> {
    let overlay = &preferences.raw_network;
    if overlay.is_empty() && !preferences.tun_filter_ipv6 {
        return Ok(());
    }
    ensure!(
        config.is_object(),
        "Raw configuration must be a JSON object"
    );
    let mut set_underlay = false;
    if overlay.allow_lan.is_some()
        || overlay.mixed_port.is_some()
        || overlay.tun.is_some()
        || overlay.tun_stack.is_some()
        || overlay.tun_addresses.is_some()
        || overlay.tun_auto_route.is_some()
        || overlay.tun_auto_redirect.is_some()
        || preferences.tun_filter_ipv6
    {
        if config["inbounds"].is_null() {
            config["inbounds"] = json!([]);
        }
        let inbounds = config["inbounds"]
            .as_array_mut()
            .context("Raw configuration inbounds must be an array")?;
        if (overlay.allow_lan.is_some() || overlay.mixed_port.is_some())
            && let Some(mixed) = inbounds.iter_mut().find(|item| item["type"] == "mixed")
        {
            if let Some(allow_lan) = overlay.allow_lan {
                mixed["listen"] = json!(if allow_lan { "0.0.0.0" } else { "127.0.0.1" });
            }
            if let Some(port) = overlay.mixed_port {
                mixed["listen_port"] = json!(port);
            }
        }
        match overlay.tun {
            Some(false) => inbounds.retain(|inbound| inbound["type"] != "tun"),
            Some(true) if !inbounds.iter().any(|item| item["type"] == "tun") => {
                // Apply the raw overrides before evaluating IPv6. The generated
                // defaults are used only when the source has no TUN inbound.
                inbounds.push(tun_inbound_base(preferences));
                set_underlay = true;
            }
            _ => (),
        }
        if let Some(tun) = inbounds.iter_mut().find(|item| item["type"] == "tun") {
            if let Some(stack) = &overlay.tun_stack {
                if preferences.explicit_tun_stack() {
                    tun["stack"] = json!(stack);
                } else if let Some(tun) = tun.as_object_mut() {
                    tun.remove("stack");
                }
            }
            if let Some(addresses) = &overlay.tun_addresses {
                tun["address"] = json!(addresses);
            }
            if let Some(auto_route) = overlay.tun_auto_route {
                tun["auto_route"] = json!(auto_route);
                set_underlay = auto_route;
            }
            if let Some(auto_redirect) = overlay.tun_auto_redirect {
                tun["auto_redirect"] =
                    json!(auto_redirect && tun["auto_route"] == true && cfg!(target_os = "linux"));
            } else if overlay.tun_auto_route == Some(false) && tun["auto_redirect"] == true {
                tun["auto_redirect"] = json!(false);
            }
            set_underlay &= tun["auto_route"] == true;
        }
        for tun in inbounds
            .iter_mut()
            .filter(|inbound| inbound["type"] == "tun")
        {
            filter_ipv6_if_requested(tun, preferences)?;
        }
    }
    if set_underlay {
        configure_underlay(config)?;
    }
    if let Some(port) = overlay.api_port {
        let has_address = config
            .pointer("/experimental/clash_api/external_controller")
            .and_then(Value::as_str)
            .is_some_and(|address| !address.is_empty());
        if !has_address {
            inject_api(config, preferences)?;
        }
        let controller = &mut config["experimental"]["clash_api"]["external_controller"];
        let (host, _) = controller
            .as_str()
            .and_then(|address| address.rsplit_once(':'))
            .context("Raw Clash API controller requires a host and port")?;
        *controller = json!(format!("{host}:{port}"));
    }
    Ok(())
}

fn configure_underlay(config: &mut Value) -> Result<()> {
    if config["route"].is_null() {
        config["route"] = json!({});
    }
    let route = config["route"]
        .as_object_mut()
        .context("Raw configuration route must be an object")?;
    if route
        .get("auto_detect_interface")
        .is_none_or(Value::is_null)
        && route.get("default_interface").is_none_or(Value::is_null)
    {
        route.insert("auto_detect_interface".into(), json!(true));
    }
    Ok(())
}

fn tun_inbound_base(preferences: &Preferences) -> Value {
    let mut tun = json!({
        "type": "tun",
        "tag": "tun",
        "address": preferences.tun_addresses,
        "mtu": preferences.tun_mtu,
        "auto_route": preferences.tun_auto_route
    });
    if preferences.explicit_tun_stack() {
        tun["stack"] = json!(preferences.tun_stack);
    }
    if preferences.tun_auto_redirect {
        tun["auto_redirect"] = json!(true);
    }
    tun
}

fn tun_inbound(preferences: &Preferences) -> Result<Value> {
    let mut tun = tun_inbound_base(preferences);
    filter_ipv6_if_requested(&mut tun, preferences)?;
    Ok(tun)
}

fn filter_ipv6_if_requested(tun: &mut Value, preferences: &Preferences) -> Result<()> {
    if preferences.tun_filter_ipv6 && super::network::ipv6_disabled(tun["interface_name"].as_str())
    {
        filter_ipv6(tun)?;
    }
    Ok(())
}

fn filter_ipv6(tun: &mut Value) -> Result<()> {
    let is_ipv6 = |value: &Value| {
        value
            .as_str()
            .and_then(|prefix| prefix.split_once('/'))
            .is_some_and(|(address, _)| address.parse::<std::net::Ipv6Addr>().is_ok())
    };
    if let Some(addresses) = tun["address"].as_array_mut() {
        addresses.retain(|address| !is_ipv6(address));
        ensure!(
            !addresses.is_empty(),
            "IPv6 filtering removed all TUN addresses"
        );
    } else {
        ensure!(
            !is_ipv6(&tun["address"]),
            "IPv6 filtering removed the only TUN address"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_jsonc_supports_runtime_overlays_and_preview_without_touching_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profile.jsonc");
        let original = br#"{
            // Keep the original comment and native options.
            "inbounds":[{"type":"mixed","listen":"127.0.0.1","listen_port":2080}],
            "route":{"auto_detect_interface":false},
        }"#;
        fs::write(&path, original).unwrap();
        let mut preferences = Preferences::default();
        let before = preferences.network();
        let mut after = before.clone();
        after.tun = true;
        after.allow_lan = true;
        preferences.update_network(&before, &after, true).unwrap();
        let rendered = render_raw(&path, true, &preferences).unwrap();
        let value = super::super::parse_native_json(&rendered.bytes).unwrap();
        assert_eq!(value["inbounds"][0]["listen"], "0.0.0.0");
        assert_eq!(value["inbounds"][1]["type"], "tun");
        assert_eq!(value["route"]["auto_detect_interface"], false);
        assert_eq!(
            value["experimental"]["clash_api"]["external_controller"],
            "127.0.0.1:9090"
        );
        assert!(redact_config(original).is_ok());
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn raw_overlay_rejects_bad_route_shape_without_mutating_candidate() {
        let bytes = br#"{"route":"invalid"}"#;
        let mut preferences = Preferences::default();
        let before = preferences.network();
        let mut after = before.clone();
        after.tun = true;
        preferences.update_network(&before, &after, true).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.json");
        fs::write(&path, bytes).unwrap();
        assert!(render_raw(&path, false, &preferences).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn native_tun_options_survive_disable_enable_and_mixed_port_updates() {
        let bytes = br#"{
            // The external source is the baseline every time.
            "inbounds":[
                {"type":"mixed","listen":"127.0.0.1","listen_port":2080},
                {"type":"tun","tag":"site-tun","interface_name":"custom", "mtu":1403,"address":["198.18.4.1/30"],"auto_route":true}
            ],
            "experimental":{"clash_api":{"external_controller":"[::1]:9090","secret":"fixture"}}
        }"#;
        let mut preferences = Preferences::default();
        let compile = |prefs: &Preferences| {
            render_raw_bytes(bytes.to_vec(), ".".into(), false, prefs).unwrap()
        };
        let before = network_settings(&compile(&preferences), &preferences);
        assert_eq!(before.tun_addresses, ["198.18.4.1/30"]);
        let mut off = before.clone();
        off.tun = false;
        off.api_port = 9195;
        off.mixed_port = 2095;
        preferences.update_network(&before, &off, true).unwrap();
        let disabled = compile(&preferences);
        assert_eq!(network_settings(&disabled, &preferences).mixed_port, 2095);
        assert!(!network_settings(&disabled, &preferences).tun);

        let mut on = off.clone();
        on.tun = true;
        preferences.update_network(&off, &on, true).unwrap();
        let restored = super::super::parse_native_json(&compile(&preferences).bytes).unwrap();
        let original = super::super::parse_native_json(bytes).unwrap();
        assert_eq!(restored["inbounds"][1], original["inbounds"][1]);
        assert_eq!(restored["inbounds"][0]["listen_port"], 2095);
        assert_eq!(
            restored["experimental"]["clash_api"]["external_controller"],
            "[::1]:9195"
        );
        assert_eq!(restored["experimental"]["clash_api"]["secret"], "fixture");
        assert_eq!(preferences.mixed_port, 2080);
        assert_eq!(preferences.api_port, 9090);
    }

    #[test]
    fn raw_profile_without_mixed_inbound_accepts_existing_local_override() {
        let mut preferences = Preferences::default();
        let before = preferences.network();
        let mut after = before.clone();
        after.allow_lan = true;
        after.mixed_port = 2081;
        preferences.update_network(&before, &after, true).unwrap();
        let rendered = render_raw_bytes(
            br#"{"inbounds":[{"type":"socks","listen":"127.0.0.1","listen_port":1080}]}"#.to_vec(),
            ".".into(),
            false,
            &preferences,
        )
        .unwrap();
        assert!(!has_mixed(&rendered));
        let config = super::super::parse_native_json(&rendered.bytes).unwrap();
        assert_eq!(config["inbounds"][0]["listen_port"], 1080);
    }

    #[test]
    fn native_api_port_needs_no_default_mixed_listener_in_reserve() {
        let bytes = br#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:9090"}}}"#;
        let mut preferences = Preferences::default();
        let source = render_raw_bytes(bytes.to_vec(), ".".into(), false, &preferences).unwrap();
        let before = network_settings(&source, &preferences);
        assert_eq!(before.mixed_port, 0);
        let after = super::super::NetworkSettings {
            api_port: preferences.mixed_port,
            ..before.clone()
        };
        preferences.update_network(&before, &after, true).unwrap();
        let rendered = render_raw_bytes(bytes.to_vec(), ".".into(), false, &preferences).unwrap();
        assert_eq!(network_settings(&rendered, &preferences), after);
    }

    #[test]
    fn supported_kernel_stacks_and_ipv6_filtering_preserve_an_ipv4_address() {
        let mut preferences = Preferences {
            tun_stack: "gvisor".into(),
            ..Preferences::default()
        };
        assert_eq!(tun_inbound_base(&preferences)["stack"], "gvisor");
        preferences.kernel_version = super::super::KernelVersion::parse("1.15.0");
        assert!(tun_inbound_base(&preferences).get("stack").is_none());
        let mut tun = json!({"address":["198.18.0.1/30","fdfe:dcba:9876::1/126"]});
        filter_ipv6(&mut tun).unwrap();
        assert_eq!(tun["address"], json!(["198.18.0.1/30"]));
        assert!(filter_ipv6(&mut json!({"address":"fdfe::1/126"})).is_err());
        let before = preferences.network();
        let mut after = before.clone();
        after.tun_stack = "mixed".into();
        assert!(preferences.update_network(&before, &after, false).is_err());
    }

    fn templates() -> Templates {
        Templates {
            route: Template::Routing.default_value(),
            dns: Template::Dns.default_value(),
            inbounds: Template::Inbounds.default_value(),
        }
    }

    #[test]
    fn managed_uses_current_inbound_dns_and_reject_syntax() {
        let preferences = Preferences {
            allow_lan: true,
            tun: true,
            ..Preferences::default()
        };
        let profile = Profile {
            urltest: true,
            block_domains: vec!["example.invalid".into()],
            regions: vec![Region {
                name: "Area".into(),
                pattern: "^node".into(),
            }],
            ..Profile::default()
        };
        let data = compile(
            &preferences,
            &profile,
            templates(),
            vec![json!({"type":"socks","tag":"node","server":"127.0.0.1","server_port":1080})],
        )
        .unwrap();
        assert_eq!(data["inbounds"][0]["listen"], "0.0.0.0");
        assert_eq!(data["inbounds"][1]["address"][0], "172.19.0.1/30");
        assert_eq!(data["dns"]["servers"][0]["type"], "local");
        assert_eq!(data["dns"]["servers"][1]["type"], "https");
        assert_eq!(data["dns"]["final"], "remote");
        assert_eq!(data["route"]["default_domain_resolver"], "local");
        assert_eq!(data["route"]["rules"][0]["action"], "reject");
        assert_eq!(data["route"]["auto_detect_interface"], true);
        let proxy = data["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|outbound| outbound["tag"] == "proxy")
            .unwrap();
        assert_eq!(
            proxy["outbounds"],
            json!(["auto", "Area", "node", "direct"])
        );
    }

    #[test]
    fn managed_groups_exclude_non_proxy_candidates_and_preserve_dependencies() {
        let profile = Profile {
            urltest: true,
            regions: vec![Region {
                name: "All".into(),
                pattern: ".*".into(),
            }],
            ..Profile::default()
        };
        let nodes = vec![
            json!({"type":"vless","tag":"node-vless","detour":"local-direct"}),
            json!({"type":"selector","tag":"subscription-group","outbounds":["node-vless"]}),
            json!({"type":"urltest","tag":"subscription-auto","outbounds":["node-vless"]}),
            json!({"type":"direct","tag":"local-direct"}),
            json!({"type":"block","tag":"blocked"}),
            json!({"type":"dns","tag":"dns-out"}),
            json!({"type":"unrecognized","tag":"unknown-out"}),
        ];

        let config = compile(
            &Preferences::default(),
            &profile,
            templates(),
            nodes.clone(),
        )
        .unwrap();
        let outbounds = config["outbounds"].as_array().unwrap();
        let members = |group: &str| {
            &outbounds
                .iter()
                .find(|outbound| outbound["tag"] == group)
                .unwrap()["outbounds"]
        };
        assert_eq!(members("auto"), &json!(["node-vless"]));
        assert_eq!(members("All"), &json!(["node-vless"]));
        assert_eq!(
            members("proxy"),
            &json!(["auto", "All", "node-vless", "direct"])
        );
        assert_eq!(&outbounds[..nodes.len()], nodes.as_slice());
    }

    #[test]
    fn managed_groups_reject_an_import_without_proxy_candidates() {
        let nodes = vec![json!({"type":"direct","tag":"local-direct"})];
        let error = strategy(&Profile::default(), &Preferences::default(), &nodes).unwrap_err();
        assert!(error.to_string().contains("No usable proxy outbounds"));
    }

    #[test]
    fn legacy_dns_template_upgrades_to_encrypted_default() {
        let mut templates = templates();
        templates.dns = json!({
            "servers":[{"type":"local","tag":"local"}],
            "final":"local"
        });

        let data = compile(
            &Preferences::default(),
            &Profile::default(),
            templates,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(data["dns"]["final"], "remote");
        assert_eq!(data["dns"]["servers"][1]["server"], "8.8.8.8");
        assert_eq!(data["dns"]["servers"][1]["detour"], "proxy");
    }

    #[test]
    fn custom_dns_template_is_preserved() {
        let mut templates = templates();
        templates.dns = json!({
            "servers":[{"type":"local","tag":"office-dns"}],
            "final":"office-dns"
        });

        let data = compile(
            &Preferences::default(),
            &Profile::default(),
            templates,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(data["dns"]["final"], "office-dns");
        assert_eq!(data["dns"]["servers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn raw_api_injection_preserves_user_settings_and_redacts_preview() {
        let mut raw = json!({"outbounds":[{"type":"vless","uuid":"node-credential"}],
            "experimental":{"clash_api":{"secret":"private","external_controller":"127.0.0.1:9999"}}});
        inject_api(&mut raw, &Preferences::default()).unwrap();
        assert_eq!(
            raw["experimental"]["clash_api"]["external_controller"],
            "127.0.0.1:9999"
        );
        let preview = redact_config(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(preview.contains("[redacted]"));
        assert!(!preview.contains("private"));
        assert!(!preview.contains("node-credential"));
    }

    #[test]
    fn rejects_duplicate_tags_and_windows_reserved_names() {
        assert!(!valid_name("COM1"));
        assert!(!valid_name("../escape"));
        assert!(
            compile(
                &Preferences::default(),
                &Profile::default(),
                templates(),
                vec![json!({"type":"direct","tag":"direct"})]
            )
            .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "set BOXTUI_TEST_SING_BOX to an installed sing-box to check the compiled profile"]
    async fn subscribed_nodes_route_templates_and_tun_pass_real_kernel_check() {
        use crate::core::check_compiled;

        let executable = PathBuf::from(std::env::var_os("BOXTUI_TEST_SING_BOX").unwrap());
        let data = tempfile::tempdir().unwrap();
        let library = Library::new(data.path());
        library.init().unwrap();
        library.create("Integration").unwrap();
        let entries = library.list().unwrap();
        write_atomic(
            &entries[0].path,
            br#"
urltest = true
block_domains = ["blocked.example"]
[[regions]]
name = "Europe"
pattern = "^eu"
"#,
        )
        .unwrap();
        let mut sources = crate::sub::Store::default();
        sources
            .import_local("vless://8f23f390-ce4f-11ee-a506-0242ac120002@127.0.0.1:443?encryption=none#eu-local")
            .unwrap();
        let preferences = Preferences {
            tun: true,
            ..Preferences::default()
        };
        let rendered = library.render(&entries[0], &preferences, &sources).unwrap();
        check_compiled(executable, data.path().into(), rendered)
            .await
            .unwrap();
    }
}
