use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs::OpenOptions,
    io::AsyncWriteExt,
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{self, MissedTickBehavior},
};

use crate::core::ownership::{ExternalService, external_service};
use crate::{
    clash_api,
    config::{
        NetworkSettings, Settings,
        profiles::{self, Entry, Library, Rendered},
        write_atomic,
    },
    core, platform,
    sub::{OutboundCounts, Store, Subscription},
};

pub use crate::config::profiles::Template;
mod quick_import;
pub use quick_import::QuickImportState;
use quick_import::{QuickImport, QuickImportRequest};

pub enum Command {
    QuickImport {
        url: String,
        name: Option<String>,
    },
    QuickInstallKernel,
    QuickResume,
    QuickCancel,
    ImportSubscription {
        name: String,
        url: String,
    },
    EditSubscription(usize),
    SaveSubscription {
        index: Option<usize>,
        text: String,
    },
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
    EditConfigSource,
    EditorFinished,
    EditorFailed(String),
    ToggleLan,
    ToggleTun(Box<NetworkSettings>),
    SetNetwork {
        expected: Box<NetworkSettings>,
        next: Box<NetworkSettings>,
    },
    Diagnose,
    ExportDiagnostic(String),
    TogglePrivacy,
    ToggleSystemProxy,
    ToggleGithubMirror,
    CheckUpdate,
    InstallUpdate,
    Rollback,
    ExportLogs(String),
}

pub enum Event {
    Snapshot(Box<Snapshot>),
    Failure(crate::diagnostic::Diagnostic),
    Notice(Result<String, String>),
    Busy(Option<&'static str>),
    QuickImport(QuickImportState),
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
    Diagnostic(String),
    EditFile(PathBuf),
}

#[derive(Default)]
pub struct Snapshot {
    pub subscriptions: Vec<SubscriptionSummary>,
    pub profiles: Vec<ProfileSummary>,
    pub active_profile: Option<String>,
    pub has_config: bool,
    pub native_source: Option<PathBuf>,
    pub data_dir: String,
    pub controller: Option<crate::config::summary::Controller>,
    pub delay_url: String,
    pub refresh_seconds: u64,
    pub kernel: String,
    pub system_proxy: bool,
    pub local_nodes: usize,
    pub release: Option<String>,
    pub github_mirror: bool,
    pub network: NetworkSettings,
    pub privacy_mask: bool,
    pub kernel_available: bool,
    pub quick_pending: bool,
    pub quick_target: String,
}

#[derive(Default)]
pub struct SubscriptionSummary {
    pub name: String,
    pub enabled: bool,
    pub nodes: usize,
    pub groups: usize,
    pub builtins: usize,
    pub unknown: usize,
    pub filter_error: bool,
    pub used: Option<u64>,
    pub total: Option<u64>,
    pub expire: Option<u64>,
    pub updated_at: Option<u64>,
    pub needs_validation: bool,
}

#[derive(Default)]
pub struct ProfileSummary {
    pub name: String,
    pub active: bool,
    pub raw: bool,
    pub path: PathBuf,
    pub details: Option<ProfileDetails>,
}

pub struct ProfileDetails {
    pub subscriptions: Vec<String>,
    pub nodes: Option<usize>,
    pub routing: &'static str,
    pub dns: &'static str,
    pub inbounds: String,
}

impl From<&Subscription> for SubscriptionSummary {
    fn from(source: &Subscription) -> Self {
        let counts = source.outbound_counts();
        let filter_error = counts.is_err();
        let counts = counts.unwrap_or_default();
        Self {
            name: source.name.clone(),
            enabled: source.enabled,
            nodes: counts.proxies,
            groups: counts.groups,
            builtins: counts.builtins,
            unknown: counts.unknown,
            filter_error,
            used: source
                .usage
                .and_then(|usage| Some(usage.upload?.saturating_add(usage.download?))),
            total: source.usage.and_then(|usage| usage.total),
            expire: source.usage.and_then(|usage| usage.expire),
            updated_at: source.updated_at,
            needs_validation: source.needs_validation,
        }
    }
}

fn profile_summary(
    entry: Entry,
    active: Option<&str>,
    sources: &[SubscriptionSummary],
    local_nodes: usize,
    tun: bool,
) -> ProfileSummary {
    let mut summary = ProfileSummary {
        active: active == Some(entry.name.as_str()),
        name: entry.name.clone(),
        path: entry.path.clone(),
        ..ProfileSummary::default()
    };
    let Ok(profile) = entry.read() else {
        return summary;
    };
    if let Some(path) = entry.raw_path(&profile) {
        summary.raw = true;
        summary.path = path;
        let Ok(config) = read_native_profile_details(&summary.path) else {
            return summary;
        };
        let inbounds = config["inbounds"]
            .as_array()
            .map_or_else(Vec::new, |items| {
                let mut types: Vec<_> = items
                    .iter()
                    .filter_map(|item| item["type"].as_str())
                    .collect();
                types.sort_unstable();
                types.dedup();
                types
            });
        summary.details = Some(ProfileDetails {
            subscriptions: Vec::new(),
            nodes: Some(
                config["outbounds"]
                    .as_array()
                    .map_or(0, |nodes| OutboundCounts::from_outbounds(nodes).proxies),
            ),
            routing: "Native",
            dns: "Native",
            inbounds: if inbounds.is_empty() {
                "—".into()
            } else {
                inbounds.join(", ")
            },
        });
    } else {
        let matching: Vec<_> = sources
            .iter()
            .filter(|source| {
                source.enabled
                    && !source.needs_validation
                    && (profile.subscriptions.is_empty()
                        || profile.subscriptions.contains(&source.name))
            })
            .collect();
        let nodes = matching.iter().try_fold(local_nodes, |count, source| {
            (!source.filter_error).then_some(count.saturating_add(source.nodes))
        });
        let subscriptions = if profile.subscriptions.is_empty() {
            matching.iter().map(|source| source.name.clone()).collect()
        } else {
            profile.subscriptions
        };
        summary.details = Some(ProfileDetails {
            subscriptions,
            nodes,
            routing: "Shared",
            dns: "Shared",
            inbounds: if tun {
                "Mixed + TUN".into()
            } else {
                "Mixed".into()
            },
        });
    }
    summary
}

fn read_native_profile_details(path: &Path) -> Result<serde_json::Value> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_BYTES,
        "Native profile preview unavailable"
    );
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Native profile preview unavailable"
    );
    crate::config::parse_native_json(&bytes)
}

struct Manager {
    settings: Settings,
    store: Arc<Store>,
    store_path: PathBuf,
    library: Library,
    profiles: Vec<Entry>,
    active: Option<String>,
    rendered: Option<Arc<Rendered>>,
    release: Option<platform::Release>,
    proxy: platform::SystemProxy,
    requests: mpsc::Sender<core::Command>,
    runtime: mpsc::Sender<clash_api::Command>,
    events: mpsc::Sender<Event>,
    editor: Option<Editing>,
    fetches: JoinSet<SubscriptionFetch>,
    diagnostics: JoinSet<Result<String>>,
    refresh_times: HashMap<String, Instant>,
    pending: HashMap<String, PendingFetch>,
    next_fetch: u64,
    quick_import: QuickImport,
}

#[derive(Clone, Copy)]
enum Editing {
    Settings,
    Config,
}

struct SubscriptionFetch {
    kind: FetchKind,
    result: Result<(Subscription, Option<String>)>,
}

enum FetchCompletion {
    Imported { name: String, message: String },
    Refreshed(String),
    Superseded,
}

enum FetchKind {
    Quick(QuickImportRequest),
    Import { name: String, auto_prefix: bool },
    Existing { name: String, pending: PendingFetch },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingFetch {
    generation: u64,
    editing: bool,
}

async fn background<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .context("Management worker failed")?
}

pub async fn run(
    mut settings: Settings,
    mut commands: mpsc::Receiver<Command>,
    requests: mpsc::Sender<core::Command>,
    runtime: mpsc::Sender<clash_api::Command>,
    events: mpsc::Sender<Event>,
    attached: Option<Rendered>,
    mut restored: mpsc::UnboundedReceiver<Rendered>,
) -> Result<()> {
    let kernel_available = resolve_kernel_version(&mut settings).await;
    let writable = external_service().await == ExternalService::Inactive;
    let directories = settings.clone();
    let (store_path, store, library, profiles, selected) = background(move || {
        let store_path = directories.data_dir.join("subscriptions.json");
        let store = Store::load(&store_path)?;
        let library = Library::new(&directories.data_dir);
        if writable {
            library.init()?;
            std::fs::create_dir_all(directories.data_dir.join("logs"))?;
        }
        let mut profiles = if writable || library.profiles.try_exists()? {
            library.list()?
        } else {
            Vec::new()
        };
        let mut selected = if directories.explicit_config {
            None
        } else {
            library.active()?
        };
        if writable
            && selected.is_none()
            && !directories.config_path.try_exists()?
            && profiles.is_empty()
            && !directories.explicit_config
        {
            library.create("Default")?;
            profiles = library.list()?;
            selected = Some("Default".into());
        }
        Ok((store_path, Arc::new(store), library, profiles, selected))
    })
    .await?;

    let mut manager = Manager {
        settings,
        store,
        store_path,
        library,
        profiles,
        active: None,
        rendered: attached.map(Arc::new),
        release: None,
        proxy: platform::SystemProxy::default(),
        requests,
        runtime,
        events,
        editor: None,
        fetches: JoinSet::new(),
        diagnostics: JoinSet::new(),
        refresh_times: HashMap::new(),
        pending: HashMap::new(),
        next_fetch: 0,
        quick_import: QuickImport::new(kernel_available),
    };
    if let Ok(rendered) = restored.try_recv() {
        let rendered = newest_config(rendered, &mut restored);
        if let Err(error) = manager.configuration_restored(rendered).await {
            manager.notice(Err(error)).await;
        }
    } else if writable && let Some(name) = selected {
        match manager.profiles.iter().position(|item| item.name == name) {
            Some(_) if manager.rendered.is_some() => manager.active = Some(name),
            Some(_) if !manager.quick_import.kernel_available => {}
            Some(index) => {
                if let Err(error) = manager.activate(index).await {
                    manager
                        .report_failure("Load profile", Some(name), error)
                        .await;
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
    let mut configuration_events_open = true;
    loop {
        tokio::select! {
            biased;
            recovered = restored.recv(), if configuration_events_open => {
                configuration_events_open = recovered.is_some();
                if let Some(rendered) = recovered {
                    let rendered = newest_config(rendered, &mut restored);
                    if let Err(error) = manager.configuration_restored(rendered).await {
                        manager.notice(Err(error)).await;
                    }
                    manager.snapshot().await;
                }
            }
            request = commands.recv() => {
                let Some(request) = request else { break };
                let activity = match &request {
                    Command::ImportSubscription { .. } => Some("Importing subscription…"),
                    Command::ActivateProfile(_) | Command::EditorFinished => Some("Applying configuration…"),
                    Command::ToggleTun(_) | Command::ToggleLan | Command::SetNetwork { .. } => Some("Updating network settings…"),
                    Command::CheckUpdate => Some("Checking for updates…"),
                    Command::InstallUpdate => Some("Updating sing-box…"),
                    Command::Rollback => Some("Rolling back configuration…"),
                    _ => None,
                };
                if activity.is_some() {
                    manager.send(Event::Busy(activity)).await;
                }
                let profile = match &request {
                    Command::ActivateProfile(index) => manager.profiles.get(*index).map(|entry| entry.name.clone()),
                    _ => None,
                };
                let operation = match &request {
                    Command::ActivateProfile(_) => Some("Apply profile"),
                    Command::EditorFinished => Some("Reload configuration"),
                    Command::InstallUpdate => Some("Install kernel"),
                    Command::Rollback => Some("Rollback"),
                    Command::ToggleLan | Command::ToggleTun(_) | Command::SetNetwork { .. } => Some("Update network"),
                    _ => None,
                };
                match manager.dispatch(request).await {
                    Ok(Some(message)) => manager.notice(Ok(message)).await,
                    Err(error) => if let Some(operation) = operation {
                        manager.report_failure(operation,profile,error).await;
                    } else {manager.notice(Err(error)).await},
                    Ok(None) => {}
                }
                manager.snapshot().await;
                manager.report_fetches().await;
            }
            completion = manager.diagnostics.join_next(), if !manager.diagnostics.is_empty() => {
                if let Some(result) = completion {
                    let report = result.context("Diagnostic task failed")
                        .and_then(|result| result)
                        .unwrap_or_else(|error| format!("Environment check failed\n\n{error:#}"));
                    let report = manager.redact_output(report).await;
                    manager.send(Event::Diagnostic(report)).await;
                }
                manager.report_fetches().await;
            }
            completion = manager.fetches.join_next(), if !manager.fetches.is_empty() => {
                if let Some(completion) = completion {
                    let result = match completion.context("Subscription fetch task failed") {
                        Ok(fetch) => manager.complete_fetch(fetch).await,
                        Err(error) => Err(error),
                    };
                    manager.snapshot().await;
                    match result {
                        Ok(FetchCompletion::Imported { name, message }) => {
                            let message = manager.record_notice("INFO", message).await;
                            manager.send(Event::SubscriptionImported { name, message }).await;
                        }
                        Ok(FetchCompletion::Refreshed(message)) => manager.notice(Ok(message)).await,
                        Ok(FetchCompletion::Superseded) => {}
                        Err(error) => manager.notice(Err(error)).await,
                    }
                    manager.report_fetches().await;
                }
            }
            _ = tick.tick() => {
                let due = manager.store.due(unix_now());
                if !due.is_empty() && external_service().await != ExternalService::Inactive {
                    continue;
                }
                for index in due {
                    if manager.fetches.len() >= 4 {
                        break;
                    }
                    let name = &manager.subscription(index)?.name;
                    if !manager.pending.contains_key(name)
                        && manager.refresh_times.get(name).is_none_or(|time| time.elapsed() >= Duration::from_secs(60))
                        && let Err(error) = manager.refresh(index)
                    {
                        manager.notice(Err(error)).await;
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
        if !matches!(
            &request,
            Command::Preview
                | Command::Diagnose
                | Command::ExportDiagnostic(_)
                | Command::ExportLogs(_)
                | Command::TogglePrivacy
                | Command::CheckUpdate
        ) && external_service().await != ExternalService::Inactive
        {
            let error =
                anyhow::anyhow!("An external sing-box service is active or its state is unknown");
            if matches!(
                &request,
                Command::QuickImport { .. } | Command::QuickInstallKernel | Command::QuickResume
            ) {
                self.quick_failure("Manage kernel", error).await;
                return Ok(None);
            }
            return Err(error);
        }
        let message = match request {
            Command::QuickImport { url, name } => {
                self.begin_quick_import(url, name).await;
                return Ok(None);
            }
            Command::QuickInstallKernel => {
                self.resume_quick_import(true).await;
                return Ok(None);
            }
            Command::QuickResume => {
                self.resume_quick_import(false).await;
                return Ok(None);
            }
            Command::QuickCancel => {
                self.cancel_quick_import().await?;
                return Ok(None);
            }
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
                if self.save_subscription(index, form.into()).await? {
                    return Ok(None);
                }
                "Subscription saved".into()
            }
            Command::RemoveSubscription(index) => {
                let name = self.subscription(index)?.name.clone();
                self.edit_store(move |updated| updated.remove(index))
                    .await?;
                self.pending.remove(&name);
                self.refresh_times.remove(&name);
                "Subscription removed".into()
            }
            Command::ToggleSubscription(index) => {
                let name = self.subscription(index)?.name.clone();
                self.edit_store(move |updated| {
                    let subscription = &mut updated.subscriptions[index];
                    subscription.enabled = !subscription.enabled;
                    Ok(())
                })
                .await?;
                self.pending.remove(&name);
                "Subscription updated".into()
            }
            Command::RefreshSubscription(index) => {
                self.refresh(index)?;
                return Ok(None);
            }
            Command::ImportLocal(text) => {
                let count = self
                    .edit_store(move |updated| updated.import_local(&text))
                    .await?;
                format!("Imported {count} local outbounds")
            }
            Command::CreateProfile(name) => {
                let library = Library::new(&self.settings.data_dir);
                self.profiles = background(move || {
                    library.create(&name)?;
                    library.list()
                })
                .await?;
                "Profile created".into()
            }
            Command::EditProfile(index) => {
                let file = self.entry(index)?.path.clone();
                self.edit(file, Editing::Config).await;
                return Ok(None);
            }
            Command::EditRaw(index) => {
                let entry = self.owned_entry(index)?;
                let file = background(move || {
                    entry
                        .raw_path(&entry.read()?)
                        .context("This profile has no raw_config")
                })
                .await?;
                self.edit(file, Editing::Config).await;
                return Ok(None);
            }
            Command::ActivateProfile(index) => {
                self.activate(index).await?;
                "Profile applied".into()
            }
            Command::RemoveProfile(index) => {
                let entry = self.owned_entry(index)?;
                ensure!(
                    self.active.as_deref() != Some(&entry.name),
                    "Switch away from the active profile first"
                );
                let library = Library::new(&self.settings.data_dir);
                self.profiles = background(move || {
                    std::fs::remove_file(&entry.path)?;
                    library.list()
                })
                .await?;
                "Profile removed".into()
            }
            Command::Preview => {
                let rendered = self.render_active().await?;
                let text = background(move || profiles::redact_config(&rendered.bytes)).await?;
                let text = if self.settings.preferences.privacy_mask {
                    self.redact_output(text).await
                } else {
                    text
                };
                self.send(Event::Preview(text)).await;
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
            Command::EditConfigSource => {
                let source = self.settings.config_path.clone();
                ensure!(
                    self.active.is_none()
                        && !source.starts_with(&self.settings.runtime_dir)
                        && tokio::fs::symlink_metadata(&source).await?.is_file()
                        && !tokio::fs::canonicalize(&source).await?.starts_with(
                            tokio::fs::canonicalize(&self.settings.runtime_dir).await?
                        ),
                    "Open the original configuration, not the generated runtime copy"
                );
                self.edit(source, Editing::Config).await;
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
                let before = self.network().await;
                let mut next = before.clone();
                next.allow_lan = !before.allow_lan;
                self.apply_network_update(before, next).await?;
                "LAN setting applied".into()
            }
            Command::ToggleTun(expected) => {
                let before = self.network().await;
                ensure!(
                    before == *expected,
                    "Network settings changed · review TUN settings and retry"
                );
                let mut next = *expected;
                next.tun = !before.tun;
                self.apply_network_update(before, next).await?;
                "TUN setting applied".into()
            }
            Command::SetNetwork { expected, next } => {
                let before = self.network().await;
                ensure!(
                    before == *expected,
                    "Network settings changed · review settings and retry"
                );
                self.apply_network_update(before, *next).await?;
                "Network settings applied".into()
            }
            Command::Diagnose => {
                ensure!(
                    self.diagnostics.is_empty(),
                    "An environment check is running"
                );
                let settings = self.settings.clone();
                self.diagnostics
                    .spawn(async move { Ok(crate::doctor::diagnose(settings).await?.to_string()) });
                return Ok(None);
            }
            Command::ExportDiagnostic(text) => self.export_text(text, "doctor").await?,
            Command::TogglePrivacy => {
                let mut settings = self.settings.clone();
                let enabled = !settings.preferences.privacy_mask;
                settings.preferences.privacy_mask = enabled;
                self.settings = background(move || {
                    settings
                        .save_preferences()
                        .context("Saving privacy preference")?;
                    Ok(settings)
                })
                .await?;
                if enabled {
                    "Privacy mask enabled".into()
                } else {
                    "Privacy mask disabled".into()
                }
            }
            Command::ToggleSystemProxy => {
                let mixed_port = self.network().await.mixed_port;
                let mut proxy = std::mem::take(&mut self.proxy);
                let (proxy, result) = background(move || {
                    let result = proxy.set(mixed_port, !proxy.enabled());
                    Ok((proxy, result))
                })
                .await?;
                self.proxy = proxy;
                if let Some(commands) = result? {
                    self.send(Event::Preview(commands)).await;
                    return Ok(Some("Shell proxy commands generated".into()));
                }
                "System proxy setting updated".into()
            }
            Command::ToggleGithubMirror => {
                let mut settings = self.settings.clone();
                let enabled = !settings.preferences.github_mirror;
                settings.preferences.github_mirror = enabled;
                self.settings = background(move || {
                    settings
                        .save_preferences()
                        .context("Saving GitHub download mirror preference")?;
                    Ok(settings)
                })
                .await?;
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
                if !self.quick_import.kernel_available && self.quick_pending().await {
                    self.resume_quick_import(true).await;
                    return Ok(None);
                }
                let (path, version) = self.download_kernel().await?;
                let mut next = self.settings.clone();
                next.preferences.kernel_version = crate::config::KernelVersion::parse(&version);
                next.sing_box = Some(path.clone());
                let (store, promoted) = self.validated_pending_store(&next).await;
                if !promoted
                    && self.rendered.is_none()
                    && !tokio::fs::try_exists(&self.settings.config_path).await?
                    && self
                        .store
                        .subscriptions
                        .iter()
                        .any(|source| source.needs_validation)
                    && !self
                        .store
                        .subscriptions
                        .iter()
                        .any(|source| source.enabled && !source.needs_validation)
                    && self.store.local_nodes.is_empty()
                {
                    self.set_available_kernel(path, &version).await?;
                    return Ok(Some(
                        "Kernel installed. Resolve the pending subscription errors before starting"
                            .into(),
                    ));
                }
                let profile = self
                    .profile_for_installed_kernel(&next, Arc::clone(&store), promoted)
                    .await?;
                let settings = self.settings.clone();
                let next_path = path.clone();
                let profile_name = profile.as_ref().map(|(name, _)| name.clone());
                let candidate = Arc::clone(&store);
                let store_path = self.store_path.clone();
                let updates = background(move || {
                    let mut updates = vec![file_update(settings.kernel_update(&next_path)?)];
                    if let Some(name) = profile_name {
                        let library = Library::new(&settings.data_dir);
                        updates.push(file_update(library.selection_update(Some(&name))?));
                    }
                    if promoted {
                        updates.push(store_update(store_path, &candidate)?);
                    }
                    Ok(updates)
                })
                .await?;
                self.notice(Ok(format!("Starting {version}…"))).await;
                let (reply, result) = oneshot::channel();
                self.requests
                    .send(core::Command::ActivateExecutable {
                        path: path.clone(),
                        config: profile.as_ref().map(|(_, config)| config.clone()),
                        updates,
                        reply,
                    })
                    .await?;
                result.await.context("Kernel controller disconnected")??;

                self.settings = next;
                self.quick_import.kernel_available = true;
                if let Some((name, config)) = profile {
                    self.active = Some(name);
                    self.rendered = Some(Arc::new(config));
                }
                self.store = store;
                format!("Kernel installed and running ({version})")
            }
            Command::Rollback => {
                let (reply, result) = oneshot::channel();
                self.requests.send(core::Command::Rollback(reply)).await?;
                result.await.context("Kernel controller disconnected")??;

                "Previous configuration restored".into()
            }
            Command::ExportLogs(text) => self.export_text(text, "kernel").await?,
        };
        Ok(Some(message))
    }

    async fn export_text(&self, text: String, kind: &'static str) -> Result<String> {
        let path = self
            .settings
            .data_dir
            .join("logs")
            .join(format!("{kind}-{}.log", unix_now()));
        let text = self.redact_output(text).await;
        background(move || {
            write_atomic(&path, text.as_bytes())?;
            Ok(format!("Exported {}", path.display()))
        })
        .await
    }

    async fn redact_output(&self, mut text: String) -> String {
        let preferences = &self.settings.preferences;
        let configured = preferences.api_secret.clone();
        let rendered = self.rendered.clone();
        let path = self.settings.config_path.clone();
        let mask = preferences.privacy_mask;
        let urls: Vec<_> = self
            .store
            .subscriptions
            .iter()
            .flat_map(|source| [Some(source.url.clone()), source.proxy.clone()])
            .flatten()
            .filter(|url| !url.is_empty())
            .collect();
        background(move || {
            for url in urls {
                text = text.replace(&url, "[redacted]");
            }
            let native = match rendered {
                Some(rendered) => crate::config::parse_native_json(&rendered.bytes).ok(),
                None => std::fs::read(path)
                    .ok()
                    .and_then(|bytes| crate::config::parse_native_json(&bytes).ok()),
            };
            let runtime = native
                .as_ref()
                .and_then(|value| value.pointer("/experimental/clash_api/secret"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Ok(sanitize_output(&text, &configured, runtime, mask))
        })
        .await
        .unwrap_or_else(|_| "[Diagnostic output could not be sanitized]".into())
    }

    async fn check_kernel_release(&mut self) -> Result<&platform::Release> {
        self.notice(Ok(
            "Checking for the latest official sing-box release…".into()
        ))
        .await;
        let release = platform::latest(self.settings.preferences.download_proxy.as_deref()).await?;
        Ok(self.release.insert(release))
    }

    async fn download_kernel(&mut self) -> Result<(PathBuf, String)> {
        let release = self.check_kernel_release().await?.clone();
        let directory = self.settings.data_dir.join("bin");
        let path = release.install_path(&directory);
        let path = if self.settings.sing_box.as_deref() == Some(path.as_path())
            && tokio::fs::try_exists(&path).await?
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
        let version = core::executable_version(Some(&path)).await?;
        Ok((path, version))
    }

    async fn initial_kernel_profile(
        &mut self,
        settings: &Settings,
        store: Arc<Store>,
    ) -> Result<Option<(String, Rendered)>> {
        if self.active.is_some()
            || self.settings.explicit_config
            || tokio::fs::try_exists(&self.settings.config_path).await?
        {
            return Ok(None);
        }

        let settings = settings.clone();
        let (profiles, initial) = background(move || {
            let library = Library::new(&settings.data_dir);
            let mut profiles = library.list()?;
            let is_default = |entry: &Entry| entry.name.eq_ignore_ascii_case("Default");
            if !profiles.iter().any(is_default) {
                library.create("Default")?;
                profiles = library.list()?;
            }
            let entry = profiles
                .iter()
                .find(|entry| is_default(entry))
                .context("Default profile is missing")?;
            let rendered = library.render(entry, &settings.preferences, &store)?;
            let initial = (entry.name.clone(), rendered);
            Ok((profiles, initial))
        })
        .await?;
        self.profiles = profiles;
        Ok(Some(initial))
    }

    async fn profile_for_installed_kernel(
        &mut self,
        settings: &Settings,
        store: Arc<Store>,
        promoted: bool,
    ) -> Result<Option<(String, Rendered)>> {
        if promoted
            && let Some(entry) = self.active_entry()?
            && entry.read()?.raw_config.is_none()
        {
            let entry = Entry {
                name: entry.name.clone(),
                path: entry.path.clone(),
            };
            let settings = settings.clone();
            return background(move || {
                let rendered = render_entry(&settings, &store, Some(&entry))?;
                Ok(Some((entry.name, rendered)))
            })
            .await;
        }
        self.initial_kernel_profile(settings, store).await
    }

    async fn persist(&mut self, updated: Arc<Store>) -> Result<()> {
        let store = Arc::clone(&updated);
        let path = self.store_path.clone();
        background(move || store.save(&path)).await?;
        self.store = updated;
        Ok(())
    }

    async fn edit_store<T: Send + 'static>(
        &mut self,
        operation: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let current = Arc::clone(&self.store);
        let (store, result) = background(move || {
            let mut store = (*current).clone();
            let result = operation(&mut store)?;
            Ok((Arc::new(store), result))
        })
        .await?;
        self.persist(store).await?;
        Ok(result)
    }

    fn import_subscription(&mut self, name: String, url: String) -> Result<()> {
        let source = normalized_source(Subscription {
            name,
            url,
            ..Subscription::default()
        })?;
        self.start_import(source, true)
    }

    fn start_import(&mut self, source: Subscription, auto_prefix: bool) -> Result<()> {
        ensure!(
            !self
                .store
                .subscriptions
                .iter()
                .any(|item| item.name == source.name),
            "Subscription name is already in use"
        );
        let kind = FetchKind::Import {
            name: source.name.clone(),
            auto_prefix,
        };
        self.fetch(source, kind)
    }

    async fn save_subscription(
        &mut self,
        index: Option<usize>,
        source: Subscription,
    ) -> Result<bool> {
        let source = normalized_source(source)?;
        ensure!(
            self.store
                .subscriptions
                .iter()
                .enumerate()
                .all(|(i, item)| { index == Some(i) || item.name != source.name }),
            "Subscription name is already in use"
        );
        if let Some(index) = index {
            let existing = self.subscription(index)?;
            let name = existing.name.clone();
            let address_changed = source.url != existing.url;
            let fetch_changed =
                source.proxy != existing.proxy || source.user_agent != existing.user_agent;
            if address_changed || (source.enabled && (fetch_changed || existing.nodes.is_empty())) {
                self.start_replacement(name, source, true)?;
                return Ok(true);
            }
            let store = Arc::clone(&self.store);
            let updated = background(move || {
                let mut updated = (*store).clone();
                updated.upsert(Some(index), source)?;
                updated.subscriptions[index].outbounds()?;
                Ok(Arc::new(updated))
            })
            .await?;
            self.persist(updated).await?;
            self.pending.remove(&name);
            self.refresh_times.remove(&name);
        } else if source.enabled {
            self.start_import(source, false)?;
            return Ok(true);
        } else {
            self.edit_store(move |updated| updated.upsert(None, source))
                .await?;
        }
        Ok(false)
    }

    fn refresh(&mut self, index: usize) -> Result<()> {
        let source = Subscription::from(SubscriptionForm::from(self.subscription(index)?));
        ensure!(source.enabled, "Enable this subscription before refreshing");
        ensure!(
            self.pending
                .get(&source.name)
                .is_none_or(|current| !current.editing),
            "A subscription edit is downloading"
        );
        self.start_replacement(source.name.clone(), source, false)
    }

    fn start_replacement(
        &mut self,
        name: String,
        source: Subscription,
        editing: bool,
    ) -> Result<()> {
        self.next_fetch += 1;
        let pending = PendingFetch {
            generation: self.next_fetch,
            editing,
        };
        self.fetch(
            source,
            FetchKind::Existing {
                name: name.clone(),
                pending,
            },
        )?;
        self.pending.insert(name.clone(), pending);
        self.refresh_times.insert(name, Instant::now());
        Ok(())
    }

    fn fetch(&mut self, source: Subscription, kind: FetchKind) -> Result<()> {
        ensure!(self.fetches.len() < 4, "Subscription fetches are busy");
        let runtime = self.settings.runtime_dir.clone();
        let bootstrap = self.settings.preferences.bootstrap_proxy.clone();
        self.fetches.spawn(async move {
            let mut candidate = Store {
                subscriptions: vec![source],
                ..Store::default()
            };
            let mixed = core::diagnostic_mixed_proxy(&runtime);
            let fetched = if matches!(&kind, FetchKind::Quick(_)) {
                candidate
                    .refresh_with_title(0, bootstrap.as_deref(), mixed)
                    .await
            } else {
                candidate
                    .refresh(0, bootstrap.as_deref(), mixed)
                    .await
                    .map(|()| None)
            };
            let result = fetched.and_then(|title| {
                let subscription = candidate
                    .subscriptions
                    .pop()
                    .context("Fetched subscription is missing")?;
                Ok((subscription, title))
            });
            SubscriptionFetch { kind, result }
        });
        Ok(())
    }

    async fn report_fetches(&self) {
        let activity = if !self.diagnostics.is_empty() {
            Some("Checking environment…")
        } else {
            (!self.fetches.is_empty()).then_some("Fetching subscriptions…")
        };
        self.send(Event::Busy(activity)).await;
    }

    async fn complete_fetch(&mut self, fetch: SubscriptionFetch) -> Result<FetchCompletion> {
        if external_service().await != ExternalService::Inactive {
            match fetch.kind {
                FetchKind::Quick(request) => {
                    self.complete_quick_fetch(
                        request,
                        Err(anyhow::anyhow!("External service changed while fetching")),
                    )
                    .await
                }
                FetchKind::Existing { name, pending }
                    if self.pending.get(&name) == Some(&pending) =>
                {
                    self.pending.remove(&name);
                }
                _ => {}
            }
            return Ok(FetchCompletion::Superseded);
        }
        let subscription = match fetch.kind {
            FetchKind::Quick(request) => {
                self.complete_quick_fetch(request, fetch.result).await;
                return Ok(FetchCompletion::Superseded);
            }
            FetchKind::Import { name, auto_prefix } => {
                let result =
                    async { self.complete_import(fetch.result?.0, auto_prefix).await }.await;
                let message =
                    result.with_context(|| format!("Could not import subscription {name}"))?;
                return Ok(FetchCompletion::Imported { name, message });
            }
            FetchKind::Existing { name, pending } => {
                if self.pending.get(&name) != Some(&pending) {
                    return Ok(FetchCompletion::Superseded);
                }
                self.pending.remove(&name);
                let index = self
                    .store
                    .subscriptions
                    .iter()
                    .position(|item| item.name == name);
                let Some(index) = index else {
                    return Ok(FetchCompletion::Superseded);
                };
                let candidate = fetch
                    .result
                    .with_context(|| format!("Could not update subscription {name}"))?
                    .0;
                (index, candidate, pending.editing)
            }
        };
        let (index, subscription, editing) = subscription;
        let name = subscription.name.clone();
        let count = subscription.outbound_counts()?.proxies;
        let current = self.subscription(index)?;
        let allow_pending = current.nodes.is_empty() || current.needs_validation;
        let store = Arc::clone(&self.store);
        let updated = background(move || {
            let mut updated = (*store).clone();
            updated.replace_fetched(index, subscription)?;
            Ok(updated)
        })
        .await?;
        let waiting = self.check_and_save(updated, index, allow_pending).await?;
        let action = if editing { "updated" } else { "refreshed" };
        let suffix = if waiting {
            " · Waiting for sing-box validation"
        } else {
            ""
        };
        Ok(FetchCompletion::Refreshed(format!(
            "{name} {action} · {count} {}{suffix}",
            if count == 1 { "node" } else { "nodes" }
        )))
    }

    async fn complete_import(
        &mut self,
        subscription: Subscription,
        auto_prefix: bool,
    ) -> Result<String> {
        let name = subscription.name.clone();
        let count = subscription.outbound_counts()?.proxies;
        let label = if count == 1 { "node" } else { "nodes" };
        let index = self.store.subscriptions.len();
        let store = Arc::clone(&self.store);
        let updated = background(move || {
            let mut updated = (*store).clone();
            if auto_prefix {
                updated.insert_imported(subscription)?;
            } else {
                updated.upsert(None, subscription)?;
            }
            Ok(updated)
        })
        .await?;
        let waiting = self.check_and_save(updated, index, true).await?;
        let suffix = if waiting {
            " · Waiting for sing-box validation"
        } else {
            ""
        };
        Ok(format!("Imported {name} · {count} {label}{suffix}"))
    }

    async fn check_and_save(
        &mut self,
        store: Store,
        index: usize,
        allow_pending: bool,
    ) -> Result<bool> {
        let available = self.quick_import.kernel_available;
        let store = self
            .checked_store(store, index, allow_pending, &self.settings, available)
            .await?;
        self.persist(store).await?;
        Ok(!available)
    }

    async fn checked_store(
        &self,
        mut store: Store,
        index: usize,
        allow_pending: bool,
        settings: &Settings,
        available: bool,
    ) -> Result<Arc<Store>> {
        let executable = settings.sing_box.clone();
        let active_profile = self.active_entry()?.map(|entry| entry.name.clone());
        let settings = settings.clone();
        let (store, rendered) = background(move || {
            let library = Library::new(&settings.data_dir);
            let probe = subscription_probe(&library, &store, index)?;
            store.subscriptions[index].needs_validation = !available;
            let active = if available && let Some(name) = active_profile {
                let entry = library
                    .list()?
                    .into_iter()
                    .find(|entry| entry.name == name)
                    .context("Active profile is missing")?;
                let profile = entry.read()?;
                let source = &store.subscriptions[index];
                if profile.raw_config.is_none()
                    && source.enabled
                    && (profile.subscriptions.is_empty()
                        || profile.subscriptions.contains(&source.name))
                {
                    Some(library.render(&entry, &settings.preferences, &store)?)
                } else {
                    None
                }
            } else {
                None
            };
            ensure!(
                available || allow_pending,
                "Install sing-box to validate the subscription update"
            );
            Ok((Arc::new(store), (probe, active)))
        })
        .await?;
        if available {
            self.preflight_subscription(executable.as_deref(), &rendered.0, rendered.1.as_ref())
                .await?;
        }
        Ok(store)
    }

    async fn validated_pending_store(&self, settings: &Settings) -> (Arc<Store>, bool) {
        let mut store = Arc::clone(&self.store);
        let mut promoted = false;
        for index in 0..store.subscriptions.len() {
            if !store.subscriptions[index].needs_validation {
                continue;
            }
            let current = Arc::clone(&store);
            let result = async {
                let updated = background(move || Ok((*current).clone())).await?;
                self.checked_store(updated, index, false, settings, true)
                    .await
            }
            .await;
            match result {
                Ok(updated) => {
                    store = updated;
                    promoted = true;
                }
                Err(error) => {
                    let name = &store.subscriptions[index].name;
                    self.notice(Err(
                        error.context(format!("Could not validate subscription {name}"))
                    ))
                    .await;
                }
            }
        }
        (store, promoted)
    }

    async fn promote_pending(&mut self) {
        if self.quick_import.kernel_available {
            let (store, promoted) = self.validated_pending_store(&self.settings).await;
            if promoted && let Err(error) = self.persist(store).await {
                self.notice(Err(error)).await;
            }
        }
    }

    async fn preflight_subscription(
        &self,
        executable: Option<&Path>,
        probe: &Rendered,
        active: Option<&Rendered>,
    ) -> Result<()> {
        core::preflight(executable, &self.settings.runtime_dir, probe)
            .await
            .context("Invalid subscription outbounds")?;
        if let Some(active) = active {
            core::preflight(executable, &self.settings.runtime_dir, active)
                .await
                .context("Subscription cannot be used with the active profile")?;
        }
        Ok(())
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

    fn owned_entry(&self, index: usize) -> Result<Entry> {
        let entry = self.entry(index)?;
        Ok(Entry {
            name: entry.name.clone(),
            path: entry.path.clone(),
        })
    }

    async fn render_active(&self) -> Result<Rendered> {
        let entry = self.active_entry()?.map(|entry| Entry {
            name: entry.name.clone(),
            path: entry.path.clone(),
        });
        let store = Arc::clone(&self.store);
        let settings = self.settings.clone();
        background(move || render_entry(&settings, &store, entry.as_ref())).await
    }

    async fn activate(&mut self, index: usize) -> Result<()> {
        let entry = self.owned_entry(index)?;
        let name = entry.name.clone();
        self.promote_pending().await;
        let store = Arc::clone(&self.store);
        let settings = self.settings.clone();
        let (rendered, update) = background(move || {
            let rendered = render_entry(&settings, &store, Some(&entry))?;
            let library = Library::new(&settings.data_dir);
            let update = file_update(library.selection_update(Some(&entry.name))?);
            Ok((rendered, update))
        })
        .await?;
        self.apply(rendered, vec![update]).await?;
        self.active = Some(name);
        Ok(())
    }

    async fn apply(&mut self, rendered: Rendered, updates: Vec<core::FileUpdate>) -> Result<()> {
        let (reply, result) = oneshot::channel();
        self.requests
            .send(core::Command::ApplyTransaction(
                rendered.clone(),
                updates,
                reply,
            ))
            .await?;
        result.await.context("Kernel controller disconnected")??;
        self.rendered = Some(Arc::new(rendered));
        Ok(())
    }

    async fn apply_network_update(
        &mut self,
        before: NetworkSettings,
        next: NetworkSettings,
    ) -> Result<()> {
        if before == next {
            return Ok(());
        }
        let entry = self.active_entry()?.map(|entry| Entry {
            name: entry.name.clone(),
            path: entry.path.clone(),
        });
        let mut settings = self.settings.clone();
        let store = Arc::clone(&self.store);
        let previous = self.rendered.clone();
        let (rendered, updates, settings) = background(move || {
            let enabling = next.tun && !before.tun;
            if before.tun_changed(&next) {
                ensure!(!platform::remote_session(),"Use a local console for managed TUN route changes or the guarded service wizard");
            }
            if enabling {
                platform::check_tun()?;
            }
            let raw = match &entry {
                Some(entry) => entry.read()?.raw_config.is_some(),
                None => true,
            };
            if raw && (next.allow_lan != before.allow_lan || next.mixed_port != before.mixed_port) {
                let has_mixed = match previous {
                    Some(config) => profiles::has_mixed(&config),
                    None => profiles::has_mixed(&render_entry(&settings, &store, entry.as_ref())?),
                };
                ensure!(
                    has_mixed,
                    "The active native configuration has no mixed inbound"
                );
            }
            settings.preferences.update_network(&before, &next, raw)?;
            let mut updates = vec![file_update(settings.preferences_update()?)];
            let (rendered, baseline) = render_update(&settings, &store, entry.as_ref())?;
            #[cfg(target_os="linux")]
            if enabling { crate::doctor::check_tun_candidate(&rendered.bytes)?; }
            updates.extend(baseline);
            Ok((rendered, updates, settings))
        })
        .await?;
        self.apply(rendered, updates).await?;
        self.settings = settings;
        Ok(())
    }

    async fn configuration_restored(&mut self, rendered: Rendered) -> Result<()> {
        self.rendered = Some(Arc::new(rendered));
        let mut settings = self.settings.clone();
        let store_path = self.store_path.clone();
        let (settings, active, store, entries) = background(move || {
            let explicit = settings
                .explicit_config
                .then(|| settings.config_path.clone());
            if settings.settings_path.try_exists()? {
                settings.reload()?;
            }
            let active = if let Some(explicit) = explicit {
                settings.config_path = explicit;
                None
            } else {
                let library = Library::new(&settings.data_dir);
                if library.runtime_only()? {
                    settings.config_path = settings.runtime_dir.join("config.json");
                }
                library.active()?
            };
            let library = Library::new(&settings.data_dir);
            let entries = if library.profiles.try_exists()? {
                library.list()?
            } else {
                Vec::new()
            };
            Ok((settings, active, Store::load(&store_path)?, entries))
        })
        .await?;
        let previous = runtime_options(&self.settings);
        let mut settings = settings;
        if settings.sing_box != self.settings.sing_box {
            self.quick_import.kernel_available = resolve_kernel_version(&mut settings).await;
        }
        let updated = runtime_options(&settings);
        self.active = active;
        self.settings = settings;
        self.store = Arc::new(store);
        self.profiles = entries;
        if previous.delay_url != updated.delay_url || previous.refresh != updated.refresh {
            self.runtime
                .send(clash_api::Command::Configure(updated))
                .await?;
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
            let mut settings = background(move || {
                settings.reload()?;
                Ok(settings)
            })
            .await?;
            if let Some(path) = &settings.sing_box {
                core::verify_kernel(path).await?;
            }
            self.quick_import.kernel_available = resolve_kernel_version(&mut settings).await;
            self.requests
                .send(core::Command::SetExecutable(settings.sing_box.clone()))
                .await?;
            self.runtime
                .send(clash_api::Command::Configure(runtime_options(&settings)))
                .await?;
            self.settings = settings;
        }
        let library = Library::new(&self.settings.data_dir);
        self.profiles = background(move || library.list()).await?;
        if self.active.is_some() || tokio::fs::try_exists(&self.settings.config_path).await? {
            let entry = self.active_entry()?.map(|entry| Entry {
                name: entry.name.clone(),
                path: entry.path.clone(),
            });
            let settings = self.settings.clone();
            let store = Arc::clone(&self.store);
            let (rendered, baseline) =
                background(move || render_update(&settings, &store, entry.as_ref())).await?;
            self.apply(rendered, baseline.into_iter().collect()).await?;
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

    async fn network(&self) -> NetworkSettings {
        self.network_summary().await.0
    }

    async fn network_summary(
        &self,
    ) -> (NetworkSettings, Option<crate::config::summary::Controller>) {
        let preferences = self.settings.preferences.clone();
        let default = preferences.network();
        let path = self.settings.config_path.clone();
        let rendered = self.rendered.clone();
        background(move || {
            let native;
            let rendered = match rendered.as_deref() {
                Some(rendered) => rendered,
                None => {
                    native = Rendered {
                        bytes: std::fs::read(&path)?,
                        working_dir: path.parent().unwrap_or(Path::new(".")).to_owned(),
                    };
                    &native
                }
            };
            let controller = crate::config::parse_native_json(&rendered.bytes)
                .ok()
                .and_then(|config| crate::config::summary::controller(&config));
            Ok((
                profiles::network_settings(rendered, &preferences),
                controller,
            ))
        })
        .await
        .unwrap_or((default, None))
    }

    async fn snapshot(&self) {
        let preferences = &self.settings.preferences;
        let (network, controller) = self.network_summary().await;
        let active = self.active.clone();
        let entries: Vec<Entry> = self
            .profiles
            .iter()
            .map(|entry| Entry {
                name: entry.name.clone(),
                path: entry.path.clone(),
            })
            .collect();
        let store = Arc::clone(&self.store);
        let tun = preferences.tun;
        let (subscriptions, profiles, local_nodes) = background(move || {
            let subscriptions = store
                .subscriptions
                .iter()
                .map(SubscriptionSummary::from)
                .collect::<Vec<_>>();
            let local_nodes = OutboundCounts::from_outbounds(&store.local_nodes).proxies;
            let profiles = entries
                .into_iter()
                .map(|entry| {
                    profile_summary(entry, active.as_deref(), &subscriptions, local_nodes, tun)
                })
                .collect();
            Ok((subscriptions, profiles, local_nodes))
        })
        .await
        .unwrap_or_default();
        self.send(Event::Snapshot(Box::new(Snapshot {
            subscriptions,
            profiles,
            active_profile: self.active.clone(),
            native_source: (self.active.is_none()
                && !self
                    .settings
                    .config_path
                    .starts_with(&self.settings.runtime_dir))
            .then(|| self.settings.config_path.clone()),
            has_config: self.rendered.is_some()
                || tokio::fs::metadata(&self.settings.config_path)
                    .await
                    .is_ok_and(|file| file.is_file()),
            data_dir: self.settings.data_dir.display().to_string(),
            controller,
            delay_url: if !preferences.privacy_mask
                && preferences.delay_url == "https://www.gstatic.com/generate_204"
                && (preferences.api_secret.is_empty()
                    || !preferences.delay_url.contains(&preferences.api_secret))
            {
                preferences.delay_url.clone()
            } else {
                sanitize_output(
                    &preferences.delay_url,
                    &preferences.api_secret,
                    "",
                    preferences.privacy_mask,
                )
            },
            refresh_seconds: preferences.refresh_seconds,
            kernel: self
                .settings
                .sing_box
                .as_ref()
                .map_or_else(|| "PATH".into(), |path| path.display().to_string()),
            system_proxy: self.proxy.enabled(),
            local_nodes,
            release: self.release.as_ref().map(|release| release.version.clone()),
            github_mirror: preferences.github_mirror,
            network,
            privacy_mask: preferences.privacy_mask,
            kernel_available: self.quick_import.kernel_available,
            quick_pending: self.quick_pending().await,
            quick_target: self.quick_target().await,
        })))
        .await;
    }

    async fn send(&self, event: Event) {
        let _ = self.events.send(event).await;
    }

    async fn report_failure(
        &self,
        operation: &'static str,
        profile: Option<String>,
        error: anyhow::Error,
    ) {
        let message = self.record_notice("ERROR", format!("{error:#}")).await;
        let mut diagnostic = crate::diagnostic::Diagnostic::new(operation, "Apply", &message);
        diagnostic.profile = profile;
        self.send(Event::Failure(diagnostic)).await;
    }

    async fn notice(&self, result: Result<String>) {
        let result = match result {
            Ok(text) => Ok(self.record_notice("INFO", text).await),
            Err(error) => Err(self.record_notice("ERROR", format!("{error:#}")).await),
        };
        self.send(Event::Notice(result)).await;
    }

    async fn record_notice(&self, level: &str, text: String) -> String {
        let text = self.redact_output(text).await;
        let path = self.settings.data_dir.join("logs").join("boxtui.log");
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        if let Ok(mut log) = options.open(path).await {
            let _ = log.write_all(format!("{level} {text}\n").as_bytes()).await;
            let _ = log.flush().await;
        }
        text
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

fn newest_config(
    mut rendered: Rendered,
    receiver: &mut mpsc::UnboundedReceiver<Rendered>,
) -> Rendered {
    while let Ok(next) = receiver.try_recv() {
        rendered = next;
    }
    rendered
}

fn file_update((path, bytes): (PathBuf, Vec<u8>)) -> core::FileUpdate {
    core::FileUpdate {
        path,
        bytes: Some(bytes),
    }
}

fn store_update(path: PathBuf, store: &Store) -> Result<core::FileUpdate> {
    let mut bytes = serde_json::to_vec_pretty(store)?;
    bytes.push(b'\n');
    Ok(file_update((path, bytes)))
}

fn render_entry(settings: &Settings, store: &Store, entry: Option<&Entry>) -> Result<Rendered> {
    match entry {
        Some(entry) => Library::new(&settings.data_dir).render(entry, &settings.preferences, store),
        None if runtime_config(settings) => RawBaseline::load(settings)?.render(settings),
        None => profiles::render_raw(&settings.config_path, false, &settings.preferences),
    }
}

fn render_update(
    settings: &Settings,
    store: &Store,
    entry: Option<&Entry>,
) -> Result<(Rendered, Option<core::FileUpdate>)> {
    if entry.is_none() && runtime_config(settings) {
        let mut baseline = RawBaseline::load(settings)?;
        let rendered = baseline.render(settings)?;
        baseline.last_output = config_digest(&rendered.bytes);
        let update = file_update((
            settings.runtime_dir.join(core::RAW_OVERLAY_BASE),
            serde_json::to_vec(&baseline)?,
        ));
        Ok((rendered, Some(update)))
    } else {
        Ok((render_entry(settings, store, entry)?, None))
    }
}

async fn resolve_kernel_version(settings: &mut Settings) -> bool {
    let version = core::executable_version(settings.sing_box.as_deref())
        .await
        .ok();
    settings.preferences.kernel_version = version
        .as_deref()
        .and_then(crate::config::KernelVersion::parse);
    version.is_some()
}

fn subscription_probe(library: &Library, store: &Store, index: usize) -> Result<Rendered> {
    let template = |kind: Template| -> Result<serde_json::Value> {
        let path = library.templates.join(kind.filename());
        let bytes = std::fs::read(&path).with_context(|| format!("Reading {}", path.display()))?;
        crate::config::parse_native_json(&bytes)
            .with_context(|| format!("Reading {}", path.display()))
    };
    let mut dns = template(Template::Dns)?;
    if let Some(dns) = dns.as_object_mut() {
        // The node probe needs DNS servers and tags but no routing rules.
        dns.remove("rules");
        dns.remove("rule_set");
    }
    let resolver = template(Template::Routing)?
        .get("default_domain_resolver")
        .cloned();
    store.probe_config(index, &library.templates, dns, resolver)
}

fn runtime_config(settings: &Settings) -> bool {
    settings.config_path == settings.runtime_dir.join("config.json")
}

#[derive(Deserialize, Serialize)]
struct RawBaseline {
    config: String,
    working_dir: PathBuf,
    last_output: String,
}

impl RawBaseline {
    fn load(settings: &Settings) -> Result<Self> {
        let bytes =
            std::fs::read(&settings.config_path).context("Reading runtime configuration")?;
        let digest = config_digest(&bytes);
        let saved_path = settings.runtime_dir.join(core::RAW_OVERLAY_BASE);
        match std::fs::read(saved_path) {
            Ok(saved) => {
                let baseline: Self =
                    serde_json::from_slice(&saved).context("Reading native overlay base")?;
                if baseline.last_output == digest {
                    return Ok(baseline);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Reading native overlay base"),
        }
        let working_dir = std::fs::read(settings.runtime_dir.join("config.cwd"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(|| settings.runtime_dir.clone());
        Ok(Self {
            config: String::from_utf8(bytes).context("Configuration is not UTF-8")?,
            working_dir,
            last_output: digest,
        })
    }

    fn render(&self, settings: &Settings) -> Result<Rendered> {
        profiles::render_raw_bytes(
            self.config.as_bytes().to_vec(),
            self.working_dir.clone(),
            false,
            &settings.preferences,
        )
    }
}

fn config_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn normalized_source(source: Subscription) -> Result<Subscription> {
    let mut store = Store::default();
    store.upsert(None, source)?;
    store
        .subscriptions
        .pop()
        .context("Missing subscription source")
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

fn sanitize_output(text: &str, configured: &str, runtime: &str, mask: bool) -> String {
    let text = crate::privacy::display(text, false);
    let text = if runtime.is_empty() || runtime == configured {
        text
    } else {
        std::borrow::Cow::Owned(text.replace(runtime, "[redacted]"))
    };
    let text = redact_log(&text, configured);
    if mask {
        crate::privacy::mask(&text)
    } else {
        text
    }
}

pub(crate) fn redact_log(text: &str, secret: &str) -> String {
    static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)[a-z][a-z0-9+.-]*://[^\s"'<>]+|\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b"#,
        )
        .unwrap()
    });
    static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?ix)(\b(?:password|private[_-]?key|public[_-]?key|short[_-]?ids?|(?:api[_-]?|client[_-]?)?secret|(?:access[_-]?)?token|api[_-]?key)["']?\s*[:=]\s*|\bauthorization["']?\s*[:=]\s*["']?(?:bearer|basic)\s+)"#,
            r#"(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\[[^\]]*(?:\]|\z)|[^\s,"'<>\[\]{};]+)"#,
        ))
        .unwrap()
    });
    let text = if secret.is_empty() {
        std::borrow::Cow::Borrowed(text)
    } else {
        std::borrow::Cow::Owned(text.replace(secret, "[redacted]"))
    };
    let scrubbed =
        SENSITIVE.replace_all(
            &text,
            |captures: &regex::Captures<'_>| match url::Url::parse(&captures[0]) {
                Ok(url) if matches!(url.scheme(), "http" | "https") => {
                    format!(
                        "{}://{}/…",
                        url.scheme(),
                        url.host_str().unwrap_or_default()
                    )
                }
                _ => "[redacted]".to_owned(),
            },
        );
    CREDENTIAL
        .replace_all(&scrubbed, |captures: &regex::Captures<'_>| {
            format!("{}[redacted]", &captures[1])
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_summary_matches_managed_subscription_selection_and_native_outbounds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("Custom.toml");
        std::fs::write(&path, "subscriptions = [\"Enabled\", \"Disabled\"]")?;
        let entry = || Entry {
            name: "Custom".into(),
            path: path.clone(),
        };
        let sources = [
            SubscriptionSummary {
                name: "Enabled".into(),
                enabled: true,
                nodes: 2,
                ..Default::default()
            },
            SubscriptionSummary {
                name: "Disabled".into(),
                nodes: 10,
                ..Default::default()
            },
            SubscriptionSummary {
                name: "Other".into(),
                enabled: true,
                nodes: 20,
                ..Default::default()
            },
        ];
        let managed = profile_summary(entry(), Some("Custom"), &sources, 1, true);
        assert!(managed.active);
        assert_eq!(managed.path, path);
        let details = managed.details.unwrap();
        assert_eq!(details.subscriptions, ["Enabled", "Disabled"]);
        assert_eq!(details.nodes, Some(3));
        assert_eq!(details.routing, "Shared");
        assert_eq!(details.inbounds, "Mixed + TUN");

        std::fs::write(&path, "raw_config = \"native.json\"")?;
        std::fs::write(
            dir.path().join("native.json"),
            r#"{
            "inbounds": [{"type":"tun"}],
            "outbounds": [{"type":"selector"}, {"type":"direct"}, {"type":"vless"}]
        }"#,
        )?;
        let native = profile_summary(entry(), None, &sources, 1, false);
        assert!(native.raw);
        assert_eq!(native.path, dir.path().join("native.json"));
        let details = native.details.unwrap();
        assert!(details.subscriptions.is_empty());
        assert_eq!(details.nodes, Some(1));
        assert_eq!(details.routing, "Native");
        assert_eq!(details.inbounds, "tun");
        Ok(())
    }

    #[test]
    fn subscription_summary_preserves_quota_field_absence() {
        let source = Subscription {
            usage: Some(crate::sub::Usage {
                expire: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let summary = SubscriptionSummary::from(&source);
        assert_eq!(summary.used, None);
        assert_eq!(summary.expire, Some(0));
        let source = Subscription {
            usage: Some(crate::sub::Usage {
                upload: Some(0),
                download: Some(0),
                ..Default::default()
            }),
            ..source
        };
        assert_eq!(SubscriptionSummary::from(&source).used, Some(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn imports_subscriptions_without_blocking_and_preserves_store_on_failure() -> Result<()> {
        use tokio::{io::AsyncReadExt, net::TcpListener};

        let directory = tempfile::tempdir()?;
        let data_dir = directory.path().to_owned();
        let (requests, _kernel) = mpsc::channel(1);
        let (runtime, _api) = mpsc::channel(1);
        let (commands, command_rx) = mpsc::channel(8);
        let (events, mut event_rx) = mpsc::channel(32);
        let kernel = check_fixture(&data_dir)?;
        let settings = Settings {
            sing_box: Some(kernel),
            config_path: data_dir.join("raw.json"),
            runtime_dir: data_dir.join("runtime"),
            data_dir: data_dir.clone(),
            settings_path: data_dir.join("settings.toml"),
            explicit_config: true,
            preferences: Default::default(),
        };
        std::fs::create_dir_all(&settings.runtime_dir)?;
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
                (
                    "200 OK",
                    r#"[{"type":"socks","tag":"imported-node","server":"127.0.0.1","server_port":1080}]"#,
                ),
                ("200 OK", "{}"),
                ("503 Service Unavailable", ""),
                ("200 OK", r#"[{"type":"fixture-unsupported","tag":"bad"}]"#),
                ("503 Service Unavailable", ""),
                (
                    "200 OK",
                    r#"[{"type":"socks","tag":"replacement-node","server":"127.0.0.1","server_port":1080}]"#,
                ),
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
        let (_configuration, configuration_rx) = mpsc::unbounded_channel();
        let manager = tokio::spawn(run(
            settings,
            command_rx,
            requests,
            runtime,
            events,
            None,
            configuration_rx,
        ));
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
                Event::Notice(Err(error)) => anyhow::bail!("Unexpected import error: {error}"),
                _ => {}
            }
        }
        let imported = imported.expect("subscription snapshot precedes the notice");
        assert_eq!(imported.name, "Fixture source");
        assert_eq!(imported.nodes, 1);
        assert_eq!(imported.used, Some(5));
        assert_eq!(imported.total, Some(9));
        assert_eq!(imported.expire, Some(2_000_000_000));
        assert!(imported.updated_at.is_some());
        assert!(!imported.needs_validation);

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
            ("Invalid kernel outbound", "unknown outbound type"),
            ("Fixture source", "Subscription name is already in use"),
        ] {
            commands.send(import(name)).await?;
            let error = next_notice(&mut event_rx).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("fixture-token"));
            assert_eq!(std::fs::read(&store_path)?, saved);
        }
        let editor_form = |label: &str| -> Result<Command> {
            let mut form = SubscriptionForm::from(&store.subscriptions[0]);
            form.url = format!("http://{address}/{label}?fixture-token=hidden");
            Ok(Command::SaveSubscription {
                index: Some(0),
                text: toml::to_string(&form)?,
            })
        };
        commands.send(editor_form("broken")?).await?;
        let error = next_notice(&mut event_rx).await.unwrap_err();
        assert!(error.contains("503 Service Unavailable"), "{error}");
        assert!(!error.contains("fixture-token"));
        assert_eq!(std::fs::read(&store_path)?, saved);

        commands.send(editor_form("recovered")?).await?;
        assert_eq!(
            next_notice(&mut event_rx).await,
            Ok("Fixture source updated · 1 node".into())
        );
        let recovered = Store::load(&store_path)?;
        let subscription = &recovered.subscriptions[0];
        assert!(subscription.url.contains("/recovered?"));
        assert_eq!(subscription.nodes[0]["tag"], "replacement-node");
        assert_eq!(subscription.usage, store.subscriptions[0].usage);
        assert!(!subscription.needs_validation);
        server.await??;
        drop(commands);
        manager.await??;
        Ok(())
    }

    #[test]
    fn runtime_only_base_survives_tun_switching_and_ignores_replaced_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let runtime_dir = directory.path().to_owned();
        let cwd = runtime_dir.join("original-directory");
        let mut settings = Settings {
            config_path: runtime_dir.join("config.json"),
            runtime_dir: runtime_dir.clone(),
            data_dir: runtime_dir.clone(),
            settings_path: runtime_dir.join("settings.toml"),
            sing_box: None,
            explicit_config: false,
            preferences: Default::default(),
        };
        let source = serde_json::json!({"inbounds": [{
            "type": "tun", "tag": "original", "address": ["198.18.0.1/30"],
            "auto_route": true, "strict_route": true, "exclude_uid": [1000]
        }]});
        std::fs::write(&settings.config_path, serde_json::to_vec(&source)?)?;
        std::fs::write(runtime_dir.join("config.cwd"), serde_json::to_vec(&cwd)?)?;
        let mut baseline = RawBaseline::load(&settings)?;
        let before =
            profiles::network_settings(&baseline.render(&settings)?, &settings.preferences);
        let mut disabled = before.clone();
        disabled.tun = false;
        settings
            .preferences
            .update_network(&before, &disabled, true)?;
        let rendered = baseline.render(&settings)?;
        assert_eq!(rendered.working_dir, cwd);
        let config = crate::config::parse_native_json(&rendered.bytes)?;
        assert_eq!(config["inbounds"], serde_json::json!([]));
        baseline.last_output = config_digest(&rendered.bytes);
        std::fs::write(&settings.config_path, &rendered.bytes)?;
        std::fs::write(
            runtime_dir.join(core::RAW_OVERLAY_BASE),
            serde_json::to_vec(&baseline)?,
        )?;

        let before = profiles::network_settings(&rendered, &settings.preferences);
        let mut enabled = before.clone();
        enabled.tun = true;
        settings
            .preferences
            .update_network(&before, &enabled, true)?;
        let baseline = RawBaseline::load(&settings)?;
        let rendered = baseline.render(&settings)?;
        assert_eq!(
            crate::config::parse_native_json(&rendered.bytes)?["inbounds"],
            source["inbounds"]
        );

        std::fs::write(&settings.config_path, br#"{"log":{"level":"error"}}"#)?;
        assert_eq!(
            RawBaseline::load(&settings)?.config,
            r#"{"log":{"level":"error"}}"#
        );
        Ok(())
    }

    #[test]
    fn diagnostic_output_uses_configured_and_native_secrets_before_optional_mask() {
        let text = "configured-fixture-secret native-fixture-secret 203.0.113.9 node.fixture.test https://private.fixture.test/token";
        let basic = sanitize_output(
            text,
            "configured-fixture-secret",
            "native-fixture-secret",
            false,
        );
        assert!(!basic.contains("fixture-secret"));
        assert!(basic.contains("203.0.113.9"));

        let masked = sanitize_output(
            text,
            "configured-fixture-secret",
            "native-fixture-secret",
            true,
        );
        for literal in [
            "fixture-secret",
            "203.0.113.9",
            "node.fixture.test",
            "private.fixture.test",
            "/token",
        ] {
            assert!(!masked.contains(literal), "{masked}");
        }
    }

    #[tokio::test]
    async fn an_older_fetch_cannot_replace_a_recreated_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let data_dir = directory.path().to_path_buf();
        let store_path = data_dir.join("subscriptions.json");
        let source = Subscription {
            name: "same name".into(),
            url: "https://example.test/list".into(),
            nodes: vec![serde_json::json!({"type":"direct","tag":"current"})],
            ..Default::default()
        };
        let mut store = Store::default();
        store.upsert(None, source.clone())?;
        store.save(&store_path)?;
        let saved = std::fs::read(&store_path)?;
        let (requests, _) = mpsc::channel(1);
        let (runtime, _) = mpsc::channel(1);
        let (events, _) = mpsc::channel(1);
        let pending = PendingFetch {
            generation: 5,
            editing: true,
        };
        let mut manager = Manager {
            settings: Settings {
                data_dir: data_dir.clone(),
                runtime_dir: data_dir.join("runtime"),
                config_path: data_dir.join("runtime/config.json"),
                settings_path: data_dir.join("settings.toml"),
                sing_box: None,
                explicit_config: false,
                preferences: Default::default(),
            },
            store: Arc::new(store),
            store_path: store_path.clone(),
            library: Library::new(&data_dir),
            profiles: vec![],
            active: None,
            rendered: None,
            release: None,
            proxy: platform::SystemProxy::default(),
            requests,
            runtime,
            events,
            editor: None,
            fetches: JoinSet::new(),
            diagnostics: JoinSet::new(),
            refresh_times: HashMap::new(),
            pending: HashMap::from([(source.name.clone(), pending)]),
            next_fetch: 5,
            quick_import: QuickImport::new(false),
        };
        let stale = SubscriptionFetch {
            kind: FetchKind::Existing {
                name: source.name.clone(),
                pending: PendingFetch {
                    generation: 4,
                    editing: false,
                },
            },
            result: Ok((
                Subscription {
                    nodes: vec![serde_json::json!({"type":"direct","tag":"obsolete"})],
                    ..source.clone()
                },
                None,
            )),
        };
        assert!(matches!(
            manager.complete_fetch(stale).await?,
            FetchCompletion::Superseded
        ));
        assert_eq!(
            manager
                .pending
                .get(&source.name)
                .map(|pending| pending.generation),
            Some(5)
        );
        assert_eq!(std::fs::read(&store_path)?, saved);
        assert_eq!(manager.subscription(0)?.nodes, source.nodes);
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn check_fixture(directory: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = directory.join("sing-box");
        std::fs::write(
            &path,
            concat!(
                "#!/bin/sh\n",
                "case \"$1\" in\n",
                "version) printf '%s\\n' 'sing-box version 1.14.10' ;;\n",
                "check) [ \"$2\" = '-c' ] && [ -s \"$3\" ] || exit 2\n",
                "  if grep -q fixture-unsupported \"$3\"; then\n",
                "    printf '%s\\n' 'FATAL unknown outbound type' >&2; exit 1\n",
                "  fi ;;\n",
                "*) exit 2 ;;\n",
                "esac\n",
            ),
        )?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    #[cfg(unix)]
    async fn next_event(events: &mut mpsc::Receiver<Event>) -> Event {
        time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("manager event timed out")
            .expect("manager events closed")
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[tokio::test]
    async fn notice_and_export_hide_credentials_and_respect_privacy_mode() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let data_dir = directory.path().to_owned();
        let mut settings = Settings {
            sing_box: None,
            config_path: data_dir.join("raw.json"),
            runtime_dir: data_dir.join("runtime"),
            data_dir: data_dir.clone(),
            settings_path: data_dir.join("settings.toml"),
            explicit_config: true,
            preferences: Default::default(),
        };
        let configured = "configured-fixture-key";
        let native = "native-fixture-key";
        let password = concat!("unrelated-", "fixture-value");
        settings.preferences.api_secret = configured.into();
        std::fs::write(&settings.settings_path, "")?;
        let config = serde_json::json!({"experimental": {"clash_api": {"secret": native}}});
        std::fs::write(&settings.config_path, serde_json::to_vec(&config)?)?;
        let mut store = Store::default();
        store.upsert(
            None,
            Subscription {
                name: "saved subscription".into(),
                url: "https://recorded.fixture.test/stored-path".into(),
                ..Default::default()
            },
        )?;
        store.save(&data_dir.join("subscriptions.json"))?;

        let (requests, _kernel) = mpsc::channel(1);
        let (runtime, _api) = mpsc::channel(1);
        let (commands, command_rx) = mpsc::channel(8);
        let (events, mut event_rx) = mpsc::channel(32);
        let (_configuration, configuration_rx) = mpsc::unbounded_channel();
        let manager = tokio::spawn(run(
            settings,
            command_rx,
            requests,
            runtime,
            events,
            None,
            configuration_rx,
        ));
        let text = format!(
            "https://recorded.fixture.test/stored-path https://unknown.fixture.test/private-path password=\x1b[31m{password}\x1b[0m {configured} {native} 203.0.113.9 example-node.fixture.test",
        );
        let disk = data_dir.join("logs/boxtui.log");
        commands.send(Command::EditorFailed(text.clone())).await?;
        let notice = next_notice(&mut event_rx).await.unwrap_err();
        let basic = std::fs::read_to_string(&disk)?;
        assert_eq!(basic, format!("ERROR {notice}\n"));
        assert_eq!(
            std::fs::metadata(&disk)?.permissions().mode() & 0o777,
            0o600
        );
        assert!(basic.contains("203.0.113.9"));
        assert!(basic.contains("example-node.fixture.test"));
        let excluded = [
            "recorded.fixture.test",
            "stored-path",
            "private-path",
            password,
            configured,
            native,
        ];
        for value in excluded {
            assert!(!basic.contains(value), "{value}");
        }

        commands.send(Command::ExportLogs(text.clone())).await?;
        let notice = next_notice(&mut event_rx).await.unwrap();
        let path = notice
            .strip_prefix("Exported ")
            .context("export notice missing path")?;
        let export = std::fs::read_to_string(path)?;
        for value in excluded {
            assert!(!export.contains(value), "{value}");
        }
        assert!(export.contains("203.0.113.9"));

        commands.send(Command::TogglePrivacy).await?;
        assert_eq!(
            next_notice(&mut event_rx).await,
            Ok("Privacy mask enabled".into())
        );
        commands.send(Command::EditorFailed(text.clone())).await?;
        let notice = next_notice(&mut event_rx).await.unwrap_err();
        let log = std::fs::read_to_string(&disk)?;
        assert_eq!(log.lines().last(), Some(format!("ERROR {notice}").as_str()));
        for value in excluded.into_iter().chain([
            "203.0.113.9",
            "example-node.fixture.test",
            "unknown.fixture.test",
        ]) {
            assert!(!notice.contains(value), "{value}");
        }

        drop(commands);
        manager.await??;
        Ok(())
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
