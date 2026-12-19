use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use reqwest::{Client, Url, redirect};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

const API: &str = "https://api.github.com/repos/SagerNet/sing-box/releases/latest";
const RELEASE_BASE: &str = "https://github.com/SagerNet/sing-box/releases/download/";
const GITHUB_MIRROR: &str = "https://v4.gh-proxy.org";
const MAX_MANIFEST: usize = 2 * 1024 * 1024;
const MAX_ARCHIVE: usize = 160 * 1024 * 1024;
const MAX_BINARY: u64 = 160 * 1024 * 1024;
const MAX_UNPACKED: u64 = 192 * 1024 * 1024;

#[derive(Clone)]
pub struct Release {
    pub version: String,
    download: Url,
    digest: String,
    archive: Archive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Archive {
    TarGz,
    Zip,
}

#[derive(Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

struct Target {
    identifier: &'static str,
    archive: Archive,
}

impl Target {
    fn from_platform(os: &str, arch: &str) -> Result<Self> {
        let (identifier, archive) = match (os, arch) {
            ("linux", "x86_64") => ("linux-amd64", Archive::TarGz),
            ("linux", "aarch64") => ("linux-arm64", Archive::TarGz),
            ("linux", "arm") => ("linux-armv7", Archive::TarGz),
            ("linux", "x86") => ("linux-386", Archive::TarGz),
            ("linux", "riscv64") => ("linux-riscv64", Archive::TarGz),
            ("linux", "loongarch64") => ("linux-loong64", Archive::TarGz),
            ("windows", "x86_64") => ("windows-amd64", Archive::Zip),
            ("windows", "aarch64") => ("windows-arm64", Archive::Zip),
            ("windows", "x86") => ("windows-386", Archive::Zip),
            ("macos", "x86_64") => ("darwin-amd64", Archive::TarGz),
            ("macos", "aarch64") => ("darwin-arm64", Archive::TarGz),
            _ => anyhow::bail!("no official sing-box archive for {os}/{arch}"),
        };
        Ok(Self {
            identifier,
            archive,
        })
    }

    fn extension(&self) -> &'static str {
        match self.archive {
            Archive::TarGz => "tar.gz",
            Archive::Zip => "zip",
        }
    }
}

impl Release {
    pub fn install_path(&self, directory: &Path) -> PathBuf {
        let executable = match self.archive {
            Archive::Zip => "sing-box.exe",
            Archive::TarGz => "sing-box",
        };
        directory.join(&self.version).join(executable)
    }

    fn from_response(response: ReleaseResponse, target: Target) -> Result<Self> {
        let version = response.tag_name.strip_prefix('v').unwrap_or_default();
        ensure!(
            !response.draft && !response.prerelease && stable_version(version),
            "official release returned a non-stable version"
        );
        let name = format!(
            "sing-box-{version}-{}.{}",
            target.identifier,
            target.extension()
        );
        let asset = response
            .assets
            .into_iter()
            .find(|asset| asset.name == name)
            .context("official release has no matching archive for this platform")?;
        let expected_url = format!("{RELEASE_BASE}{}/{name}", response.tag_name);
        ensure!(
            asset.browser_download_url == expected_url,
            "unexpected official archive URL"
        );
        let digest = asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .filter(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .context("official archive has no SHA-256 digest")?
            .to_ascii_lowercase();

        Ok(Self {
            version: version.to_owned(),
            download: Url::parse(&expected_url)?,
            digest,
            archive: target.archive,
        })
    }
}

fn stable_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && part.parse::<u32>().is_ok()
        })
}

fn http(proxy: Option<&str>, mirror: bool) -> Result<Client> {
    let mut client = Client::builder()
        .user_agent(concat!("boxtui/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(if mirror { 120 } else { 180 }))
        .redirect(redirect::Policy::custom(move |attempt| {
            let trusted = matches!(
                attempt.url().host_str(),
                Some(
                    "api.github.com"
                        | "github.com"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                )
            ) || (mirror && attempt.url().host_str() == Some("v4.gh-proxy.org"));
            if trusted && attempt.url().scheme() == "https" && attempt.previous().len() < 5 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .no_proxy();
    if let Some(proxy) = proxy.filter(|proxy| !proxy.is_empty()) {
        let proxy =
            reqwest::Proxy::all(proxy).map_err(|_| anyhow::anyhow!("invalid update proxy URL"))?;
        client = client.proxy(proxy);
    }
    client.build().context("initializing release HTTP client")
}

async fn fetch(client: &Client, url: Url, limit: usize) -> Result<reqwest::Response> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| error.without_url())?;
    ensure!(
        response.status().is_success(),
        "release server returned HTTP {}",
        response.status()
    );
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= limit as u64),
        "official release response exceeds the download size limit"
    );
    Ok(response)
}

pub async fn latest(proxy: Option<&str>) -> Result<Release> {
    let target = Target::from_platform(std::env::consts::OS, std::env::consts::ARCH)?;
    let client = http(proxy, false)?;
    let mut response = fetch(&client, Url::parse(API)?, MAX_MANIFEST)
        .await
        .context("checking latest official sing-box release")?;
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url())?
    {
        ensure!(
            data.len() + chunk.len() <= MAX_MANIFEST,
            "official release manifest is too large"
        );
        data.extend_from_slice(&chunk);
    }
    let manifest =
        serde_json::from_slice(&data).context("reading official sing-box release metadata")?;
    Release::from_response(manifest, target)
}

pub async fn install(
    release: &Release,
    dir: &Path,
    proxy: Option<&str>,
    mirror: bool,
) -> Result<PathBuf> {
    ensure!(
        stable_version(&release.version),
        "invalid kernel release version"
    );
    let client = http(proxy, false)?;
    let accelerated = mirror
        .then(|| -> Result<_> { Ok((http(proxy, true)?, mirror_url(&release.download)?)) })
        .transpose()?;
    tokio::fs::create_dir_all(dir)
        .await
        .context("creating kernel storage directory")?;
    let archive = download_with_fallback(
        (&client, release.download.clone()),
        accelerated
            .as_ref()
            .map(|(client, url)| (client, url.clone())),
        &release.digest,
        dir,
    )
    .await?;
    let release = release.clone();
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || unpack(&release, &dir, archive)).await?
}

fn mirror_url(official: &Url) -> Result<Url> {
    Url::parse(&format!("{GITHUB_MIRROR}/{official}")).context("building acceleration URL")
}

async fn download_with_fallback(
    official: (&Client, Url),
    accelerated: Option<(&Client, Url)>,
    digest: &str,
    dir: &Path,
) -> Result<NamedTempFile> {
    if let Some((client, url)) = accelerated {
        match download_verified(client, url, digest, dir).await {
            Ok(archive) => return Ok(archive),
            Err(mirror_error) => {
                return download_verified(official.0, official.1, digest, dir)
                    .await
                    .with_context(|| {
                        format!(
                            "v4.gh-proxy.org failed ({mirror_error:#}); official download also failed"
                        )
                    });
            }
        }
    }
    download_verified(official.0, official.1, digest, dir)
        .await
        .context("downloading official sing-box archive")
}

async fn download_verified(
    client: &Client,
    url: Url,
    digest: &str,
    dir: &Path,
) -> Result<NamedTempFile> {
    let mut response = fetch(client, url, MAX_ARCHIVE).await?;
    let archive = NamedTempFile::new_in(dir).context("creating temporary kernel archive")?;
    let mut file = tokio::fs::File::from_std(archive.reopen()?);
    let mut received = 0;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url())?
    {
        received += chunk.len();
        ensure!(received <= MAX_ARCHIVE, "kernel archive is too large");
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
    }
    file.flush().await?;
    drop(file);
    verify_digest(digest, hasher)?;
    Ok(archive)
}

fn verify_digest(expected: &str, digest: Sha256) -> Result<()> {
    ensure!(
        format!("{:x}", digest.finalize()) == expected,
        "official sing-box archive SHA-256 mismatch"
    );
    Ok(())
}

fn unpack(release: &Release, directory: &Path, mut archive: NamedTempFile) -> Result<PathBuf> {
    let path = release.install_path(directory);
    let directory = path.parent().context("kernel executable has no parent")?;
    fs::create_dir_all(directory).context("creating versioned kernel directory")?;
    let executable = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid kernel filename")?;
    let folder = release
        .download
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|name| {
            name.strip_suffix(".tar.gz")
                .or_else(|| name.strip_suffix(".zip"))
        })
        .context("official archive has no filename")?;
    let entry = format!("{folder}/{executable}");
    let mut output = NamedTempFile::new_in(directory)?;
    match release.archive {
        Archive::TarGz => extract_tar(archive.as_file(), &entry, output.as_file_mut())?,
        Archive::Zip => extract_zip(archive.as_file_mut(), &entry, output.as_file_mut())?,
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        output
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    output.as_file().sync_all()?;
    output.persist(&path)?;
    Ok(path)
}

fn extract_tar(source: &File, name: &str, output: &mut File) -> Result<()> {
    let reader = GzDecoder::new(BufReader::new(source)).take(MAX_UNPACKED);
    let mut archive = tar::Archive::new(reader);
    let mut found = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path_bytes().as_ref() != name.as_bytes() {
            continue;
        }
        ensure!(
            !found,
            "official archive contains duplicate executable entries"
        );
        ensure!(
            entry.header().entry_type().is_file(),
            "official archive executable is not a regular file"
        );
        let size = entry.size();
        extract_file(&mut entry, size, output)?;
        found = true;
    }
    ensure!(
        found,
        "official archive does not contain the expected executable"
    );
    Ok(())
}

fn extract_zip(source: &mut File, name: &str, output: &mut File) -> Result<()> {
    source.seek(SeekFrom::Start(0))?;
    let mut archive = zip::ZipArchive::new(BufReader::new(source))?;
    let mut entry = archive
        .by_name(name)
        .context("official archive does not contain the expected executable")?;
    ensure!(
        entry.is_file() && !entry.is_symlink(),
        "official archive executable is not a regular file"
    );
    let size = entry.size();
    extract_file(&mut entry, size, output)
}

fn extract_file(input: &mut impl Read, size: u64, output: &mut impl Write) -> Result<()> {
    ensure!(
        (1..=MAX_BINARY).contains(&size),
        "official archive executable has an invalid size"
    );
    let extracted = io::copy(&mut input.take(size + 1), output)?;
    ensure!(
        extracted == size,
        "official archive executable size does not match metadata"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
