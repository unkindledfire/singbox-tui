mod format;
mod options;
#[cfg(test)]
mod tests;
mod uri;
mod yaml;

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::NamedTempFile;
use url::Url;

const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub subscriptions: Vec<Subscription>,
    pub local_nodes: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Subscription {
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub user_agent: Option<String>,
    pub proxy: Option<String>,
    pub refresh_minutes: Option<u64>,
    pub include: Option<String>,
    pub exclude: Option<String>,
    pub prefix: String,
    pub nodes: Vec<Value>,
    pub usage: Option<Usage>,
    pub updated_at: Option<u64>,
    #[serde(skip)]
    pub last_attempt: Option<u64>,
}

impl Default for Subscription {
    fn default() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            enabled: true,
            user_agent: None,
            proxy: None,
            refresh_minutes: None,
            include: None,
            exclude: None,
            prefix: String::new(),
            nodes: Vec::new(),
            usage: None,
            updated_at: None,
            last_attempt: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct Usage {
    pub upload: u64,
    pub download: u64,
    pub total: Option<u64>,
    pub expire: Option<u64>,
}

impl Usage {
    fn parse(header: &str) -> Option<Self> {
        let mut usage = Self::default();
        let mut found = false;
        for field in header.split(';') {
            let Some((key, value)) = field.trim().split_once('=') else {
                continue;
            };
            let Ok(value) = value.trim().parse() else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "upload" => usage.upload = value,
                "download" => usage.download = value,
                "total" => usage.total = (value != 0).then_some(value),
                "expire" => usage.expire = (value != 0).then_some(value),
                _ => continue,
            }
            found = true;
        }
        found.then_some(usage)
    }
}

impl Store {
    pub fn load(path: &Path) -> Result<Self> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("opening subscriptions"),
        };
        serde_json::from_reader(io::BufReader::new(file)).map_err(|error| {
            anyhow::anyhow!(
                "invalid subscriptions file at line {}, column {}",
                error.line(),
                error.column(),
            )
        })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .context("subscriptions path has no directory")?;
        let directory = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        fs::create_dir_all(directory).context("creating subscription directory")?;
        let mut temporary =
            NamedTempFile::new_in(directory).context("opening subscription snapshot")?;
        serde_json::to_writer_pretty(&mut temporary, self).context("encoding subscriptions")?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(path)
            .map_err(|error| error.error)
            .context("saving subscriptions")?;
        Ok(())
    }

    pub fn upsert(&mut self, index: Option<usize>, mut source: Subscription) -> Result<()> {
        source.name = source.name.trim().to_owned();
        source.url = source.url.trim().to_owned();
        ensure!(!source.name.is_empty(), "subscription name is empty");
        ensure!(
            self.subscriptions
                .iter()
                .enumerate()
                .all(|(i, item)| index == Some(i) || item.name != source.name),
            "subscription name is already in use"
        );
        source.validate()?;
        if let Some(index) = index {
            let existing = self
                .subscriptions
                .get_mut(index)
                .context("subscription no longer exists")?;
            if source.url == existing.url {
                source.nodes.clone_from(&existing.nodes);
                source.usage = existing.usage;
                source.updated_at = existing.updated_at;
                source.last_attempt = existing.last_attempt;
            } else {
                source.nodes.clear();
                source.usage = None;
                source.updated_at = None;
                source.last_attempt = None;
            }
            *existing = source;
        } else {
            self.subscriptions.push(source);
        }
        Ok(())
    }

    pub fn remove(&mut self, index: usize) -> Result<()> {
        ensure!(
            index < self.subscriptions.len(),
            "subscription no longer exists"
        );
        self.subscriptions.remove(index);
        Ok(())
    }

    pub fn insert_imported(&mut self, mut source: Subscription) -> Result<()> {
        let outbounds = source.outbounds()?;
        let tags: Vec<&str> = outbounds
            .iter()
            .filter_map(|node| node["tag"].as_str())
            .collect();
        let mut occupied =
            HashSet::from(["direct".to_owned(), "proxy".to_owned(), "auto".to_owned()]);
        occupied.extend(
            self.local_nodes
                .iter()
                .filter_map(|node| node["tag"].as_str().map(str::to_owned)),
        );
        occupied.extend(
            self.subscriptions
                .iter()
                .filter(|existing| existing.enabled)
                .filter_map(|existing| existing.outbounds().ok())
                .flatten()
                .filter_map(|node| node["tag"].as_str().map(str::to_owned)),
        );
        if tags.iter().any(|tag| occupied.contains(*tag)) {
            source.prefix = (1..)
                .map(|suffix| match suffix {
                    1 => format!("{}: ", source.name),
                    _ => format!("{} ({suffix}): ", source.name),
                })
                .find(|prefix| {
                    tags.iter()
                        .all(|tag| !occupied.contains(&format!("{prefix}{tag}")))
                })
                .context("could not assign imported outbound tags")?;
        }
        self.upsert(None, source)
    }

    pub fn import_local(&mut self, input: &str) -> Result<usize> {
        let nodes = format::parse(input)?;
        let count = nodes.len();
        self.local_nodes.extend(nodes);
        Ok(count)
    }

    pub async fn refresh(&mut self, index: usize) -> Result<()> {
        let source = self
            .subscriptions
            .get_mut(index)
            .context("subscription no longer exists")?;
        source.last_attempt = Some(timestamp());
        let (nodes, usage) = source.fetch().await?;
        source.nodes = nodes;
        source.usage = usage;
        source.updated_at = Some(timestamp());
        Ok(())
    }

    pub fn due(&self, now: u64) -> Vec<usize> {
        self.subscriptions
            .iter()
            .enumerate()
            .filter(|(_, item)| item.enabled && item.due(now))
            .map(|(index, _)| index)
            .collect()
    }

    pub fn active_outbounds(&self, selected: &[String]) -> Result<Vec<Value>> {
        let mut nodes = self.local_nodes.clone();
        for source in self.subscriptions.iter().filter(|source| {
            source.enabled && (selected.is_empty() || selected.contains(&source.name))
        }) {
            nodes.extend(source.outbounds()?);
        }
        let mut tags = HashSet::new();
        for node in &nodes {
            let tag = node["tag"].as_str().context("missing outbound tag")?;
            ensure!(
                tags.insert(tag),
                "duplicate outbound tag, set a subscription prefix or rename the node"
            );
        }
        Ok(nodes)
    }
}

impl Subscription {
    fn validate(&self) -> Result<()> {
        remote_url(&self.url, &["http", "https"]).context("invalid subscription address")?;
        if let Some(proxy) = &self.proxy {
            remote_url(proxy, &["http", "https", "socks5", "socks5h"])
                .context("invalid proxy address")?;
        }
        if let Some(agent) = &self.user_agent {
            reqwest::header::HeaderValue::from_str(agent)
                .context("invalid subscription user agent")?;
        }
        pattern(self.include.as_deref())?;
        pattern(self.exclude.as_deref())?;
        ensure!(
            !self.prefix.chars().any(char::is_control),
            "prefix contains a control character"
        );
        Ok(())
    }

    fn due(&self, now: u64) -> bool {
        self.refresh_minutes
            .filter(|&minutes| minutes > 0)
            .is_some_and(|minutes| {
                [self.updated_at, self.last_attempt]
                    .into_iter()
                    .flatten()
                    .max()
                    .is_none_or(|updated| now.saturating_sub(updated) >= minutes.saturating_mul(60))
            })
    }

    async fn fetch(&self) -> Result<(Vec<Value>, Option<Usage>)> {
        self.validate()?;
        let url = remote_url(&self.url, &["http", "https"])?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .referer(false)
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(5))
            .user_agent(
                self.user_agent
                    .as_deref()
                    .unwrap_or(concat!("boxtui/", env!("CARGO_PKG_VERSION"))),
            );
        if let Some(proxy) = &self.proxy {
            builder =
                builder.proxy(reqwest::Proxy::all(proxy).map_err(reqwest::Error::without_url)?);
        }
        let mut response = builder
            .build()?
            .get(url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            bail!("subscription endpoint returned HTTP {}", response.status());
        }
        let usage = response
            .headers()
            .get("subscription-userinfo")
            .and_then(|header| header.to_str().ok())
            .and_then(Usage::parse);
        if response
            .content_length()
            .is_some_and(|bytes| bytes > MAX_BODY as u64)
        {
            bail!("subscription exceeds the size limit");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                bytes.len() + chunk.len() <= MAX_BODY,
                "subscription exceeds the size limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let input =
            String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("subscription is not UTF-8"))?;
        let nodes = tokio::task::spawn_blocking(move || format::parse(&input))
            .await
            .context("subscription parser task failed")??;
        Ok((nodes, usage))
    }

    fn outbounds(&self) -> Result<Vec<Value>> {
        let include = pattern(self.include.as_deref())?;
        let exclude = pattern(self.exclude.as_deref())?;
        let kept = |tag: &str| {
            include.as_ref().is_none_or(|pattern| pattern.is_match(tag))
                && !exclude
                    .as_ref()
                    .is_some_and(|pattern| pattern.is_match(tag))
        };
        let mut tags = HashMap::new();
        for node in &self.nodes {
            let tag = node["tag"]
                .as_str()
                .context("missing subscription outbound tag")?;
            ensure!(
                tags.insert(tag, kept(tag).then(|| format!("{}{tag}", self.prefix)))
                    .is_none(),
                "duplicate outbound tag in subscription"
            );
        }

        let mut nodes = Vec::new();
        for node in &self.nodes {
            let tag = node["tag"]
                .as_str()
                .context("missing subscription outbound tag")?;
            let Some(Some(renamed)) = tags.get(tag) else {
                continue;
            };
            let mut node = node.clone();
            node["tag"] = Value::String(renamed.clone());
            rewrite_references(&mut node, &tags)?;
            nodes.push(node);
        }
        Ok(nodes)
    }
}

fn rewrite_references(node: &mut Value, tags: &HashMap<&str, Option<String>>) -> Result<()> {
    if let Some(detour) = node["detour"].as_str().and_then(|tag| tags.get(tag)) {
        node["detour"] = Value::String(
            detour
                .clone()
                .context("subscription filter excluded an outbound detour")?,
        );
    }
    if let Some(members) = node.get_mut("outbounds").and_then(Value::as_array_mut) {
        members.retain_mut(|member| {
            let Some(renamed) = member.as_str().and_then(|tag| tags.get(tag)) else {
                return true;
            };
            if let Some(renamed) = renamed {
                *member = Value::String(renamed.clone());
                true
            } else {
                false
            }
        });
        ensure!(
            !members.is_empty(),
            "subscription filter left a policy group empty"
        );
    }
    if let Some(default) = node["default"].as_str().and_then(|tag| tags.get(tag)) {
        if let Some(default) = default {
            node["default"] = Value::String(default.clone());
        } else {
            node.as_object_mut()
                .context("invalid subscription outbound")?
                .remove("default");
        }
    }
    Ok(())
}

fn pattern(input: Option<&str>) -> Result<Option<Regex>> {
    input
        .filter(|value| !value.is_empty())
        .map(|value| {
            Regex::new(value).map_err(|_| anyhow::anyhow!("invalid subscription filter regex"))
        })
        .transpose()
}

fn remote_url(input: &str, schemes: &[&str]) -> Result<Url> {
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("invalid URL"))?;
    ensure!(
        schemes.contains(&url.scheme()) && url.host().is_some(),
        "unsupported URL scheme or missing host"
    );
    Ok(url)
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
