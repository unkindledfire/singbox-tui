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
                "final": "proxy"
            }),
            Self::Dns => json!({"servers":[{"type":"local","tag":"local"}],"final":"local"}),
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

    pub fn select(&self, name: Option<&str>) -> Result<()> {
        let selection = Selection {
            active: name.map(str::to_owned),
            runtime_only: name.is_none(),
        };
        let bytes = toml::to_string(&selection)?;
        write_atomic(&self.profiles.join(".active.toml"), bytes.as_bytes())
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
        let templates = Templates {
            route: self.read_template(Template::Routing)?,
            dns: self.read_template(Template::Dns)?,
            inbounds: self.read_template(Template::Inbounds)?,
        };
        let nodes = sources.active_outbounds(&profile.subscriptions)?;
        let value = compile(preferences, &profile, templates, nodes)?;
        Ok(Rendered {
            bytes: serde_json::to_vec_pretty(&value)?,
            working_dir: self.templates.clone(),
        })
    }

    fn read_template(&self, template: Template) -> Result<Value> {
        let name = template.filename();
        let path = self.templates.join(name);
        let bytes = fs::read(path).with_context(|| format!("Reading {name}"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("Invalid JSON in {name}"))
    }
}

fn valid_name(name: &str) -> bool {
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
    let mut bytes = fs::read(path).context("Reading raw configuration")?;
    if inject {
        let mut config = serde_json::from_slice(&bytes).context("Invalid raw JSON")?;
        inject_api(&mut config, preferences)?;
        bytes = serde_json::to_vec_pretty(&config)?;
    }
    Ok(Rendered {
        bytes,
        working_dir: path
            .parent()
            .context("Raw configuration has no parent directory")?
            .into(),
    })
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
        inbounds.push(tun_inbound(preferences));
    }

    let outbounds = strategy(profile, preferences, &nodes)?;
    nodes.extend(outbounds);
    let route = templates
        .route
        .as_object_mut()
        .context("route.json must be an object")?;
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
    let mut names = Vec::new();
    for node in nodes {
        let name = node["tag"]
            .as_str()
            .filter(|name| !name.is_empty())
            .context("Outbound tag is missing")?;
        ensure!(
            used.insert(name),
            "Duplicate or reserved outbound tag: {name}"
        );
        names.push(name);
    }
    let mut all = vec![json!({"type":"direct","tag":"direct"})];
    let mut choices = Vec::new();
    if profile.urltest && !names.is_empty() {
        all.push(json!({
            "type":"urltest","tag":"auto","outbounds":names,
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
        let matches: Vec<_> = names
            .iter()
            .copied()
            .filter(|name| pattern.is_match(name))
            .collect();
        if !matches.is_empty() {
            all.push(json!({"type":"selector","tag":region.name,"outbounds":matches}));
            choices.push(region.name.as_str());
        }
    }
    choices.extend(names);
    choices.push("direct");
    all.push(json!({"type":"selector","tag":"proxy","outbounds":choices}));
    Ok(all)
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
    let mut config: Value = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("Preview requires JSON without comments"))?;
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

pub fn toggle_raw(rendered: &mut Rendered, preferences: &Preferences, lan: bool) -> Result<()> {
    let mut config: Value =
        serde_json::from_slice(&rendered.bytes).context("Raw configuration must be JSON")?;
    if !lan && config["inbounds"].is_null() {
        config["inbounds"] = json!([]);
    }
    let inbounds = config["inbounds"]
        .as_array_mut()
        .context("Raw configuration has no inbound array")?;
    if lan {
        let mixed = inbounds
            .iter_mut()
            .find(|item| item["type"] == "mixed")
            .context("Raw configuration has no mixed inbound")?;
        mixed["listen"] = json!(if preferences.allow_lan {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        });
    } else if preferences.tun {
        if !inbounds.iter().any(|item| item["type"] == "tun") {
            inbounds.push(tun_inbound(preferences));
        }
        if preferences.tun_auto_route && config["route"]["auto_detect_interface"].is_null() {
            config["route"]["auto_detect_interface"] = json!(true);
        }
    } else {
        inbounds.retain(|item| item["type"] != "tun");
    }
    rendered.bytes = serde_json::to_vec_pretty(&config)?;
    Ok(())
}

fn tun_inbound(preferences: &Preferences) -> Value {
    json!({
        "type":"tun", "tag":"tun", "address":["172.19.0.1/30","fdfe:dcba:9876::1/126"],
        "stack": preferences.tun_stack, "mtu":preferences.tun_mtu, "auto_route":preferences.tun_auto_route
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            vec![json!({"type":"direct","tag":"node"})],
        )
        .unwrap();
        assert_eq!(data["inbounds"][0]["listen"], "0.0.0.0");
        assert_eq!(data["inbounds"][1]["address"][0], "172.19.0.1/30");
        assert_eq!(data["dns"]["servers"][0]["type"], "local");
        assert_eq!(data["route"]["rules"][0]["action"], "reject");
        assert_eq!(data["route"]["auto_detect_interface"], true);
        assert_eq!(
            data["outbounds"][4]["outbounds"],
            json!(["auto", "Area", "node", "direct"])
        );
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
