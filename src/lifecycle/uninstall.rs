use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;

use crate::core::{
    ownership::{RuntimeOwnership, detect},
    uninstall as managed,
};

use super::{
    HOOK_BEGIN, HOOK_END, Installation, LEGACY_HOOK_BEGIN, PATH_HOOK, ScriptInstallation,
    check_self, dpkg, effective_user, owned_file, path_script_for, quote_path,
};

struct StartupEdit {
    path: PathBuf,
    original: Vec<u8>,
    cleaned: Vec<u8>,
}

impl StartupEdit {
    fn apply(&self) -> Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        let parent = self
            .path
            .parent()
            .context("shell startup file has no parent")?;
        let mut stage = NamedTempFile::new_in(parent)?;
        stage.write_all(&self.cleaned)?;
        stage.as_file().set_permissions(metadata.permissions())?;
        stage.as_file().sync_all()?;
        ensure!(
            owned_file(&self.path)?.as_deref() == Some(&self.original),
            "shell startup file changed during uninstall"
        );
        stage.persist(&self.path)?;
        Ok(())
    }
}

struct ScriptCleanup {
    installation: ScriptInstallation,
    startup_edits: Vec<StartupEdit>,
    path_script: Option<Vec<u8>>,
}

impl ScriptCleanup {
    fn prepare(installation: ScriptInstallation) -> Result<Self> {
        let mut startup_edits = Vec::new();
        for path in &installation.startup_files {
            let bytes = match owned_file(path) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!(
                        "Preserving shell startup file {} ({error})",
                        quote_path(path)
                    );
                    continue;
                }
            };
            if let Some(cleaned) = strip_path_hooks(&bytes) {
                startup_edits.push(StartupEdit {
                    path: path.clone(),
                    original: bytes,
                    cleaned,
                });
            }
        }
        let expected = installation
            .executable
            .parent()
            .and_then(path_script_for)
            .map(String::into_bytes);
        let actual = match owned_file(&installation.path_script) {
            Ok(actual) => actual,
            Err(error) => {
                eprintln!(
                    "Preserving PATH script {} ({error})",
                    quote_path(&installation.path_script)
                );
                None
            }
        };
        let path_script = match (expected, actual) {
            (Some(expected), Some(actual)) if actual == expected => Some(expected),
            (_, Some(_)) => {
                eprintln!(
                    "Preserving modified PATH script {}",
                    quote_path(&installation.path_script)
                );
                None
            }
            _ => None,
        };
        Ok(Self {
            installation,
            startup_edits,
            path_script,
        })
    }

    fn show(&self) {
        println!(
            "Remove executable {}",
            quote_path(&self.installation.executable)
        );
        for edit in &self.startup_edits {
            println!("Remove boxtui PATH block from {}", quote_path(&edit.path));
        }
        if self.path_script.is_some() {
            println!(
                "Remove PATH script {}",
                quote_path(&self.installation.path_script)
            );
        }
        if let Some(path) = &self.installation.manifest {
            println!("Remove install manifest {}", quote_path(path));
        }
    }

    fn apply(self) -> Result<()> {
        let install = self.installation;
        check_self(&install.executable)?;
        for edit in self.startup_edits {
            edit.apply().with_context(|| {
                format!("cleaning {} (executable retained)", quote_path(&edit.path))
            })?;
        }
        if let Some(original) = self.path_script.as_deref() {
            ensure!(
                owned_file(&install.path_script)?.as_deref() == Some(original),
                "PATH script changed during uninstall (executable retained)"
            );
        }
        check_self(&install.executable)?;
        fs::remove_file(&install.executable)
            .with_context(|| format!("removing {}", quote_path(&install.executable)))?;
        if self.path_script.is_some() {
            fs::remove_file(&install.path_script).with_context(|| {
                format!(
                    "executable removed. Remaining PATH script {}",
                    quote_path(&install.path_script)
                )
            })?;
        }
        if let Some(path) = install.manifest {
            fs::remove_file(&path).with_context(|| {
                format!(
                    "executable removed. Remaining manifest {}",
                    quote_path(&path)
                )
            })?;
        }
        Ok(())
    }
}

fn strip_path_hooks(bytes: &[u8]) -> Option<Vec<u8>> {
    let lines: Vec<_> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let mut cleaned = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < lines.len() {
        if match_lines(&lines[index..], &[HOOK_BEGIN, PATH_HOOK, HOOK_END]) {
            index += 3;
        } else if match_lines(&lines[index..], &[LEGACY_HOOK_BEGIN, PATH_HOOK]) {
            index += 2;
        } else {
            cleaned.extend_from_slice(lines[index]);
            index += 1;
        }
    }
    (cleaned.len() != bytes.len()).then_some(cleaned)
}

fn match_lines(lines: &[&[u8]], pattern: &[&str]) -> bool {
    lines.len() >= pattern.len()
        && lines
            .iter()
            .zip(pattern)
            .all(|(line, expected)| line.strip_suffix(b"\n").unwrap_or(line) == expected.as_bytes())
}

struct DataPaths {
    runtime: PathBuf,
    preserve: Vec<PathBuf>,
    purge: Vec<PathBuf>,
}

impl DataPaths {
    fn resolve(custom: Option<&Path>, purge: bool) -> Result<Self> {
        ensure!(
            !purge || custom.is_none(),
            "automatic purge is limited to the default application directories. Custom --data-dir contents are preserved"
        );
        let (config, data) = if let Some(path) = custom {
            let path = std::path::absolute(path)?;
            (path.clone(), path)
        } else {
            (
                dirs::config_dir()
                    .context("unable to locate the default user config directory")?
                    .join("boxtui"),
                dirs::data_dir()
                    .context("unable to locate the default user data directory")?
                    .join("boxtui"),
            )
        };
        let mut preserve = vec![config, data.clone()];
        preserve.sort();
        preserve.dedup();
        let mut removal = Vec::new();
        if purge {
            // The fixed legacy installer prefix may differ from XDG_CONFIG_HOME.
            // Its manifest and path script can be removed precisely without removing the entire directory.
            for path in &preserve {
                if check_purge_dir(path)?
                    && !removal
                        .iter()
                        .any(|parent: &PathBuf| path.starts_with(parent))
                {
                    removal.push(path.clone());
                }
            }
        }
        Ok(Self {
            runtime: data.join("runtime"),
            preserve,
            purge: removal,
        })
    }

    fn show(&self) {
        for path in &self.preserve {
            if self.purge.iter().any(|dir| path.starts_with(dir)) {
                println!("Purge app data directory {}", quote_path(path));
            } else if self.purge.is_empty() {
                println!(
                    "Keep configurations and subscriptions in {}",
                    quote_path(path)
                );
            }
        }
    }

    fn purge(&self) -> Result<()> {
        for path in &self.purge {
            if check_purge_dir(path)? {
                fs::remove_dir_all(path)
                    .with_context(|| format!("remaining app data at {}", quote_path(path)))?;
            }
        }
        Ok(())
    }
}

fn check_purge_dir(path: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("checking {}", quote_path(path))),
    };
    ensure!(
        path.file_name() == Some(OsStr::new("boxtui"))
            && metadata.is_dir()
            && metadata.uid() == effective_user()
            && metadata.mode() & 0o002 == 0
            && fs::canonicalize(path)? == path,
        "cannot safely purge {}",
        quote_path(path)
    );
    Ok(true)
}

enum Cleanup {
    Script(ScriptCleanup),
    Debian(PathBuf),
}

pub(crate) async fn uninstall(custom: Option<&Path>, purge: bool, dry_run: bool) -> Result<()> {
    let paths = DataPaths::resolve(custom, purge)?;
    let cleanup = match Installation::detect()? {
        Installation::Script(install) => Cleanup::Script(ScriptCleanup::prepare(install)?),
        Installation::Debian(executable) => Cleanup::Debian(executable),
        Installation::Unknown(path) => bail!(
            "installation source for {} is unknown. Remove it via the original installation method. User data was kept",
            quote_path(&path)
        ),
    };
    let ownership = detect(&paths.runtime).await;
    match ownership {
        RuntimeOwnership::Managed { pid } => {
            println!("Stop managed kernel (PID {pid}) after verifying ownership");
        }
        RuntimeOwnership::Stopped => {
            println!("No running managed kernel in the selected data directory.");
        }
        RuntimeOwnership::ExternalService { .. } => {
            println!("Blocked by active boxtui-core.service");
        }
        RuntimeOwnership::Conflict { .. } | RuntimeOwnership::Unknown => {
            println!("Blocked by {}", ownership.label());
        }
    }
    match &cleanup {
        Cleanup::Script(script) => script.show(),
        Cleanup::Debian(path) => println!("Remove Debian package boxtui ({}).", quote_path(path)),
    }
    paths.show();
    if dry_run {
        return Ok(());
    }
    ensure!(
        !ownership.blocks_mutation(),
        "cannot uninstall while the external service is active or its state is unknown"
    );
    if !matches!(
        prompt("Uninstall boxtui? [y/N] ")?
            .to_ascii_lowercase()
            .as_str(),
        "y" | "yes"
    ) {
        println!("Cancelled.");
        return Ok(());
    }
    if purge && prompt("Type purge to delete the listed user data directories: ")? != "purge" {
        println!("Cancelled.");
        return Ok(());
    }
    managed::with_stopped_managed_kernel(&paths.runtime, || {
        match cleanup {
            Cleanup::Script(script) => script.apply()?,
            Cleanup::Debian(_) => ensure!(
                dpkg(&[OsStr::new("--remove"), OsStr::new("boxtui")])?.success(),
                "Debian package manager could not remove boxtui"
            ),
        }
        paths.purge()?;
        Ok(())
    })
    .await?;
    println!("boxtui was uninstalled.");
    Ok(())
}

fn prompt(message: &str) -> Result<String> {
    print!("{message}");
    io::stdout().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    Ok(response.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_only_complete_exact_path_blocks() {
        let expected =
            format!("export MINE=1\n{PATH_HOOK}\n{HOOK_BEGIN}\n{PATH_HOOK} # custom\n{HOOK_END}\n");
        let input = format!(
            "{LEGACY_HOOK_BEGIN}\n{PATH_HOOK}\n{expected}{HOOK_BEGIN}\n{PATH_HOOK}\n{HOOK_END}\n"
        );
        assert_eq!(
            strip_path_hooks(input.as_bytes()).unwrap(),
            expected.as_bytes()
        );
        assert!(strip_path_hooks(expected.as_bytes()).is_none());
        assert_eq!(
            strip_path_hooks(format!("{LEGACY_HOOK_BEGIN}\n{PATH_HOOK}").as_bytes()).unwrap(),
            b""
        );
    }

    #[test]
    fn refuses_recursive_cleanup_of_arbitrary_and_symlink_directories() {
        let home = tempfile::tempdir().unwrap();
        let user_dir = home.path().join("other");
        fs::create_dir(&user_dir).unwrap();
        assert!(check_purge_dir(&user_dir).is_err());
        let app_dir = home.path().join("boxtui");
        std::os::unix::fs::symlink(&user_dir, &app_dir).unwrap();
        assert!(check_purge_dir(&app_dir).is_err());
        assert!(DataPaths::resolve(Some(&user_dir), true).is_err());
    }
}
