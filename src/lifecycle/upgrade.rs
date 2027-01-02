use std::{
    ffi::OsStr,
    fmt,
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempPath, tempdir};

use super::{Installation, check_self, dpkg};

const RELEASES: &str = "https://github.com/unkindledfire/singbox-tui/releases";
const MIRROR: &str = "https://v4.gh-proxy.org";
const SUM_LIST_LIMIT: u64 = 1024 * 1024;
const PACKAGE_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3]);

impl Version {
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let mut version = [0; 3];
        for number in &mut version {
            let part = parts.next()?;
            if part.is_empty() || !part.bytes().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            *number = part.parse().ok()?;
        }
        parts.next().is_none().then_some(Self(version))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")
    }
}

pub(crate) async fn upgrade(check_only: bool) -> Result<()> {
    let installed = Version::parse(env!("CARGO_PKG_VERSION")).context("invalid boxtui version")?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .user_agent(concat!("boxtui/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let latest = latest_stable(&client).await?;
    if latest <= installed {
        println!("boxtui {installed} is up to date (latest stable {latest}).");
        return Ok(());
    }
    println!("boxtui {installed} → {latest}");
    if check_only {
        return Ok(());
    }
    match Installation::detect()? {
        Installation::Script(installation) => {
            let arch = architecture()?.0;
            let package = format!("boxtui-v{latest}-linux-{arch}");
            let filename = format!("{package}.tar.gz");
            let work = tempdir().context("creating an upgrade workspace")?;
            let archive_path = work.path().join(&filename);
            let archive = release_file(&client, latest, &archive_path, installation.mirror).await?;
            replace_archive(archive, &package, &installation.executable, latest)?;
            println!(
                "Upgraded {} to {latest}.",
                installation.executable.display()
            );
        }
        Installation::Debian(_) => {
            let arch = architecture()?.1;
            let work = tempdir().context("creating a Debian upgrade workspace")?;
            let path = work.path().join(format!("boxtui_{latest}_{arch}.deb"));
            release_file(&client, latest, &path, false).await?;
            verify_deb(&path, &work.path().join("package"), latest)?;
            ensure!(
                dpkg(&[OsStr::new("--install"), path.as_os_str()])?.success(),
                "Debian package manager could not install boxtui {latest}"
            );
            println!("Upgraded the Debian package to {latest}.");
        }
        Installation::Unknown(path) => bail!(
            "installation source for {} is unknown. Build the new release from source or use its original package manager",
            path.display()
        ),
    }
    Ok(())
}

fn architecture() -> Result<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(("x86_64", "amd64")),
        "aarch64" => Ok(("aarch64", "arm64")),
        arch => bail!("no boxtui release package for {arch}"),
    }
}

async fn latest_stable(client: &reqwest::Client) -> Result<Version> {
    let response = client
        .get(format!("{RELEASES}/latest"))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("checking for a stable boxtui release")?;
    release_version(response.url().as_str()).context("unexpected stable boxtui release URL")
}

fn release_version(url: &str) -> Option<Version> {
    let tag = url.strip_prefix(RELEASES)?.strip_prefix("/tag/v")?;
    Version::parse(tag)
}

async fn release_file(
    client: &reqwest::Client,
    version: Version,
    destination: &Path,
    use_mirror: bool,
) -> Result<File> {
    let base = format!("{RELEASES}/download/v{version}");
    let filename = destination
        .file_name()
        .and_then(OsStr::to_str)
        .context("invalid release asset name")?;
    let mut response = client
        .get(format!("{base}/SHA256SUMS"))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("downloading boxtui release checksums")?;
    let mut list = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            list.len() as u64 + chunk.len() as u64 <= SUM_LIST_LIMIT,
            "release checksum list is too large"
        );
        list.extend_from_slice(&chunk);
    }
    let expected = checksum_for(std::str::from_utf8(&list)?, filename)?;
    let url = format!("{base}/{filename}");
    if use_mirror {
        match download_verified(client, &format!("{MIRROR}/{url}"), destination, &expected).await {
            Ok(file) => return Ok(file),
            Err(_) => eprintln!("Mirror download or checksum failed. Retrying from GitHub."),
        }
    }
    download_verified(client, &url, destination, &expected).await
}

fn checksum_for(list: &str, filename: &str) -> Result<String> {
    let mut result = None;
    for line in list.lines() {
        let mut fields = line.split_ascii_whitespace();
        let digest = fields.next().unwrap_or_default();
        let Some(name) = fields.next() else { continue };
        if name.strip_prefix('*').unwrap_or(name) != filename {
            continue;
        }
        ensure!(
            result.is_none()
                && fields.next().is_none()
                && digest.len() == 64
                && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid or duplicate release checksum for {filename}"
        );
        result = Some(digest.to_ascii_lowercase());
    }
    result.with_context(|| format!("missing release checksum for {filename}"))
}

async fn download_verified(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    expected: &str,
) -> Result<File> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .context("downloading the boxtui release package")?;
    let mut writer = tokio::fs::File::create(destination).await?;
    let mut digest = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len() as u64;
        ensure!(size <= PACKAGE_LIMIT, "release package is too large");
        digest.update(&chunk);
        tokio::io::AsyncWriteExt::write_all(&mut writer, &chunk).await?;
    }
    tokio::io::AsyncWriteExt::flush(&mut writer).await?;
    ensure!(
        format!("{:x}", digest.finalize()) == expected,
        "release package checksum verification failed"
    );
    File::open(destination).context("opening the verified release package")
}

fn replace_archive(
    archive: File,
    package: &str,
    executable: &Path,
    expected: Version,
) -> Result<()> {
    let parent = executable
        .parent()
        .context("finding the installation directory")?;
    let path = stage_archive(archive, package, parent)?;
    validate_candidate(&path, expected)?;
    let installed = check_self(executable)?;
    fs::set_permissions(
        &path,
        Permissions::from_mode(installed.permissions().mode() & 0o777),
    )?;
    File::open(&path)?.sync_all()?;
    path.persist(executable)
        .context("replacing the boxtui executable")?;
    Ok(())
}

fn stage_archive(archive: File, package: &str, parent: &Path) -> Result<TempPath> {
    let mut candidate = NamedTempFile::new_in(parent).context("staging the new executable")?;
    let name = format!("{package}/boxtui");
    let mut found = false;
    for entry in tar::Archive::new(GzDecoder::new(archive)).entries()? {
        let mut entry = entry.context("reading the verified release archive")?;
        if entry.path_bytes() != name.as_bytes() {
            continue;
        }
        ensure!(
            !found && entry.header().entry_type().is_file() && entry.size() <= PACKAGE_LIMIT,
            "invalid executable entry in release archive"
        );
        io::copy(&mut entry, &mut candidate)?;
        found = true;
    }
    ensure!(found, "release archive has no boxtui executable");
    candidate.flush()?;
    // Close the writable descriptor before Linux executes the candidate.
    let path = candidate.into_temp_path();
    fs::set_permissions(&path, Permissions::from_mode(0o755))?;
    Ok(path)
}

fn validate_candidate(path: &Path, expected: Version) -> Result<()> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .context("verifying that the candidate runs on this system")?;
    ensure!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).trim_end() == format!("boxtui {expected}"),
        "the candidate did not report boxtui {expected}"
    );
    Ok(())
}

fn verify_deb(archive: &Path, staging: &Path, expected: Version) -> Result<()> {
    let package = Command::new("/usr/bin/dpkg-deb")
        .arg("--field")
        .arg(archive)
        .arg("Package")
        .output()
        .context("reading release package metadata")?;
    ensure!(
        package.status.success() && package.stdout == b"boxtui\n",
        "release Debian archive does not contain the boxtui package"
    );
    ensure!(
        Command::new("/usr/bin/dpkg-deb")
            .arg("--extract")
            .arg(archive)
            .arg(staging)
            .status()
            .context("extracting a Debian candidate for compatibility checking")?
            .success(),
        "could not extract the release Debian package"
    );
    validate_candidate(&staging.join("usr/bin/boxtui"), expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_expected_stable_release_urls() {
        assert_eq!(
            release_version(&format!("{RELEASES}/tag/v1.20.3")),
            Some(Version([1, 20, 3]))
        );
        for suffix in ["2.0", "2.0.0-rc1", "2.0.0/payload", "2.0.0?query", "2.0.+1"] {
            assert!(release_version(&format!("{RELEASES}/tag/v{suffix}")).is_none());
        }
        assert!(release_version("https://example.org/tag/v1.20.3").is_none());
        assert!(Version::parse("1.10.0") > Version::parse("1.9.9"));
    }

    #[test]
    fn requires_a_single_exact_release_checksum() {
        let sha = "A".repeat(64);
        let file = "boxtui.tar.gz";
        assert_eq!(
            checksum_for(&format!("{sha}  *{file}\n"), file).unwrap(),
            sha.to_ascii_lowercase()
        );
        assert!(checksum_for(&format!("{sha}  {file}.other\n"), file).is_err());
        assert!(checksum_for(&format!("{sha}  {file}\n{sha}  {file}"), file).is_err());
        assert!(checksum_for(&format!("bad {file}"), file).is_err());
    }

    #[test]
    fn runs_a_staged_archive_candidate_and_checks_its_version() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("candidate.tar.gz");
        let package = "boxtui-v1.2.3-linux-x86_64";
        let compressed = flate2::write::GzEncoder::new(
            File::create(&archive).unwrap(),
            flate2::Compression::fast(),
        );
        let mut container = tar::Builder::new(compressed);
        let program = b"#!/bin/sh\nprintf 'boxtui 1.2.3\\n'\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(program.len() as u64);
        header.set_mode(0o755);
        container
            .append_data(&mut header, format!("{package}/boxtui"), program.as_slice())
            .unwrap();
        container.into_inner().unwrap().finish().unwrap();
        let candidate =
            stage_archive(File::open(archive).unwrap(), package, directory.path()).unwrap();
        assert!(validate_candidate(&candidate, Version([1, 2, 3])).is_ok());
        assert!(validate_candidate(&candidate, Version([1, 2, 4])).is_err());
    }
}
