#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::TempDir;

const PATH_HOOK: &str =
    r#"[ ! -r "$HOME/.config/boxtui/path.sh" ] || . "$HOME/.config/boxtui/path.sh""#;

struct Fixture {
    _workspace: TempDir,
    executable: PathBuf,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
}

impl Fixture {
    fn install(manifest: bool) -> Self {
        let workspace = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = workspace.path().join("home");
        let config = home.join(".config/boxtui");
        let data = home.join(".local/share/boxtui");
        let bin = home.join("a directory's bin");
        for path in [&config, &data, &bin] {
            fs::create_dir_all(path).unwrap();
        }
        let executable = bin.join("boxtui");
        fs::copy(env!("CARGO_BIN_EXE_boxtui"), &executable).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(config.join("settings.toml"), "test settings").unwrap();
        fs::write(data.join("subscriptions.json"), "test subscriptions").unwrap();
        let quoted_bin = bin.display().to_string().replace('\'', "'\\''");
        fs::write(
            config.join("path.sh"),
            format!(
                "case :${{PATH-}}: in\n    *:'{quoted_bin}':*) ;;\n    *) export PATH='{quoted_bin}'${{PATH:+:$PATH}} ;;\nesac\n"
            ),
        )
        .unwrap();
        fs::write(
            home.join(".profile"),
            format!("# unrelated boxtui note\n# boxtui PATH\n{PATH_HOOK}\nexport MY_VAR=keep\n"),
        )
        .unwrap();
        let zsh = home.join("different-zsh-home");
        fs::create_dir(&zsh).unwrap();
        let zshrc = zsh.join(".zshrc");
        if manifest {
            fs::write(
                &zshrc,
                format!("setopt autocd\n# boxtui PATH >>>\n{PATH_HOOK}\n# <<< boxtui PATH\n"),
            )
            .unwrap();
            fs::write(
                config.join("install.manifest"),
                format!(
                    "boxtui-install-v1\n{}\nmirror=1\n{}\n",
                    executable.display(),
                    zshrc.display()
                ),
            )
            .unwrap();
            fs::set_permissions(
                config.join("install.manifest"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        Self {
            _workspace: workspace,
            executable,
            home,
            config,
            data,
        }
    }

    fn uninstall(&self, flags: &[&str], input: &[u8]) -> Output {
        let mut child = Command::new(&self.executable)
            .arg("uninstall")
            .args(flags)
            .env("HOME", &self.home)
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("ZDOTDIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    fn dry_run(&self) -> bool {
        let output = self.uninstall(&["--dry-run"], b"");
        assert_success(&output);
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.contains("Remove executable"));
        assert!(report.contains("Remove boxtui PATH block"));
        assert!(report.contains("Keep configurations and subscriptions"));
        assert!(self.executable.is_file());
        assert!(self.config.join("path.sh").is_file());
        assert!(!self.data.join("runtime").exists());
        // A host-controlled External Service takes priority over any user installation.
        !report.contains("Blocked by")
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn content(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn uninstall_cleans_owned_markers_and_keeps_data() {
    let fixture = Fixture::install(true);
    if !fixture.dry_run() {
        return;
    }
    assert_success(&fixture.uninstall(&[], b"y\n"));
    assert!(!fixture.executable.exists());
    assert!(!fixture.config.join("path.sh").exists());
    assert!(!fixture.config.join("install.manifest").exists());
    assert_eq!(
        content(&fixture.config.join("settings.toml")),
        "test settings"
    );
    assert_eq!(
        content(&fixture.data.join("subscriptions.json")),
        "test subscriptions"
    );
    assert_eq!(
        content(&fixture.home.join(".profile")),
        "# unrelated boxtui note\nexport MY_VAR=keep\n"
    );
    assert_eq!(
        content(&fixture.home.join("different-zsh-home/.zshrc")),
        "setopt autocd\n"
    );
}

#[test]
fn legacy_uninstall_requires_second_confirmation_to_purge() {
    let fixture = Fixture::install(false);
    if !fixture.dry_run() {
        return;
    }
    assert_success(&fixture.uninstall(&["--purge"], b"y\nno\n"));
    assert!(fixture.executable.exists());
    assert!(fixture.config.is_dir());
    assert!(fixture.data.is_dir());
    assert_success(&fixture.uninstall(&["--purge"], b"y\npurge\n"));
    assert!(!fixture.executable.exists());
    assert!(!fixture.config.exists());
    assert!(!fixture.data.exists());
    assert_eq!(
        content(&fixture.home.join(".profile")),
        "# unrelated boxtui note\nexport MY_VAR=keep\n"
    );
}
