use std::{
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tempfile::{Builder, NamedTempFile};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    time,
};

use super::process::Process;
use crate::config::profiles::Rendered;
#[cfg(unix)]
use crate::config::write_atomic;

const OUTPUT_LIMIT: usize = 64 * 1024;
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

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
    config: NamedTempFile,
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

impl Prepared {
    pub fn uses_executable(&self, path: &Path) -> bool {
        self.executable == path
    }

    pub async fn rendered(&self) -> Result<Rendered> {
        Ok(Rendered {
            bytes: fs::read(self.config.path()).await?,
            working_dir: self.working_dir.clone(),
        })
    }

    pub async fn log_credentials(&self) -> Vec<String> {
        let Ok(bytes) = fs::read(self.config.path()).await else {
            return Vec::new();
        };
        serde_json::from_slice(&bytes)
            .map(|config| log_credentials(&config))
            .unwrap_or_default()
    }

    #[cfg(unix)]
    pub fn can_reload(&self, next: &Self) -> bool {
        self.executable == next.executable && self.working_dir == next.working_dir
    }

    #[cfg(unix)]
    pub fn write_for_reload(&self, bytes: &[u8]) -> Result<()> {
        write_atomic(self.config.path(), bytes)
    }

    pub async fn endpoint(&self) -> Result<Option<crate::clash_api::Endpoint>> {
        let bytes = fs::read(self.config.path()).await?;
        match serde_json::from_slice(&bytes) {
            Ok(config) => crate::clash_api::Endpoint::from_config(&config),
            // The kernel supports native input such as JSON with comments.
            Err(_) => Ok(None),
        }
    }

    fn command(&self, operation: &str) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .args([operation, "-c"])
            .arg(self.config.path())
            .current_dir(&self.working_dir);
        command
    }

    pub fn start(&self) -> Result<Process> {
        Process::spawn(&mut self.command("run")).context("starting sing-box")
    }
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
    let executable = resolve_executable(custom)?;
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
    let executable = resolve_executable(input.executable.as_deref())?;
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
            .with_context(|| format!("reading configuration {}", source.display()))?,
    };
    check(prepared).await
}

pub async fn validate_rendered(input: &Input, rendered: &Rendered) -> Result<Validation> {
    let config = Builder::new()
        .prefix("config.")
        .suffix(".json")
        .tempfile_in(&input.runtime)?;
    let mut writer = fs::File::from_std(config.reopen()?);
    writer.write_all(&rendered.bytes).await?;
    writer.flush().await?;
    drop(writer);
    let prepared = Prepared {
        executable: resolve_executable(input.executable.as_deref())?,
        working_dir: rendered.working_dir.clone(),
        config,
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
    let snapshot = Builder::new()
        .prefix("config.")
        .suffix(".json")
        .tempfile_in(runtime)?;
    let mut writer = fs::File::from_std(snapshot.reopen()?);
    tokio::io::copy(&mut source, &mut writer).await?;
    writer.flush().await?;
    Ok(snapshot)
}

async fn output(mut command: Command, timeout: Duration) -> Result<Output> {
    let mut process = Process::spawn(&mut command)?;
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
