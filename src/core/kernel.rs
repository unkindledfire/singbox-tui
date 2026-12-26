use std::{
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tempfile::{Builder, NamedTempFile, TempPath};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    time,
};

use super::process::Process;
use crate::config::profiles::Rendered;
#[cfg(target_os = "linux")]
use crate::config::write_atomic;

const OUTPUT_LIMIT: usize = 64 * 1024;
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const SNAPSHOT_PREFIX: &str = "core-config.";
const SNAPSHOT_SUFFIX: &str = ".json";
const SNAPSHOT_RANDOM_BYTES: usize = 12;

fn snapshot_file(runtime: &Path) -> std::io::Result<NamedTempFile> {
    Builder::new()
        .prefix(SNAPSHOT_PREFIX)
        .suffix(SNAPSHOT_SUFFIX)
        .rand_bytes(SNAPSHOT_RANDOM_BYTES)
        .tempfile_in(runtime)
}

pub fn is_snapshot(path: &Path, runtime: &Path) -> bool {
    path.parent() == Some(runtime)
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(SNAPSHOT_PREFIX))
            .and_then(|name| name.strip_suffix(SNAPSHOT_SUFFIX))
            .is_some_and(|name| {
                name.len() == SNAPSHOT_RANDOM_BYTES
                    && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
}

#[derive(Clone)]
pub struct Input {
    pub executable: Option<PathBuf>,
    pub config: PathBuf,
    pub runtime: PathBuf,
    pub working_dir: Option<PathBuf>,
}

pub struct Prepared {
    executable: PathBuf,
    working_dir: PathBuf,
    config: TempPath,
}

pub struct Validation {
    pub prepared: Option<Prepared>,
    pub output: Output,
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub(super) fn has_deprecations(&self) -> bool {
        self.stderr
            .lines()
            .chain(self.stdout.lines())
            .any(|line| line.to_ascii_lowercase().contains("deprecat"))
    }

    pub(super) fn failure_summary(&self) -> Option<&str> {
        let lines = || self.stderr.lines().chain(self.stdout.lines());
        lines()
            .find(|line| line.to_ascii_lowercase().contains("fatal"))
            .or_else(|| {
                lines().find(|line| {
                    !line.trim().is_empty() && !line.to_ascii_lowercase().contains("deprecat")
                })
            })
            .map(|line| &line[..line.floor_char_boundary(line.len().min(1024))])
    }
}

impl Prepared {
    #[cfg(target_os = "linux")]
    pub fn attach(executable: PathBuf, working_dir: PathBuf, path: PathBuf) -> Result<Self> {
        let mut config = TempPath::try_from_path(path)?;
        config.disable_cleanup(true);
        Ok(Self {
            executable,
            working_dir,
            config,
        })
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn path(&self) -> &Path {
        &self.config
    }

    #[cfg(target_os = "linux")]
    pub fn working_dir(&self) -> &Path {
        &self.working_dir
    }

    #[cfg(target_os = "linux")]
    pub fn preserve(&mut self, enabled: bool) {
        self.config.disable_cleanup(enabled);
    }

    pub fn uses_executable(&self, path: &Path) -> bool {
        self.executable == path
    }

    pub async fn rendered(&self) -> Result<Rendered> {
        Ok(Rendered {
            bytes: fs::read(&self.config).await?,
            working_dir: self.working_dir.clone(),
        })
    }

    pub async fn log_credentials(&self) -> Vec<String> {
        let Ok(bytes) = fs::read(&self.config).await else {
            return Vec::new();
        };
        read_native_json(&bytes)
            .as_ref()
            .map(log_credentials)
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    pub fn can_reload(&self, next: &Self) -> bool {
        self.executable == next.executable && self.working_dir == next.working_dir
    }

    #[cfg(target_os = "linux")]
    pub async fn write_for_reload(&self, bytes: &[u8]) -> Result<()> {
        let path = self.config.to_path_buf();
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || write_atomic(&path, &bytes)).await?
    }

    #[cfg(target_os = "linux")]
    pub async fn endpoint(&self) -> Result<Option<crate::clash_api::Endpoint>> {
        let bytes = fs::read(&self.config).await?;
        match read_native_json(&bytes) {
            Some(config) => crate::clash_api::Endpoint::from_config(&config),
            None => Ok(None),
        }
    }

    fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .args([operation, "-c"])
            .arg(&self.config)
            .current_dir(&self.working_dir);
        command
    }

    #[cfg(not(target_os = "linux"))]
    pub fn start(&self) -> Result<Process> {
        Process::spawn(&mut self.command("run")).context("starting sing-box")
    }

    #[cfg(target_os = "linux")]
    pub fn start(&self, stdout: std::fs::File, stderr: std::fs::File) -> Result<Process> {
        Process::background(&mut self.command("run"), stdout, stderr).context("starting sing-box")
    }
}

pub(super) fn read_native_json(bytes: &[u8]) -> Option<serde_json::Value> {
    crate::config::parse_native_json(bytes).ok()
}

pub fn resolve_executable(custom: Option<&Path>) -> Result<PathBuf> {
    match custom {
        Some(path) => {
            which::which(path).with_context(|| format!("finding sing-box at {}", path.display()))
        }
        None => which::which("sing-box").context("finding sing-box on PATH"),
    }
}

pub async fn version(custom: Option<&Path>) -> Result<String> {
    let custom = custom.map(Path::to_path_buf);
    let executable =
        tokio::task::spawn_blocking(move || resolve_executable(custom.as_deref())).await??;
    let mut command = Command::new(executable);
    command.arg("version");
    let output = output(command, VERSION_TIMEOUT)
        .await
        .context("reading sing-box version")?;
    if !output.status.success() {
        bail!(
            "sing-box version failed ({})\n{}",
            output.status,
            output.stderr.trim_end()
        );
    }
    output
        .stdout
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .map(str::to_owned)
        .context("sing-box version returned no version")
}

pub async fn validate(input: &Input) -> Result<Validation> {
    let custom = input.executable.clone();
    let executable =
        tokio::task::spawn_blocking(move || resolve_executable(custom.as_deref())).await??;
    let working_dir = match &input.working_dir {
        Some(directory) => directory.clone(),
        None => input
            .config
            .parent()
            .context("configuration has no parent directory")?
            .to_path_buf(),
    };

    let source = &input.config;
    let prepared = Prepared {
        executable,
        working_dir,
        config: snapshot(source, &input.runtime)
            .await
            .with_context(|| format!("reading configuration {}", source.display()))?
            .into_temp_path(),
    };
    check(prepared).await
}

pub async fn validate_rendered(input: &Input, rendered: &Rendered) -> Result<Validation> {
    let runtime = input.runtime.clone();
    let custom = input.executable.clone();
    let (executable, config, writer) = tokio::task::spawn_blocking(move || -> Result<_> {
        let executable = resolve_executable(custom.as_deref())?;
        let config = snapshot_file(&runtime)?;
        let writer = config.reopen()?;
        Ok((executable, config, writer))
    })
    .await??;
    let mut writer = fs::File::from_std(writer);
    writer.write_all(&rendered.bytes).await?;
    writer.flush().await?;
    drop(writer);
    let prepared = Prepared {
        executable,
        working_dir: rendered.working_dir.clone(),
        config: config.into_temp_path(),
    };
    check(prepared).await
}

async fn check(prepared: Prepared) -> Result<Validation> {
    let credentials = prepared.log_credentials().await;
    let mut output = output(prepared.command("check"), CHECK_TIMEOUT)
        .await
        .context("running sing-box check")?;
    output.stdout = redact(&output.stdout, &credentials);
    output.stderr = redact(&output.stderr, &credentials);
    Ok(Validation {
        prepared: output.status.success().then_some(prepared),
        output,
    })
}

fn log_credentials(config: &serde_json::Value) -> Vec<String> {
    fn visit(value: &serde_json::Value, credentials: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(object) => {
                for (key, item) in object {
                    if matches!(
                        key.as_str(),
                        "secret" | "password" | "obfs_password" | "private_key" | "token" | "uuid"
                    ) && let Some(text) = item.as_str().filter(|value| !value.is_empty())
                    {
                        credentials.push(text.into());
                    }
                    visit(item, credentials);
                }
            }
            serde_json::Value::Array(array) => {
                array.iter().for_each(|item| visit(item, credentials))
            }
            _ => {}
        }
    }
    let mut credentials = Vec::new();
    visit(config, &mut credentials);
    credentials.sort_by_key(|text| std::cmp::Reverse(text.len()));
    credentials.dedup();
    credentials
}

pub fn redact(text: &str, credentials: &[String]) -> String {
    credentials
        .iter()
        .fold(text.to_owned(), |text, credential| {
            text.replace(credential, "[redacted]")
        })
}

async fn snapshot(source: &Path, runtime: &Path) -> Result<NamedTempFile> {
    if !fs::metadata(source).await?.is_file() {
        bail!("configuration must be a regular file");
    }
    let mut source = fs::File::open(source).await?;
    let runtime = runtime.to_path_buf();
    let (snapshot, writer) = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let snapshot = snapshot_file(&runtime)?;
        let writer = snapshot.reopen()?;
        Ok((snapshot, writer))
    })
    .await??;
    let mut writer = fs::File::from_std(writer);
    tokio::io::copy(&mut source, &mut writer).await?;
    writer.flush().await?;
    Ok(snapshot)
}

async fn output(mut command: Command, timeout: Duration) -> Result<Output> {
    let mut process = tokio::task::spawn_blocking(move || Process::spawn(&mut command)).await??;
    let (stdout, stderr) = process.pipes()?;
    time::timeout(timeout, async {
        let (status, stdout, stderr) =
            tokio::try_join!(process.wait(), read_output(stdout), read_output(stderr))?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    })
    .await
    .with_context(|| format!("command timed out after {} seconds", timeout.as_secs()))?
}

async fn read_output(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    (&mut pipe)
        .take((OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() <= OUTPUT_LIMIT {
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }

    // Drain excess output so a child doesn't stall on a full pipe.
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    bytes.truncate(OUTPUT_LIMIT);
    let text = String::from_utf8_lossy(&bytes);
    Ok(format!("{text}\n[output truncated]"))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn reports_deprecations_and_prefers_fatal_check_output() {
        use std::os::unix::process::ExitStatusExt;

        let warning = Output {
            status: ExitStatus::from_raw(0),
            stdout: String::new(),
            stderr: "WARN legacy field is deprecated".into(),
        };
        assert!(warning.has_deprecations());
        assert!(warning.status.success());
        assert_eq!(warning.failure_summary(), None);

        let failure = Output {
            status: ExitStatus::from_raw(1 << 8),
            stderr: "WARN legacy field is deprecated
FATAL invalid route field"
                .into(),
            ..warning
        };
        assert!(failure.has_deprecations());
        assert!(!failure.status.success());
        assert_eq!(failure.failure_summary(), Some("FATAL invalid route field"));
    }

    #[test]
    fn native_metadata_accepts_comments_and_preserves_strings() {
        let input = br#"{
            // Comment supported by native sing-box files.
            "experimental": {
                "clash_api": { "secret": "some///*secret*/", },
            },
        }"#;
        let config = read_native_json(input).unwrap();
        assert_eq!(log_credentials(&config), ["some///*secret*/"]);
    }

    #[tokio::test]
    async fn snapshot_preserves_the_exact_checked_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let mut source = NamedTempFile::new_in(directory.path()).unwrap();
        source.write_all(b"{\"log\":{}}\n").unwrap();
        let copied = snapshot(source.path(), directory.path()).await.unwrap();
        fs::write(source.path(), b"invalid").await.unwrap();

        assert_eq!(fs::read(copied.path()).await.unwrap(), b"{\"log\":{}}\n");
        let path = copied.path().to_path_buf();
        drop(copied);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn capture_preserves_nonempty_lines_and_bounds_large_output() {
        assert_eq!(
            read_output(&b"line one\nline two\n"[..]).await.unwrap(),
            "line one\nline two\n"
        );
        let large = vec![b'x'; OUTPUT_LIMIT + 10];
        let output = read_output(&large[..]).await.unwrap();
        assert_eq!(&output[..OUTPUT_LIMIT], "x".repeat(OUTPUT_LIMIT));
        assert_eq!(&output[OUTPUT_LIMIT..], "\n[output truncated]");
    }

    #[test]
    fn configured_executable_does_not_fall_back_to_path() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-sing-box");
        assert!(resolve_executable(Some(&missing)).is_err());
    }
}
