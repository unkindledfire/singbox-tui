use std::{
    collections::HashMap,
    path::PathBuf,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::{
    fs::OpenOptions,
    io::AsyncWriteExt,
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

use crate::{
    clash_api,
    config::{
        Settings,
        profiles::{self, Entry, Library, Rendered},
        write_atomic,
    },
    core, platform,
    sub::{Store, Subscription},
};

pub use crate::config::profiles::Template;

pub enum Command {
    ImportSubscription { name: String, url: String },
    EditSubscription(usize),
    SaveSubscription { index: Option<usize>, text: String },
    RemoveSubscription(usize),
    ToggleSubscription(usize),
    RefreshSubscription(usize),
    ImportLocal(String),
    CreateProfile(String),
    EditProfile(usize),
    EditRaw(usize),
    ActivateProfile(usize),
    RemoveProfile(usize),
    Preview,
    EditTemplate(Template),
    EditSettings,
    EditorFinished,
    EditorFailed(String),
    ToggleLan,
    ToggleTun,
    ToggleSystemProxy,
    ToggleGithubMirror,
    CheckUpdate,
    InstallUpdate,
    Rollback,
    ExportLogs(String),
}

pub enum Event {
    Snapshot(Snapshot),
    Notice(Result<String, String>),
    Busy(Option<&'static str>),
    SubscriptionImported {
        name: String,
        message: String,
    },
    Form {
        title: String,
        text: String,
        index: Option<usize>,
    },
    Preview(String),
    EditFile(PathBuf),
}

#[derive(Default)]
pub struct Snapshot {
    pub subscriptions: Vec<SubscriptionSummary>,
    pub profiles: Vec<ProfileSummary>,
    pub active_profile: Option<String>,
    pub has_config: bool,
    pub data_dir: String,
    pub mixed_port: u16,
    pub api_port: u16,
    pub has_api_secret: bool,
    pub delay_url: String,
    pub refresh_seconds: u64,
    pub kernel: String,
    pub lan: bool,
    pub tun: bool,
    pub system_proxy: bool,
    pub local_nodes: usize,
    pub release: Option<String>,
    pub github_mirror: bool,
}

pub struct SubscriptionSummary {
    pub name: String,
    pub enabled: bool,
    pub nodes: usize,
    pub used: u64,
    pub total: Option<u64>,
    pub expire: Option<u64>,
}

pub struct ProfileSummary {
    pub name: String,
    pub active: bool,
    pub raw: bool,
}

struct Manager {
    settings: Settings,
    store: Store,
    store_path: PathBuf,
    library: Library,
    profiles: Vec<Entry>,
    active: Option<String>,
    rendered: Option<Rendered>,
    release: Option<platform::Release>,
    proxy: platform::SystemProxy,
    requests: mpsc::Sender<core::Command>,
    runtime: mpsc::Sender<clash_api::Command>,
    events: mpsc::Sender<Event>,
    editor: Option<Editing>,
    fetches: JoinSet<SubscriptionFetch>,
    refresh_times: HashMap<String, Instant>,
}

#[derive(Clone, Copy)]
enum Editing {
    Settings,
    Config,
}

struct SubscriptionFetch {
    kind: FetchKind,
    result: Result<Subscription>,
}

enum FetchCompletion {
    Imported { name: String, message: String },
    Refreshed(String),
}

enum FetchKind {
    Import(String),
    Refresh(Source),
}

#[derive(PartialEq, Eq)]
struct Source {
    name: String,
    url: String,
    user_agent: Option<String>,
    proxy: Option<String>,
}

impl From<&Subscription> for Source {
    fn from(subscription: &Subscription) -> Self {
        Self {
            name: subscription.name.clone(),
            url: subscription.url.clone(),
            user_agent: subscription.user_agent.clone(),
            proxy: subscription.proxy.clone(),
        }
    }
}

impl Source {
    fn matches(&self, item: &Subscription) -> bool {
        self.name == item.name
            && self.url == item.url
            && self.user_agent == item.user_agent
            && self.proxy == item.proxy
    }
}

pub async fn run(
    settings: Settings,
    mut commands: mpsc::Receiver<Command>,
    requests: mpsc::Sender<core::Command>,
    runtime: mpsc::Sender<clash_api::Command>,
    events: mpsc::Sender<Event>,
    attached: Option<Rendered>,
) -> Result<()> {
    let store_path = settings.data_dir.join("subscriptions.json");
    let store = Store::load(&store_path)?;
    let library = Library::new(&settings.data_dir);
    library.init()?;
    std::fs::create_dir_all(settings.data_dir.join("logs"))?;
    let mut profiles = library.list()?;
    let mut selected = if settings.explicit_config {
        None
    } else {
        library.active()?
    };
    if selected.is_none()
        && !settings.config_path.try_exists()?
        && profiles.is_empty()
        && !settings.explicit_config
    {
        library.create("Default")?;
        profiles = library.list()?;
        selected = Some("Default".into());
    }

    let mut manager = Manager {
        settings,
        store,
        store_path,
        library,
        profiles,
        active: None,
        rendered: attached,
        release: None,
        proxy: platform::SystemProxy::default(),
        requests,
        runtime,
        events,
        editor: None,
        fetches: JoinSet::new(),
        refresh_times: HashMap::new(),
    };
    if let Some(name) = selected {
        match manager.profiles.iter().position(|item| item.name == name) {
            Some(_) if manager.rendered.is_some() => manager.active = Some(name),
            Some(index) => {
                if let Err(error) = manager.activate(index).await {
                    manager.notice(Err(error)).await;
                }
            }
            None => {
                manager
                    .notice(Err(anyhow::anyhow!("Active profile is missing")))
                    .await
            }
        }
    }
    manager.snapshot().await;

    let mut tick = time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            request = commands.recv() => {
                let Some(request) = request else { break };
                let activity = match &request {
                    Command::ImportSubscription { .. } => Some("Importing subscription…"),
                    Command::ActivateProfile(_) | Command::EditorFinished => Some("Applying configuration…"),
                    Command::ToggleTun | Command::ToggleLan => Some("Updating network settings…"),
                    Command::CheckUpdate => Some("Checking for updates…"),
                    Command::InstallUpdate => Some("Updating sing-box…"),
                    Command::Rollback => Some("Rolling back configuration…"),
                    _ => None,
                };
                if activity.is_some() {
                    manager.send(Event::Busy(activity)).await;
                }
                match manager.dispatch(request).await {
                    Ok(Some(message)) => manager.notice(Ok(message)).await,
                    Err(error) => manager.notice(Err(error)).await,
                    Ok(None) => {}
                }
                manager.snapshot().await;
                manager.report_fetches().await;
            }
            completion = manager.fetches.join_next(), if !manager.fetches.is_empty() => {
                if let Some(completion) = completion {
                    let result = completion
                        .context("Subscription fetch task failed")
                        .and_then(|fetch| manager.complete_fetch(fetch));
                    manager.snapshot().await;
                    match result {
                        Ok(FetchCompletion::Imported { name, message }) => {
                            let message = redact_log(&message, &manager.settings.preferences.api_secret);
                            manager.send(Event::SubscriptionImported { name, message: message.clone() }).await;
                            manager.log_notice(&format!("INFO {message}\n")).await;
                        }
                        Ok(FetchCompletion::Refreshed(message)) => manager.notice(Ok(message)).await,
                        Err(error) => manager.notice(Err(error)).await,
                    }
                    manager.report_fetches().await;
                }
            }
            _ = tick.tick() => {
                for index in manager.store.due(unix_now()) {
                    if manager.fetches.len() >= 4 {
                        break;
                    }
                    let name = &manager.subscription(index)?.name;
                    if manager.refresh_times.get(name).is_none_or(|time| time.elapsed() >= Duration::from_secs(60)) {
                        manager.refresh(index)?;
                    }
                }
                if !manager.fetches.is_empty() {
                    manager.report_fetches().await;
                }
            }
        }
    }
    Ok(())
}

impl Manager {
    async fn dispatch(&mut self, request: Command) -> Result<Option<String>> {
        let message = match request {
            Command::ImportSubscription { name, url } => {
                self.import_subscription(name, url)?;
                return Ok(None);
            }
            Command::EditSubscription(index) => {
                let form = SubscriptionForm::from(self.subscription(index)?);
                self.form(Some(index), form).await?;
                return Ok(None);
            }
            Command::SaveSubscription { index, text } => {
                let form: SubscriptionForm = toml::from_str(&text)
                    .map_err(|_| anyhow::anyhow!("Invalid subscription TOML"))?;
                let mut updated = self.store.clone();
                updated.upsert(index, form.into())?;
                self.persist(updated)?;
                if let Some(index) = index.or_else(|| self.store.subscriptions.len().checked_sub(1))
                    && self.subscription(index)?.enabled
                    && let Err(error) = self.refresh(index)
                {
                    self.notice(Err(error)).await;
                }
                "Subscription saved".into()
            }
            Command::RemoveSubscription(index) => {
                let mut updated = self.store.clone();
                updated.remove(index)?;
                self.persist(updated)?;
                "Subscription removed".into()
            }
            Command::ToggleSubscription(index) => {
                let mut updated = self.store.clone();
                let subscription = updated
                    .subscriptions
                    .get_mut(index)
                    .context("Subscription is missing")?;
                subscription.enabled = !subscription.enabled;
                self.persist(updated)?;
                "Subscription updated".into()
            }
            Command::RefreshSubscription(index) => {
                self.refresh(index)?;
                return Ok(None);
            }
            Command::ImportLocal(text) => {
                let mut updated = self.store.clone();
                let count = updated.import_local(&text)?;
                self.persist(updated)?;
                format!("Imported {count} local outbounds")
            }
            Command::CreateProfile(name) => {
                self.library.create(&name)?;
                self.profiles = self.library.list()?;
                "Profile created".into()
            }
            Command::EditProfile(index) => {
                let file = self.entry(index)?.path.clone();
                self.edit(file, Editing::Config).await;
                return Ok(None);
            }
            Command::EditRaw(index) => {
                let entry = self.entry(index)?;
                let file = entry
                    .raw_path(&entry.read()?)
                    .context("This profile has no raw_config")?;
                self.edit(file, Editing::Config).await;
                return Ok(None);
            }
            Command::ActivateProfile(index) => {
                self.activate(index).await?;
                "Profile applied".into()
            }
            Command::RemoveProfile(index) => {
                let entry = self.entry(index)?;
                ensure!(
                    self.active.as_deref() != Some(&entry.name),
                    "Switch away from the active profile first"
                );
                std::fs::remove_file(&entry.path)?;
                self.profiles = self.library.list()?;
                "Profile removed".into()
            }
            Command::Preview => {
                let rendered = self.render_active()?;
                self.send(Event::Preview(profiles::redact_config(&rendered.bytes)?))
                    .await;
                return Ok(None);
            }
            Command::EditTemplate(template) => {
                self.edit(
                    self.library.templates.join(template.filename()),
                    Editing::Config,
                )
                .await;
                return Ok(None);
            }
            Command::EditSettings => {
                self.edit(self.settings.settings_path.clone(), Editing::Settings)
                    .await;
                return Ok(None);
            }
            Command::EditorFinished => {
                if let Some(editing) = self.editor.take() {
                    self.editor_finished(editing).await?;
                }
                "Edits loaded".into()
            }
            Command::EditorFailed(error) => {
                self.editor = None;
                anyhow::bail!("{error}");
            }
            Command::ToggleLan => {
                self.toggle_network(true).await?;
                "LAN setting applied".into()
            }
            Command::ToggleTun => {
                self.toggle_network(false).await?;
                "TUN setting applied".into()
            }
            Command::ToggleSystemProxy => {
                let (mixed_port, _, _) = self.network();
                if let Some(commands) = self.proxy.set(mixed_port, !self.proxy.enabled())? {
                    self.send(Event::Preview(commands)).await;
                    return Ok(Some("Shell proxy commands generated".into()));
                }
                "System proxy setting updated".into()
            }
            Command::ToggleGithubMirror => {
                let enabled = !self.settings.preferences.github_mirror;
                self.settings.preferences.github_mirror = enabled;
                if let Err(error) = self.settings.save_preferences() {
                    self.settings.preferences.github_mirror = !enabled;
                    return Err(error.context("Saving GitHub download mirror preference"));
                }
                if enabled {
                    "Enabled v4.gh-proxy.org for sing-box downloads".into()
                } else {
                    "Using official GitHub links for sing-box downloads".into()
                }
            }
            Command::CheckUpdate => {
                let release = self.check_kernel_release().await?;
                format!("Latest stable: {}", release.version)
            }
            Command::InstallUpdate => {
                let release = self.check_kernel_release().await?.clone();
                let directory = self.settings.data_dir.join("bin");
                let path = release.install_path(&directory);
                let path = if self.settings.sing_box.as_deref() == Some(path.as_path())
                    && path.try_exists()?
                {
                    path
                } else {
                    let mirror = self.settings.preferences.github_mirror;
                    let source = if mirror { " via v4.gh-proxy.org" } else { "" };
                    self.notice(Ok(format!(
                        "Downloading sing-box {}{source}…",
                        release.version
                    )))
                    .await;
                    platform::install(
                        &release,
                        &directory,
                        self.settings.preferences.download_proxy.as_deref(),
                        mirror,
                    )
                    .await?
                };
                core::verify_kernel(&path).await?;
                let initial_profile = self.initial_kernel_profile()?;
                self.notice(Ok(format!("Starting sing-box {}…", release.version)))
                    .await;
                let (reply, result) = oneshot::channel();
                self.requests
                    .send(core::Command::ActivateExecutable {
                        path: path.clone(),
                        config: initial_profile.as_ref().map(|(_, config)| config.clone()),
                        reply,
                    })
                    .await?;
                result.await.context("Kernel controller disconnected")??;

                let saved_kernel = self.settings.save_kernel(path.clone());
                self.settings.sing_box = Some(path);
                let saved_profile = if let Some((name, config)) = initial_profile {
                    let saved = self.library.select(Some(&name));
                    self.active = Some(name);
                    self.rendered = Some(config);
                    saved
                } else {
                    Ok(())
                };
                saved_kernel.context("sing-box is running, but its path could not be saved")?;
                saved_profile.context("sing-box is running, but the profile could not be saved")?;
                format!(
                    "Kernel installed and running (sing-box {})",
                    release.version
                )
            }
            Command::Rollback => {
                let (reply, result) = oneshot::channel();
                self.requests.send(core::Command::Rollback(reply)).await?;
                result.await.context("Kernel controller disconnected")??;
                self.rendered = None;
                self.active = None;
                self.library.select(None)?;
                self.settings.config_path = self.settings.runtime_dir.join("config.json");
                "Previous configuration restored".into()
            }
            Command::ExportLogs(text) => {
                let path = self
                    .settings
                    .data_dir
                    .join("logs")
                    .join(format!("kernel-{}.log", unix_now()));
                let text = redact_log(&text, &self.settings.preferences.api_secret);
                write_atomic(&path, text.as_bytes())?;
                format!("Exported {}", path.display())
            }
        };
        Ok(Some(message))
    }

    async fn check_kernel_release(&mut self) -> Result<&platform::Release> {
        self.notice(Ok(
            "Checking for the latest official sing-box release…".into()
        ))
        .await;
        let release = platform::latest(self.settings.preferences.download_proxy.as_deref()).await?;
        Ok(self.release.insert(release))
    }

    fn initial_kernel_profile(&mut self) -> Result<Option<(String, Rendered)>> {
        if self.active.is_some()
            || self.settings.explicit_config
            || self.settings.config_path.try_exists()?
        {
            return Ok(None);
        }

        let is_default = |entry: &Entry| entry.name.eq_ignore_ascii_case("Default");
        if !self.profiles.iter().any(is_default) {
            self.library.create("Default")?;
            self.profiles = self.library.list()?;
        }
        let entry = self
            .profiles
            .iter()
            .find(|entry| is_default(entry))
            .context("Default profile is missing")?;
        let config = self
            .library
            .render(entry, &self.settings.preferences, &self.store)?;
        Ok(Some((entry.name.clone(), config)))
    }

    fn persist(&mut self, updated: Store) -> Result<()> {
        updated.save(&self.store_path)?;
        self.store = updated;
        Ok(())
    }

    fn import_subscription(&mut self, name: String, url: String) -> Result<()> {
        let mut store = Store::default();
        store.upsert(
            None,
            Subscription {
                name,
                url,
                ..Subscription::default()
            },
        )?;
        let name = store.subscriptions[0].name.clone();
        ensure!(
            !self
                .store
                .subscriptions
                .iter()
                .any(|item| item.name == name),
            "Subscription name is already in use"
        );
        self.fetch(store, FetchKind::Import(name))
    }

    fn refresh(&mut self, index: usize) -> Result<()> {
        let subscription = self.subscription(index)?.clone();
        ensure!(
            subscription.enabled,
            "Enable this subscription before refreshing"
        );
        let source = Source::from(&subscription);
        let name = subscription.name.clone();
        let store = Store {
            subscriptions: vec![subscription],
            ..Store::default()
        };
        self.fetch(store, FetchKind::Refresh(source))?;
        self.refresh_times.insert(name, Instant::now());
        Ok(())
    }

    fn fetch(&mut self, mut store: Store, kind: FetchKind) -> Result<()> {
        ensure!(self.fetches.len() < 4, "Subscription fetches are busy");
        self.fetches.spawn(async move {
            let result = store.refresh(0).await.and_then(|()| {
                store
                    .subscriptions
                    .pop()
                    .context("Fetched subscription is missing")
            });
            SubscriptionFetch { kind, result }
        });
        Ok(())
    }

    async fn report_fetches(&self) {
        self.send(Event::Busy(
            (!self.fetches.is_empty()).then_some("Fetching subscriptions…"),
        ))
        .await;
    }

    fn complete_fetch(&mut self, fetch: SubscriptionFetch) -> Result<FetchCompletion> {
        match fetch.kind {
            FetchKind::Import(name) => fetch
                .result
                .and_then(|subscription| self.complete_import(subscription))
                .with_context(|| format!("Could not import subscription {name}"))
                .map(|message| FetchCompletion::Imported { name, message }),
            FetchKind::Refresh(source) => self
                .complete_refresh(source, fetch.result?)
                .map(FetchCompletion::Refreshed),
        }
    }

    fn complete_import(&mut self, subscription: Subscription) -> Result<String> {
        let name = &subscription.name;
        let count = subscription.nodes.len();
        let label = if count == 1 { "node" } else { "nodes" };
        let message = format!("Imported {name} · {count} {label}");
        let mut updated = self.store.clone();
        updated.insert_imported(subscription)?;
        self.persist(updated)?;
        Ok(message)
    }

    fn complete_refresh(&mut self, source: Source, subscription: Subscription) -> Result<String> {
        let mut updated = self.store.clone();
        if let Some(current) = updated
            .subscriptions
            .iter_mut()
            .find(|item| item.enabled && source.matches(item))
            && current.updated_at <= subscription.updated_at
        {
            current.usage = subscription.usage;
            current.nodes = subscription.nodes;
            current.updated_at = subscription.updated_at;
            let message = format!(
                "{} refreshed · {} outbounds",
                current.name,
                current.nodes.len()
            );
            self.persist(updated)?;
            return Ok(message);
        }
        Ok("Subscription refresh completed".into())
    }

    fn subscription(&self, index: usize) -> Result<&Subscription> {
        self.store
            .subscriptions
            .get(index)
            .context("Subscription is missing")
    }

    fn entry(&self, index: usize) -> Result<&Entry> {
        self.profiles.get(index).context("Profile is missing")
    }

    fn active_entry(&self) -> Result<Option<&Entry>> {
        match &self.active {
            Some(name) => self
                .profiles
                .iter()
                .find(|entry| &entry.name == name)
                .context("Active profile is missing")
                .map(Some),
            None => Ok(None),
        }
    }

    fn render_active(&self) -> Result<Rendered> {
        match self.active_entry()? {
            Some(entry) => self
                .library
                .render(entry, &self.settings.preferences, &self.store),
            None => profiles::render_raw(
                &self.settings.config_path,
                false,
                &self.settings.preferences,
            ),
        }
    }

    async fn activate(&mut self, index: usize) -> Result<()> {
        let entry = self.entry(index)?;
        let name = entry.name.clone();
        let rendered = self
            .library
            .render(entry, &self.settings.preferences, &self.store)?;
        self.apply(rendered).await?;
        self.library.select(Some(&name))?;
        self.active = Some(name);
        Ok(())
    }

    async fn apply(&mut self, rendered: Rendered) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.requests
            .send(core::Command::Apply(rendered.clone(), reply))
            .await?;
        result.await.context("Kernel controller disconnected")??;
        self.rendered = Some(rendered);
        Ok(())
    }

    async fn toggle_network(&mut self, lan: bool) -> Result<()> {
        let old = self.settings.preferences.clone();
        let (_, live_lan, live_tun) = self.network();
        let mut preferences = old.clone();
        if lan {
            preferences.allow_lan = !live_lan;
        } else {
            preferences.tun = !live_tun;
            if preferences.tun {
                platform::check_tun()?;
            }
        }
        let rendered = match self.active_entry()? {
            Some(entry) if entry.read()?.raw_config.is_none() => {
                self.library.render(entry, &preferences, &self.store)?
            }
            _ => {
                let mut config = match &self.rendered {
                    Some(rendered) => rendered.clone(),
                    None => self.render_active()?,
                };
                profiles::toggle_raw(&mut config, &preferences, lan)?;
                config
            }
        };
        self.apply(rendered).await?;
        self.settings.preferences = preferences;
        if let Err(error) = self.settings.save_preferences() {
            self.settings.preferences = old;
            return Err(error);
        }
        Ok(())
    }

    async fn edit(&mut self, path: PathBuf, editing: Editing) {
        self.editor = Some(editing);
        self.send(Event::EditFile(path)).await;
    }

    async fn editor_finished(&mut self, editing: Editing) -> Result<()> {
        if matches!(editing, Editing::Settings) {
            let mut settings = self.settings.clone();
            settings.reload()?;
            if let Some(path) = &settings.sing_box {
                core::verify_kernel(path).await?;
            }
            self.requests
                .send(core::Command::SetExecutable(settings.sing_box.clone()))
                .await?;
            self.runtime
                .send(clash_api::Command::Configure(runtime_options(&settings)))
                .await?;
            self.settings = settings;
        }
        self.profiles = self.library.list()?;
        if self.active.is_some() || self.settings.config_path.try_exists()? {
            let rendered = self.render_active()?;
            self.apply(rendered).await?;
        }
        Ok(())
    }

    async fn form(&self, index: Option<usize>, form: SubscriptionForm) -> Result<()> {
        let text = toml::to_string_pretty(&form)?;
        let title = if index.is_some() {
            "Edit subscription"
        } else {
            "Add subscription"
        };
        self.send(Event::Form {
            title: title.into(),
            text,
            index,
        })
        .await;
        Ok(())
    }

    fn network(&self) -> (u16, bool, bool) {
        let preferences = &self.settings.preferences;
        let default = (
            preferences.mixed_port,
            preferences.allow_lan,
            preferences.tun,
        );
        let config = self
            .rendered
            .as_ref()
            .and_then(|rendered| serde_json::from_slice::<serde_json::Value>(&rendered.bytes).ok())
            .or_else(|| {
                let bytes = std::fs::read(&self.settings.config_path).ok()?;
                serde_json::from_slice(&bytes).ok()
            });
        let Some(config) = config else { return default };
        let Some(inbounds) = config["inbounds"].as_array() else {
            return default;
        };
        let mixed = inbounds.iter().find(|inbound| inbound["type"] == "mixed");
        let port = mixed
            .and_then(|inbound| inbound["listen_port"].as_u64())
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or(preferences.mixed_port);
        let lan = mixed
            .is_some_and(|inbound| matches!(inbound["listen"].as_str(), Some("0.0.0.0" | "::")));
        let tun = inbounds.iter().any(|item| item["type"] == "tun");
        (port, lan, tun)
    }

    async fn snapshot(&self) {
        let preferences = &self.settings.preferences;
        let (mixed_port, lan, tun) = self.network();
        let subscriptions = self
            .store
            .subscriptions
            .iter()
            .map(|item| {
                let mut summary = SubscriptionSummary {
                    name: item.name.clone(),
                    enabled: item.enabled,
                    nodes: item.nodes.len(),
                    used: 0,
                    total: None,
                    expire: None,
                };
                if let Some(usage) = &item.usage {
                    summary.used = usage.upload.saturating_add(usage.download);
                    summary.total = usage.total;
                    summary.expire = usage.expire;
                }
                summary
            })
            .collect();
        let profiles = self
            .profiles
            .iter()
            .map(|entry| ProfileSummary {
                name: entry.name.clone(),
                active: self.active.as_ref() == Some(&entry.name),
                raw: entry
                    .read()
                    .is_ok_and(|profile| profile.raw_config.is_some()),
            })
            .collect();
        self.send(Event::Snapshot(Snapshot {
            subscriptions,
            profiles,
            active_profile: self.active.clone(),
            has_config: self.rendered.is_some() || self.settings.config_path.is_file(),
            data_dir: self.settings.data_dir.display().to_string(),
            mixed_port,
            api_port: preferences.api_port,
            has_api_secret: !preferences.api_secret.is_empty(),
            delay_url: redact_log(&preferences.delay_url, &preferences.api_secret),
            refresh_seconds: preferences.refresh_seconds,
            kernel: self
                .settings
                .sing_box
                .as_ref()
                .map_or_else(|| "PATH".into(), |path| path.display().to_string()),
            lan,
            tun,
            system_proxy: self.proxy.enabled(),
            local_nodes: self.store.local_nodes.len(),
            release: self.release.as_ref().map(|release| release.version.clone()),
            github_mirror: preferences.github_mirror,
        }))
        .await;
    }

    async fn send(&self, event: Event) {
        let _ = self.events.send(event).await;
    }

    async fn notice(&self, result: Result<String>) {
        let result = result.map_err(|error| format!("{error:#}"));
        let secret = &self.settings.preferences.api_secret;
        let result = result
            .map(|text| redact_log(&text, secret))
            .map_err(|text| redact_log(&text, secret));
        let entry = match &result {
            Ok(text) => format!("INFO {text}\n"),
            Err(text) => format!("ERROR {text}\n"),
        };
        self.log_notice(&entry).await;
        self.send(Event::Notice(result)).await;
    }

    async fn log_notice(&self, entry: &str) {
        let path = self.settings.data_dir.join("logs").join("boxtui.log");
        if let Ok(mut log) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
        {
            let _ = log.write_all(entry.as_bytes()).await;
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct SubscriptionForm {
    name: String,
    url: String,
    enabled: bool,
    user_agent: Option<String>,
    proxy: Option<String>,
    refresh_minutes: Option<u64>,
    include: Option<String>,
    exclude: Option<String>,
    prefix: String,
}

impl From<&Subscription> for SubscriptionForm {
    fn from(item: &Subscription) -> Self {
        Self {
            name: item.name.clone(),
            url: item.url.clone(),
            enabled: item.enabled,
            user_agent: item.user_agent.clone(),
            proxy: item.proxy.clone(),
            refresh_minutes: item.refresh_minutes,
            include: item.include.clone(),
            exclude: item.exclude.clone(),
            prefix: item.prefix.clone(),
        }
    }
}

impl From<SubscriptionForm> for Subscription {
    fn from(form: SubscriptionForm) -> Self {
        Self {
            name: form.name,
            url: form.url,
            enabled: form.enabled,
            user_agent: form.user_agent,
            proxy: form.proxy,
            refresh_minutes: form.refresh_minutes,
            include: form.include,
            exclude: form.exclude,
            prefix: form.prefix,
            ..Default::default()
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn runtime_options(settings: &Settings) -> clash_api::Options {
    clash_api::Options {
        delay_url: settings.preferences.delay_url.clone(),
        refresh: Duration::from_secs(settings.preferences.refresh_seconds),
    }
}

pub(crate) fn redact_log(text: &str, secret: &str) -> String {
    static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)[a-z][a-z0-9+.-]*://[^\s"'<>]+|\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b"#,
        )
        .unwrap()
    });
    let scrubbed = SENSITIVE.replace_all(text, |captures: &regex::Captures<'_>| {
        let url = &captures[0];
        match url::Url::parse(url) {
            Ok(parsed)
                if matches!(parsed.scheme(), "http" | "https")
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.query().is_none()
                    && parsed.fragment().is_none() =>
            {
                url.to_string()
            }
            Ok(url) if matches!(url.scheme(), "http" | "https") => {
                format!(
                    "{}://{}/…",
                    url.scheme(),
                    url.host_str().unwrap_or_default()
                )
            }
            _ => "[redacted]".to_owned(),
        }
    });
    if secret.is_empty() {
        scrubbed.into_owned()
    } else {
        scrubbed.replace(secret, "[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn imports_subscriptions_without_blocking_and_preserves_store_on_failure() -> Result<()> {
        use tokio::{io::AsyncReadExt, net::TcpListener};

        let directory = tempfile::tempdir()?;
        let data_dir = directory.path().to_owned();
        let (requests, _kernel) = mpsc::channel(1);
        let (runtime, _api) = mpsc::channel(1);
        let (commands, command_rx) = mpsc::channel(8);
        let (events, mut event_rx) = mpsc::channel(32);
        let settings = Settings {
            sing_box: None,
            config_path: data_dir.join("raw.json"),
            runtime_dir: data_dir.join("runtime"),
            data_dir: data_dir.clone(),
            settings_path: data_dir.join("settings.toml"),
            explicit_config: true,
            preferences: Default::default(),
        };
        let preferences = settings.preferences.clone();
        let library = Library::new(&data_dir);
        library.init()?;
        library.create("Fixture")?;
        let store_path = data_dir.join("subscriptions.json");
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (started, loading) = oneshot::channel();
        let (respond, response) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut gate = Some((started, response));
            for (status, body) in [
                ("200 OK", r#"[{"type":"direct","tag":"imported-node"}]"#),
                ("200 OK", "{}"),
                ("503 Service Unavailable", ""),
            ] {
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut bytes = [0; 1024];
                    let count = socket.read(&mut bytes).await?;
                    ensure!(count > 0, "Incomplete fixture HTTP request");
                    request.extend_from_slice(&bytes[..count]);
                }
                if let Some((started, response)) = gate.take() {
                    started.send(()).unwrap();
                    response.await?;
                }
                let reply = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\
                     Subscription-UserInfo: upload=2; download=3; total=9; expire=2000000000\r\n\r\n{body}",
                    body.len(),
                );
                socket.write_all(reply.as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let manager = tokio::spawn(run(settings, command_rx, requests, runtime, events, None));
        let import = |name: &str| Command::ImportSubscription {
            name: name.to_owned(),
            url: format!(" http://{address}/subscription?fixture-token=hidden "),
        };
        commands.send(import(" Fixture source ")).await?;
        time::timeout(Duration::from_secs(5), loading).await??;
        assert!(!store_path.exists());
        commands
            .send(Command::CreateProfile("While downloading".into()))
            .await?;
        assert_eq!(
            next_notice(&mut event_rx).await,
            Ok("Profile created".into())
        );
        respond.send(()).unwrap();

        let mut imported = None;
        loop {
            match next_event(&mut event_rx).await {
                Event::Snapshot(snapshot) if !snapshot.subscriptions.is_empty() => {
                    imported = snapshot.subscriptions.into_iter().next();
                }
                Event::SubscriptionImported { name, message } => {
                    assert_eq!(name, "Fixture source");
                    assert_eq!(message, "Imported Fixture source · 1 node");
                    break;
                }
                _ => {}
            }
        }
        let imported = imported.expect("subscription snapshot precedes the notice");
        assert_eq!(imported.name, "Fixture source");
        assert_eq!(imported.nodes, 1);
        assert_eq!(imported.used, 5);
        assert_eq!(imported.total, Some(9));
        assert_eq!(imported.expire, Some(2_000_000_000));

        let saved = std::fs::read(&store_path)?;
        let store = Store::load(&store_path)?;
        assert_eq!(
            store.subscriptions[0].url,
            format!("http://{address}/subscription?fixture-token=hidden")
        );
        assert!(store.subscriptions[0].updated_at.is_some());
        let entry = library
            .list()?
            .into_iter()
            .find(|entry| entry.name == "Fixture")
            .unwrap();
        let rendered = library.render(&entry, &preferences, &store)?;
        let config: serde_json::Value = serde_json::from_slice(&rendered.bytes)?;
        assert_eq!(config["outbounds"][0]["tag"], "imported-node");

        for (name, reason) in [
            ("Unparseable", "JSON config has no outbounds array"),
            ("Unavailable", "503 Service Unavailable"),
            ("Fixture source", "Subscription name is already in use"),
        ] {
            commands.send(import(name)).await?;
            let error = next_notice(&mut event_rx).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("fixture-token"));
            assert_eq!(std::fs::read(&store_path)?, saved);
        }
        server.await??;
        drop(commands);
        manager.await??;
        Ok(())
    }

    async fn next_event(events: &mut mpsc::Receiver<Event>) -> Event {
        time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("manager event timed out")
            .expect("manager events closed")
    }

    async fn next_notice(events: &mut mpsc::Receiver<Event>) -> Result<String, String> {
        loop {
            if let Event::Notice(result) = next_event(events).await {
                return result;
            }
        }
    }

    #[test]
    fn forms_never_embed_cached_nodes() {
        let original = Subscription {
            name: "source".into(),
            nodes: vec![serde_json::json!({"uuid":"credential"})],
            ..Default::default()
        };
        let form = toml::to_string(&SubscriptionForm::from(&original)).unwrap();
        assert!(!form.contains("credential"));
        assert_eq!(
            Subscription::from(toml::from_str::<SubscriptionForm>(&form).unwrap()).name,
            "source"
        );
    }

    #[test]
    fn diagnostic_export_scrubs_urls_uuids_and_configured_secret() {
        let source = "https://user:password@example.com/private?q=value 11111111-2222-3333-4444-555555555555 test-secret";
        let redacted = redact_log(source, "test-secret");
        for value in ["password", "private", "value", "11111111", "test-secret"] {
            assert!(!redacted.contains(value));
        }
        assert!(redacted.contains("example.com"));
    }
}
