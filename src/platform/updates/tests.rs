use std::io::Cursor;

use flate2::{Compression, write::GzEncoder};
use serde_json::json;

use super::*;

fn release(os: &str, arch: &str) -> Release {
    let target = Target::from_platform(os, arch).unwrap();
    let name = format!(
        "sing-box-1.14.10-{}.{}",
        target.identifier,
        target.extension()
    );
    let data = json!({
        "tag_name": "v1.14.10",
        "draft": false,
        "prerelease": false,
        "assets": [{
            "name": format!("sing-box-1.14.10-{}-legacy.{}", target.identifier, target.extension()),
            "browser_download_url": "https://invalid.example/",
        }, {
            "name": name,
            "browser_download_url": format!("{RELEASE_BASE}v1.14.10/{name}"),
            "digest": format!("sha256:{}", "a".repeat(64)),
        }]
    });
    Release::from_response(serde_json::from_value(data).unwrap(), target).unwrap()
}

#[test]
fn official_asset_matching_and_verification() {
    let linux = release("linux", "x86_64");
    assert_eq!(linux.version, "1.14.10");
    assert_eq!(linux.archive, Archive::TarGz);
    assert!(linux.download.path().ends_with("-linux-amd64.tar.gz"));
    assert_eq!(release("windows", "aarch64").archive, Archive::Zip);
    assert!(Target::from_platform("android", "x86_64").is_err());
    assert!(!stable_version("1.14.10-beta.2"));
    assert!(!stable_version("../1.14.10"));
    let digest = Sha256::new_with_prefix(b"abc");
    assert!(verify_digest(&linux.digest, digest.clone()).is_err());
    verify_digest(
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        digest,
    )
    .unwrap();
}

#[test]
fn archive_extracts_only_expected_tar_member_and_persists_versioned_executable() {
    let release = release("linux", "x86_64");
    let directory = tempfile::tempdir().unwrap();
    let mut source = NamedTempFile::new_in(directory.path()).unwrap();
    let mut archive = tar::Builder::new(GzEncoder::new(source.as_file_mut(), Compression::fast()));
    let executable = b"expected binary";
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o777);
    header.set_size(executable.len() as u64);
    header.set_cksum();
    for name in ["ignored_file", "sing-box-1.14.10-linux-amd64/sing-box"] {
        archive
            .append_data(&mut header, name, &executable[..])
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap();
    source.as_file_mut().rewind().unwrap();

    let output = unpack(&release, directory.path(), source).unwrap();
    assert_eq!(output, directory.path().join("1.14.10/sing-box"));
    assert_eq!(fs::read(&output).unwrap(), executable);
    assert!(!directory.path().join("1.14.10/ignored_file").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            output.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn archived_zip_executable_has_exact_name() {
    let mut source = NamedTempFile::new().unwrap();
    let mut archive = zip::ZipWriter::new(source.as_file_mut());
    archive
        .start_file(
            "sing-box-1.14.10-windows-arm64/sing-box.exe",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    archive.write_all(b"a windows binary").unwrap();
    archive.finish().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let output = unpack(&release("windows", "aarch64"), directory.path(), source).unwrap();
    assert_eq!(fs::read(output).unwrap(), b"a windows binary");
}

#[test]
fn rejects_bad_archive_length() {
    let mut bytes = Vec::new();
    assert!(extract_file(&mut Cursor::new(b"abc"), 2, &mut bytes).is_err());
    assert!(extract_file(&mut Cursor::new(b"abc"), 4, &mut bytes).is_err());
    assert!(extract_file(&mut Cursor::new(b"abc"), 0, &mut bytes).is_err());
}

#[test]
fn accelerated_url_wraps_only_the_official_asset_url() {
    let release = release("linux", "x86_64");
    let url = mirror_url(&release.download).unwrap();
    assert_eq!(url.host_str(), Some("v4.gh-proxy.org"));
    assert_eq!(
        url.as_str(),
        format!("{GITHUB_MIRROR}/{}", release.download)
    );
}

#[tokio::test]
async fn accepts_verified_mirror_download_and_falls_back_on_bad_responses() {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };

    let good = "verified release payload";
    let digest = format!("{:x}", Sha256::digest(good));
    for (status, body, fallback) in [
        ("200 OK", good, false),
        ("502 Bad Gateway", "unavailable", true),
        ("200 OK", "wrong digest", true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let routes = if fallback {
                &["/mirror", "/official"][..]
            } else {
                &["/mirror"][..]
            };
            for route in routes {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut request).await.unwrap();
                assert!(request.starts_with(&format!("GET {route} ")));
                loop {
                    request.clear();
                    if reader.read_line(&mut request).await.unwrap() == 0 || request == "\r\n" {
                        break;
                    }
                }
                let (status, body) = if *route == "/mirror" {
                    (status, body)
                } else {
                    ("200 OK", good)
                };
                stream.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let client = http(None, false).unwrap();
        let url = |path| Url::parse(&format!("http://{address}/{path}")).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let result = timeout(
            Duration::from_secs(5),
            download_with_fallback(
                (&client, url("official")),
                Some((&client, url("mirror"))),
                &digest,
                directory.path(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fs::read_to_string(result.path()).unwrap(), good);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}
