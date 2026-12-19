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
