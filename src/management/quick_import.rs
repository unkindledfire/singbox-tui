use super::*;

const PENDING_FILE: &str = ".quick-import.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickImportState {
    Idle,
    Fetching,
    ConfirmUpdate {
        name: String,
    },
    AwaitingKernel,
    InstallingKernel,
    Validating,
    Compiling,
    Applying,
    Ready {
        profile: String,
        nodes: usize,
    },
    Failed {
        stage: &'static str,
        message: String,
    },
}

pub(super) struct QuickImport {
    pub(super) kernel_available: bool,
    fetch: Option<u64>,
    confirmation_requested: bool,
    update_confirmed: bool,
}

impl QuickImport {
    pub(super) fn new(kernel_available: bool) -> Self {
        Self {
            kernel_available,
            fetch: None,
            confirmation_requested: false,
            update_confirmed: false,
        }
    }
}

pub(super) struct QuickImportRequest {
    generation: u64,
    automatic_name: bool,
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    source: Subscription,
    automatic_name: bool,
}

impl Manager {
    fn pending_import(&self) -> PathBuf {
        self.settings.data_dir.join(PENDING_FILE)
    }

    pub(super) async fn quick_pending(&self) -> bool {
        tokio::fs::try_exists(self.pending_import())
            .await
            .unwrap_or(false)
    }

    pub(super) async fn quick_target(&self) -> String {
        if self.settings.explicit_config {
            return "Start boxtui without --config to use Quick Import".into();
        }
        let directory = self.settings.data_dir.clone();
        background(move || {
            let library = Library::new(&directory);
            let (name, _, _) = target_profile(&library)?;
            Ok(name)
        })
        .await
        .unwrap_or_else(|_| "Default managed profile".into())
    }

    pub(super) async fn begin_quick_import(&mut self, url: String, name: Option<String>) {
        let result = async {
            ensure!(
                !self.settings.explicit_config,
                "Restart boxtui without --config to use Quick Import"
            );
            let name = name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let Some(name) = name {
                ensure!(
                    name.chars().count() <= 48 && !name.chars().any(char::is_control),
                    "Use up to 48 printable characters for the subscription name"
                );
            }
            let mut source = normalized_source(Subscription {
                name: name.unwrap_or("Subscription").to_owned(),
                url,
                ..Subscription::default()
            })?;
            if let Some(existing) = existing_source(&self.store, &source.url) {
                source = existing.clone();
                source.enabled = true;
            }
            self.clear_pending_import().await?;
            self.quick_import.confirmation_requested = false;
            self.quick_import.update_confirmed = false;
            self.quick_import.fetch = None;
            self.next_fetch += 1;
            let generation = self.next_fetch;
            self.fetch(
                source,
                FetchKind::Quick(QuickImportRequest {
                    generation,
                    automatic_name: name.is_none(),
                }),
            )?;
            self.quick_import.fetch = Some(generation);
            Ok(())
        }
        .await;
        match result {
            Ok(()) => self.quick_progress(QuickImportState::Fetching).await,
            Err(error) => self.quick_failure("Prepare import", error).await,
        }
    }

    pub(super) async fn complete_quick_fetch(
        &mut self,
        request: QuickImportRequest,
        fetched: Result<(Subscription, Option<String>)>,
    ) {
        if self.quick_import.fetch != Some(request.generation) {
            return;
        }
        self.quick_import.fetch = None;
        let result = async {
            let (mut source, title) = fetched?;
            ensure!(!source.nodes.is_empty(), "The subscription has no nodes");
            if request.automatic_name
                && existing_source(&self.store, &source.url).is_none()
                && let Some(title) = title
            {
                source.name = title;
            }
            let path = self.pending_import();
            background(move || {
                let candidate = Candidate {
                    source,
                    automatic_name: request.automatic_name,
                };
                let bytes = serde_json::to_vec(&candidate)?;
                write_atomic(&path, &bytes).context("Saving the pending import")
            })
            .await
        }
        .await;
        match result {
            Ok(()) => self.resume_quick_import(false).await,
            Err(error) => self.quick_failure("Fetch subscription", error).await,
        }
    }

    pub(super) async fn resume_quick_import(&mut self, install: bool) {
        if self.quick_import.fetch.is_some() {
            return;
        }
        let pending = self.read_pending_import().await;
        if self.settings.explicit_config && !matches!(pending, Ok(None)) {
            self.quick_failure(
                "Prepare import",
                anyhow::anyhow!("Restart boxtui without --config to use Quick Import"),
            )
            .await;
            return;
        }
        let candidate = match pending {
            Ok(candidate) => candidate,
            Err(error) => {
                self.quick_failure("Resume import", error).await;
                return;
            }
        };
        if let Some(existing) = candidate
            .as_ref()
            .and_then(|candidate| existing_source(&self.store, &candidate.source.url))
            && !self.quick_import.update_confirmed
        {
            if !install && std::mem::take(&mut self.quick_import.confirmation_requested) {
                self.quick_import.update_confirmed = true;
            } else {
                self.quick_import.confirmation_requested = true;
                self.quick_progress(QuickImportState::ConfirmUpdate {
                    name: self.redact_output(existing.name.clone()).await,
                })
                .await;
                return;
            }
        }
        if !self.quick_import.kernel_available {
            if !install {
                self.quick_progress(QuickImportState::AwaitingKernel).await;
                return;
            }
            self.quick_progress(QuickImportState::InstallingKernel)
                .await;
            if let Err(error) = self.install_quick_kernel().await {
                self.quick_failure("Install kernel", error).await;
                return;
            }
        }
        let Some(candidate) = candidate else {
            if install {
                if let Err(error) = self.compile_legacy_pending().await {
                    self.quick_failure("Compile pending subscriptions", error)
                        .await;
                    return;
                }
                self.quick_progress(QuickImportState::Idle).await;
                self.notice(Ok(
                    "sing-box is installed and ready to validate configurations".into(),
                ))
                .await;
            } else {
                self.quick_failure(
                    "Resume import",
                    anyhow::anyhow!("No pending import. Submit the subscription link to retry"),
                )
                .await;
            }
            return;
        };
        let mut stage = "Validate subscription";
        match self.apply_quick_import(candidate, &mut stage).await {
            Ok((profile, nodes)) => {
                self.quick_progress(QuickImportState::Ready { profile, nodes })
                    .await;
                if let Err(error) = self.clear_pending_import().await {
                    self.notice(Err(error)).await;
                }
            }
            Err(error) => self.quick_failure(stage, error).await,
        }
    }

    pub(super) async fn cancel_quick_import(&mut self) -> Result<()> {
        self.quick_import.fetch = None;
        self.quick_import.confirmation_requested = false;
        self.quick_import.update_confirmed = false;
        self.clear_pending_import().await?;
        self.quick_progress(QuickImportState::Idle).await;
        Ok(())
    }

    async fn clear_pending_import(&self) -> Result<()> {
        match tokio::fs::remove_file(self.pending_import()).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("Removing the pending import"),
        }
    }

    async fn read_pending_import(&self) -> Result<Option<Candidate>> {
        let path = self.pending_import();
        background(move || {
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error).context("Reading the pending import"),
            };
            let candidate = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("Invalid pending import"))?;
            Ok(Some(candidate))
        })
        .await
    }

    async fn install_quick_kernel(&mut self) -> Result<()> {
        let (path, version) = self.download_kernel().await?;
        self.set_available_kernel(path, &version).await
    }

    pub(super) async fn set_available_kernel(
        &mut self,
        path: PathBuf,
        version: &str,
    ) -> Result<()> {
        let settings = self.settings.clone();
        let executable = path.clone();
        background(move || {
            let (file, bytes) = settings.kernel_update(&executable)?;
            write_atomic(&file, &bytes).context("Saving the installed kernel path")
        })
        .await?;
        self.requests
            .send(core::Command::SetExecutable(Some(path.clone())))
            .await
            .context("Kernel controller disconnected")?;
        self.settings.preferences.kernel_version = crate::config::KernelVersion::parse(version);
        self.settings.sing_box = Some(path);
        self.quick_import.kernel_available = true;
        Ok(())
    }

    async fn compile_legacy_pending(&mut self) -> Result<()> {
        let settings = self.settings.clone();
        let (store, promoted) = self.validated_pending_store(&settings).await;
        if !promoted {
            return Ok(());
        }
        if let Some((profile, rendered)) = self
            .profile_for_installed_kernel(&settings, Arc::clone(&store), promoted)
            .await?
        {
            let store_path = self.store_path.clone();
            let candidate = Arc::clone(&store);
            let name = profile.clone();
            let updates = background(move || {
                let library = Library::new(&settings.data_dir);
                Ok(vec![
                    store_update(store_path, &candidate)?,
                    file_update(library.selection_update(Some(&name))?),
                ])
            })
            .await?;
            self.apply(rendered, updates).await?;
            self.active = Some(profile);
            self.store = store;
        } else {
            self.persist(store).await?;
        }
        Ok(())
    }

    async fn apply_quick_import(
        &mut self,
        candidate: Candidate,
        stage: &mut &'static str,
    ) -> Result<(String, usize)> {
        self.quick_progress(QuickImportState::Validating).await;
        let store_path = self.store_path.clone();
        let current = Arc::clone(&self.store);
        let settings = self.settings.clone();
        let (updated, subscription, nodes, probe) = background(move || {
            let (store, index) = prepare_store(&current, candidate)?;
            let source = &store.subscriptions[index];
            let nodes = source.outbound_counts()?.proxies;
            ensure!(
                nodes > 0,
                "No proxy outbounds match the subscription filters"
            );
            let library = Library::new(&settings.data_dir);
            let probe = subscription_probe(&library, &store, index)?;
            let name = source.name.clone();
            Ok((store, name, nodes, probe))
        })
        .await?;
        self.preflight_subscription(self.settings.sing_box.as_deref(), &probe, None)
            .await?;

        *stage = "Compile managed profile";
        self.quick_progress(QuickImportState::Compiling).await;
        let store = Arc::new(updated);
        let for_render = Arc::clone(&store);
        let settings = self.settings.clone();
        let selected = subscription.clone();
        let (profile, rendered, updates) = background(move || {
            let library = Library::new(&settings.data_dir);
            let (name, mut profile, mut modified) = target_profile(&library)?;
            if (modified || !profile.subscriptions.is_empty())
                && !profile.subscriptions.contains(&selected)
            {
                profile.subscriptions.push(selected);
                modified = true;
            }
            let rendered = library.render_managed(&profile, &settings.preferences, &for_render)?;
            let mut updates = vec![
                store_update(store_path, &for_render)?,
                file_update(library.selection_update(Some(&name))?),
            ];
            if modified {
                updates.push(file_update((
                    library.profiles.join(format!("{name}.toml")),
                    toml::to_string_pretty(&profile)?.into_bytes(),
                )));
            }
            Ok((name, rendered, updates))
        })
        .await?;

        *stage = "Apply configuration";
        self.quick_progress(QuickImportState::Applying).await;
        let (reply, result) = oneshot::channel();
        self.requests
            .send(core::Command::ApplyAndStart(
                rendered.clone(),
                updates,
                reply,
            ))
            .await
            .context("Kernel controller disconnected")?;
        result.await.context("Kernel controller disconnected")??;

        self.store = store;
        self.pending.remove(&subscription);
        self.active = Some(profile.clone());
        self.rendered = Some(Arc::new(rendered));
        let library = Library::new(&self.settings.data_dir);
        match background(move || library.list()).await {
            Ok(entries) => self.profiles = entries,
            Err(error) => self.notice(Err(error)).await,
        }
        Ok((profile, nodes))
    }

    async fn quick_progress(&self, state: QuickImportState) {
        self.send(Event::QuickImport(state)).await;
    }

    pub(super) async fn quick_failure(&self, stage: &'static str, error: anyhow::Error) {
        let message = self.record_notice("ERROR", format!("{error:#}")).await;
        self.quick_progress(QuickImportState::Failed { stage, message })
            .await;
    }
}

fn existing_source<'a>(store: &'a Store, url: &str) -> Option<&'a Subscription> {
    store
        .subscriptions
        .iter()
        .find(|item| same_url(&item.url, url))
}

fn same_url(left: &str, right: &str) -> bool {
    left == right
        || url::Url::parse(left)
            .ok()
            .zip(url::Url::parse(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn prepare_store(current: &Store, mut candidate: Candidate) -> Result<(Store, usize)> {
    let mut store = current.clone();
    let source = &mut candidate.source;
    source.needs_validation = false;
    source.enabled = true;
    let index = store
        .subscriptions
        .iter()
        .position(|item| same_url(&item.url, &source.url));
    if let Some(index) = index {
        let existing = &store.subscriptions[index];
        let mut replacement = existing.clone();
        replacement.nodes = std::mem::take(&mut source.nodes);
        replacement.usage = source.usage;
        replacement.updated_at = source.updated_at;
        replacement.enabled = true;
        replacement.needs_validation = false;
        store.replace_fetched(index, replacement)?;
        return Ok((store, index));
    }
    let used = |name: &str| {
        store
            .subscriptions
            .iter()
            .any(|item| item.name.eq_ignore_ascii_case(name))
    };
    let base = &source.name;
    if (candidate.automatic_name && base == "Subscription") || used(base) {
        let base = if base.is_empty() {
            "Subscription"
        } else {
            base
        };
        let next = (1..).map(|number| format!("{base} {number}"));
        source.name = next
            .into_iter()
            .find(|name| !used(name))
            .context("No subscription name is available")?;
    }
    let index = store.subscriptions.len();
    store.insert_imported(candidate.source)?;
    Ok((store, index))
}

fn target_profile(library: &Library) -> Result<(String, profiles::Profile, bool)> {
    let entries = library.list()?;
    for name in std::iter::once("Default".into())
        .chain(std::iter::once("Quick Import".into()))
        .chain((2..).map(|number| format!("Quick Import {number}")))
    {
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(&name))
        {
            if let Ok(profile) = entry.read()
                && profile.raw_config.is_none()
            {
                return Ok((entry.name.clone(), profile, false));
            }
        } else {
            return Ok((
                name,
                profiles::Profile {
                    urltest: true,
                    ..profiles::Profile::default()
                },
                true,
            ));
        }
    }
    unreachable!("finite profile library")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(name: &str, url: &str, tag: &str) -> Subscription {
        Subscription {
            name: name.into(),
            url: url.into(),
            nodes: vec![json!({"type":"socks","tag":tag,"server":"127.0.0.1","server_port":1080})],
            ..Subscription::default()
        }
    }

    #[test]
    fn duplicate_address_keeps_subscription_name_and_preferences() -> Result<()> {
        let original = Subscription {
            enabled: false,
            prefix: "existing: ".into(),
            refresh_minutes: Some(15),
            ..source("saved", "https://fixture.test/feed", "old")
        };
        let current = Store {
            subscriptions: vec![original.clone()],
            ..Store::default()
        };
        let candidate = Candidate {
            source: source("new name", "https://FIXTURE.TEST/feed", "new"),
            automatic_name: false,
        };
        let (updated, index) = prepare_store(&current, candidate)?;
        assert_eq!(updated.subscriptions.len(), 1);
        let item = &updated.subscriptions[index];
        assert_eq!(item.name, original.name);
        assert_eq!(item.prefix, original.prefix);
        assert_eq!(item.refresh_minutes, original.refresh_minutes);
        assert!(item.enabled);
        assert_eq!(item.nodes[0]["tag"], "new");
        assert_eq!(current.subscriptions[index].nodes[0]["tag"], "old");
        Ok(())
    }

    #[test]
    fn repeated_names_and_outbound_tags_are_disambiguated() -> Result<()> {
        let current = Store {
            subscriptions: vec![source(
                "My subscription",
                "https://fixture.test/old",
                "node",
            )],
            ..Store::default()
        };
        let (updated, index) = prepare_store(
            &current,
            Candidate {
                source: source("My subscription", "https://fixture.test/new", "node"),
                automatic_name: true,
            },
        )?;
        let added = &updated.subscriptions[index];
        assert_eq!(added.name, "My subscription 1");
        assert_eq!(added.outbounds()?[0]["tag"], "My subscription 1: node");
        Ok(())
    }

    #[test]
    fn default_native_profile_is_kept() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let library = Library::new(temp.path());
        library.init()?;
        let default = library.profiles.join("Default.toml");
        let original = b"raw_config = \"custom.json\"\n";
        std::fs::write(&default, original)?;
        let (name, profile, new_file) = target_profile(&library)?;
        assert_eq!(name, "Quick Import");
        assert!(profile.raw_config.is_none());
        assert!(new_file);
        assert_eq!(std::fs::read(default)?, original);
        assert!(!library.profiles.join("Quick Import.toml").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_candidate_resumes_and_retries_apply_without_losing_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = dir.path().to_owned();
        let library = Library::new(&data);
        library.init()?;
        let settings = Settings {
            config_path: data.join("runtime/config.json"),
            runtime_dir: data.join("runtime"),
            data_dir: data.clone(),
            settings_path: data.join("settings.toml"),
            sing_box: None,
            explicit_config: false,
            preferences: Default::default(),
        };
        std::fs::create_dir_all(&settings.runtime_dir)?;
        let store_path = data.join("subscriptions.json");
        let store = Store {
            subscriptions: vec![source("saved", "https://fixture.test/saved", "old-node")],
            ..Store::default()
        };
        store.save(&store_path)?;
        let saved = std::fs::read(&store_path)?;
        let (requests, mut kernel) = mpsc::channel(2);
        let (runtime, _runtime) = mpsc::channel(1);
        let (events, mut event_rx) = mpsc::channel(22);
        let mut manager = Manager {
            settings,
            store: Arc::new(store),
            store_path: store_path.clone(),
            library,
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
            pending: HashMap::new(),
            next_fetch: 1,
            quick_import: QuickImport::new(false),
        };
        manager.quick_import.fetch = Some(1);
        manager
            .complete_quick_fetch(
                QuickImportRequest {
                    generation: 1,
                    automatic_name: true,
                },
                Ok((
                    source("Subscription", "https://fixture.test/new", "new-node"),
                    Some("Provider".into()),
                )),
            )
            .await;
        assert!(matches!(
            event_rx.recv().await,
            Some(Event::QuickImport(QuickImportState::AwaitingKernel))
        ));
        assert!(manager.quick_pending().await);
        assert_eq!(std::fs::read(&store_path)?, saved);

        // Supply a local check fixture in place of a network download.
        let fixture = super::super::tests::check_fixture(&data)?;
        manager.settings.sing_box = Some(fixture);
        manager.quick_import.kernel_available = true;
        let observed_store_path = store_path.clone();
        let supervisor = tokio::spawn(async move {
            let Some(core::Command::ApplyAndStart(rendered, updates, reply)) = kernel.recv().await
            else {
                anyhow::bail!("Expected a configuration transaction");
            };
            assert!(String::from_utf8(rendered.bytes)?.contains("new-node"));
            let store_update = updates
                .iter()
                .find(|update| update.path == observed_store_path)
                .context("Missing store update")?;
            let candidate: Store = serde_json::from_slice(
                store_update
                    .bytes
                    .as_deref()
                    .context("Missing candidate store")?,
            )?;
            assert_eq!(candidate.subscriptions[1].name, "Provider");
            let _ = reply.send(Err(anyhow::anyhow!("Candidate failed to start")));

            let Some(core::Command::ApplyAndStart(_, updates, reply)) = kernel.recv().await else {
                anyhow::bail!("Expected retry to submit a configuration transaction");
            };
            for update in updates {
                let bytes = update.bytes.context("Missing transaction data")?;
                write_atomic(&update.path, &bytes)?;
            }
            let _ = reply.send(Ok(()));
            Ok::<_, anyhow::Error>(())
        });
        tokio::time::timeout(Duration::from_secs(5), manager.resume_quick_import(false)).await?;
        assert_eq!(manager.store.subscriptions.len(), 1);
        assert_eq!(std::fs::read(&store_path)?, saved);
        assert!(manager.quick_pending().await);
        let mut failed = false;
        while let Ok(event) = event_rx.try_recv() {
            if let Event::QuickImport(QuickImportState::Failed { stage, message }) = event {
                assert_eq!(stage, "Apply configuration");
                assert!(message.contains("Candidate failed to start"));
                failed = true;
            }
        }
        assert!(failed);

        tokio::time::timeout(Duration::from_secs(5), manager.resume_quick_import(false)).await?;
        tokio::time::timeout(Duration::from_secs(5), supervisor).await???;
        assert!(!manager.quick_pending().await);
        assert_eq!(manager.active.as_deref(), Some("Default"));
        assert_eq!(Store::load(&store_path)?.subscriptions[1].name, "Provider");
        assert_eq!(manager.profiles[0].read()?.subscriptions, vec!["Provider"]);
        let mut ready = false;
        while let Ok(event) = event_rx.try_recv() {
            if let Event::QuickImport(QuickImportState::Ready { profile, nodes }) = event {
                assert_eq!(profile, "Default");
                assert_eq!(nodes, 1);
                ready = true;
            }
        }
        assert!(ready);
        Ok(())
    }
}
