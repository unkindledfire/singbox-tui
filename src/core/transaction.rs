use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::{fs, task};

use crate::config::{Settings, profiles::Rendered, write_atomic};

const JOURNAL: &str = "config.pending.json";
const CURRENT: &str = "config.json";
const CURRENT_CWD: &str = "config.cwd";
const BACKUP: &str = "config.last_good.json";
const BACKUP_CWD: &str = "config.last_good.cwd";
const BACKUP_STATE: &str = "config.last_good.meta.json";
pub(crate) const RAW_OVERLAY_BASE: &str = "raw-overlay-base.json";

#[derive(Clone, Serialize, Deserialize)]
pub struct FileUpdate {
    pub path: PathBuf,
    #[serde(with = "encoded_bytes")]
    pub bytes: Option<Vec<u8>>,
}

mod encoded_bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        bytes
            .as_ref()
            .map(|bytes| STANDARD.encode(bytes))
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|encoded| STANDARD.decode(encoded).map_err(serde::de::Error::custom))
            .transpose()
    }
}

pub(super) fn management_paths(settings: &Settings) -> [PathBuf; 4] {
    [
        settings.settings_path.clone(),
        settings.data_dir.join("profiles/.active.toml"),
        settings.runtime_dir.join(RAW_OVERLAY_BASE),
        settings.data_dir.join("subscriptions.json"),
    ]
}

// Only a direct child of the same directory as the managed selection
// may be journaled as a profile. Apply this check again on crash recovery.
fn management_file(path: &Path, allowed: &[PathBuf]) -> bool {
    allowed.iter().any(|file| file == path)
        || allowed.get(1).is_some_and(|selection| {
            path.parent() == selection.parent()
                && path.extension().is_some_and(|ext| ext == "toml")
                && path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .is_some_and(crate::config::profiles::valid_name)
        })
}

pub(super) fn validate_management_updates(
    updates: &[FileUpdate],
    allowed: &[PathBuf],
) -> Result<()> {
    for update in updates {
        ensure!(
            management_file(&update.path, allowed),
            "invalid configuration metadata path"
        );
    }
    Ok(())
}

impl FileUpdate {
    fn new(path: PathBuf, bytes: Vec<u8>) -> Self {
        Self {
            path,
            bytes: Some(bytes),
        }
    }

    async fn capture(&self) -> Result<Self> {
        let bytes = match fs::symlink_metadata(&self.path).await {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "transaction target must be a regular file"
                );
                Some(
                    fs::read(&self.path)
                        .await
                        .context("reading transaction target")?,
                )
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("checking transaction target"),
        };
        Ok(Self {
            path: self.path.clone(),
            bytes,
        })
    }

    fn write(&self) -> Result<()> {
        match &self.bytes {
            Some(bytes) => {
                write_atomic(&self.path, bytes).context("writing configuration transaction")?
            }
            None => remove_if_present(&self.path)
                .context("removing configuration transaction target")?,
        }
        sync_parent(&self.path)
    }
}

#[derive(Clone)]
pub(super) struct Previous {
    pub(super) rendered: Rendered,
    pub(super) metadata: Metadata,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Metadata {
    pub(super) executable: Option<PathBuf>,
    pub(super) files: Vec<FileUpdate>,
}

impl Previous {
    pub(super) async fn capture(
        rendered: Rendered,
        executable: Option<PathBuf>,
        updates: &[FileUpdate],
    ) -> Result<Self> {
        let mut files = Vec::with_capacity(updates.len());
        for update in updates {
            files.push(update.capture().await?);
        }
        Ok(Self {
            rendered,
            metadata: Metadata { executable, files },
        })
    }

    pub(super) async fn load(runtime: &Path) -> Result<Self> {
        let bytes = fs::read(runtime.join(BACKUP))
            .await
            .context("No previous validated configuration")?;
        let cwd = fs::read(runtime.join(BACKUP_CWD)).await?;
        let metadata = match fs::read(runtime.join(BACKUP_STATE)).await {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("reading previous configuration metadata")?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Metadata::default(),
            Err(error) => return Err(error).context("reading previous configuration metadata"),
        };
        Ok(Self {
            rendered: Rendered {
                bytes,
                working_dir: serde_json::from_slice(&cwd)?,
            },
            metadata,
        })
    }

    pub(super) fn changes(&self, runtime: &Path) -> Result<Vec<FileUpdate>> {
        Ok(vec![
            FileUpdate::new(runtime.join(BACKUP), self.rendered.bytes.clone()),
            FileUpdate::new(
                runtime.join(BACKUP_CWD),
                serde_json::to_vec(&self.rendered.working_dir)?,
            ),
            FileUpdate::new(
                runtime.join(BACKUP_STATE),
                serde_json::to_vec(&self.metadata)?,
            ),
        ])
    }
}

pub(super) fn current(runtime: &Path, rendered: &Rendered) -> Result<[FileUpdate; 2]> {
    Ok([
        FileUpdate::new(runtime.join(CURRENT), rendered.bytes.clone()),
        FileUpdate::new(
            runtime.join(CURRENT_CWD),
            serde_json::to_vec(&rendered.working_dir)?,
        ),
    ])
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    undo: Vec<FileUpdate>,
    pub(super) snapshot: Option<PathBuf>,
    pub(super) in_place: bool,
}

impl Journal {
    pub(super) async fn begin(
        runtime: &Path,
        changes: &[FileUpdate],
        snapshot: Option<&Path>,
        in_place: bool,
    ) -> Result<Self> {
        let mut undo = Vec::with_capacity(changes.len());
        for change in changes {
            undo.push(change.capture().await?);
        }
        if in_place {
            let path = snapshot.context("missing hot reload snapshot")?;
            undo.push(
                FileUpdate {
                    path: path.to_path_buf(),
                    bytes: None,
                }
                .capture()
                .await?,
            );
        }
        let journal = Self {
            undo,
            snapshot: snapshot.map(Path::to_path_buf),
            in_place,
        };
        let path = runtime.join(JOURNAL);
        ensure!(
            !fs::try_exists(&path).await?,
            "pending configuration transaction requires recovery"
        );
        task::spawn_blocking(move || {
            let bytes = serde_json::to_vec(&journal)?;
            write_atomic(&path, &bytes).context("saving configuration recovery journal")?;
            sync_parent(&path)?;
            Ok(journal)
        })
        .await?
    }

    pub(super) async fn recover(runtime: &Path, settings: &Settings) -> Result<Option<Self>> {
        let path = runtime.join(JOURNAL);
        let bytes = match fs::symlink_metadata(&path).await {
            Ok(metadata) => {
                ensure!(metadata.is_file(), "invalid configuration recovery journal");
                fs::read(path).await?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("checking configuration recovery journal"),
        };
        let journal: Self =
            serde_json::from_slice(&bytes).context("reading configuration recovery journal")?;
        if let Some(snapshot) = &journal.snapshot {
            ensure!(
                super::kernel::is_snapshot(snapshot, runtime),
                "invalid recovery snapshot path"
            );
        }
        let management_paths = management_paths(settings);
        for update in &journal.undo {
            let path = &update.path;
            let local_name = path.file_name().and_then(|name| name.to_str());
            let runtime_file = path.parent() == Some(runtime)
                && matches!(
                    local_name,
                    Some(CURRENT | CURRENT_CWD | BACKUP | BACKUP_CWD | BACKUP_STATE)
                );
            let management_file = management_file(path, &management_paths);
            let reload_file = journal.in_place && journal.snapshot.as_ref() == Some(path);
            ensure!(
                runtime_file || management_file || reload_file,
                "invalid recovery transaction path"
            );
        }
        Ok(Some(journal))
    }

    pub(super) async fn restore(self) -> Result<()> {
        task::spawn_blocking(move || {
            for previous in &self.undo {
                previous.write()?;
            }
            Ok(())
        })
        .await?
    }

    pub(super) async fn commit(runtime: &Path, changes: Vec<FileUpdate>) -> Result<()> {
        let path = runtime.join(JOURNAL);
        task::spawn_blocking(move || {
            for change in &changes {
                change.write()?;
            }
            remove_if_present(&path)?;
            sync_parent(&path)
        })
        .await?
    }

    pub(super) async fn finish_restore(runtime: &Path) -> Result<()> {
        Self::commit(runtime, Vec::new()).await
    }
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = path.parent().context("configuration path has no parent")?;
        if parent.exists() {
            std::fs::File::open(parent)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_transaction_restricts_store_and_profile_paths() {
        let paths = [
            "settings.toml",
            "data/profiles/.active.toml",
            "runtime/base.json",
            "data/subscriptions.json",
        ]
        .map(PathBuf::from);
        for path in [
            "data/subscriptions.json",
            "data/profiles/Default.toml",
            "data/profiles/Quick Import 2.toml",
        ] {
            assert!(management_file(Path::new(path), &paths));
        }
        for path in [
            "subscriptions.json",
            "data/profiles/.other.toml",
            "data/profiles/../escape.toml",
            "data/profiles/Default.json",
            "outside/other.toml",
        ] {
            assert!(!management_file(Path::new(path), &paths));
        }
    }

    #[tokio::test]
    async fn recovery_restores_the_native_overlay_base() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let runtime = directory.path().to_owned();
        let settings = Settings {
            settings_path: runtime.join("settings.toml"),
            config_path: runtime.join(CURRENT),
            runtime_dir: runtime.clone(),
            data_dir: runtime.clone(),
            sing_box: None,
            explicit_config: false,
            preferences: Default::default(),
        };
        let baseline = runtime.join(RAW_OVERLAY_BASE);
        std::fs::write(&baseline, b"old native overlay base")?;
        let update = FileUpdate::new(baseline.clone(), b"new native overlay base".to_vec());
        validate_management_updates(std::slice::from_ref(&update), &management_paths(&settings))?;
        Journal::begin(&runtime, std::slice::from_ref(&update), None, false).await?;
        update.write()?;
        let journal = Journal::recover(&runtime, &settings)
            .await?
            .context("journal missing")?;
        journal.restore().await?;
        Journal::finish_restore(&runtime).await?;
        assert_eq!(std::fs::read(baseline)?, b"old native overlay base");
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_file_sequence_recovers_the_whole_previous_config() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = directory.path();
        let initial = Rendered {
            bytes: b"{}".to_vec(),
            working_dir: runtime.to_path_buf(),
        };
        for change in current(runtime, &initial).unwrap() {
            change.write().unwrap();
        }
        let candidate = Rendered {
            bytes: br#"{"route":{}}"#.to_vec(),
            working_dir: runtime.join("elsewhere"),
        };
        let changes = current(runtime, &candidate).unwrap();
        drop(
            Journal::begin(runtime, &changes, None, false)
                .await
                .unwrap(),
        );
        changes[0].write().unwrap();
        assert!(runtime.join(JOURNAL).is_file());

        let path = runtime.join(JOURNAL);
        let recovered: Journal = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        recovered.restore().await.unwrap();
        Journal::finish_restore(runtime).await.unwrap();
        assert_eq!(std::fs::read(runtime.join(CURRENT)).unwrap(), initial.bytes);
        let cwd: PathBuf =
            serde_json::from_slice(&std::fs::read(runtime.join(CURRENT_CWD)).unwrap()).unwrap();
        assert_eq!(cwd, initial.working_dir);
        assert!(!path.exists());
    }
}
