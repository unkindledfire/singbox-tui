mod uninstall;
mod upgrade;

use std::{
    env, fs,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use anyhow::{Context, Result, bail, ensure};
use shell_words::quote;

pub(crate) use uninstall::uninstall;
pub(crate) use upgrade::upgrade;

const MANIFEST_HEADER: &str = "boxtui-install-v1";
const PATH_MANIFEST: &str = "install.manifest";
const PATH_HOOK: &str =
    r#"[ ! -r "$HOME/.config/boxtui/path.sh" ] || . "$HOME/.config/boxtui/path.sh""#;
const HOOK_BEGIN: &str = "# boxtui PATH >>>";
const HOOK_END: &str = "# <<< boxtui PATH";
const LEGACY_HOOK_BEGIN: &str = "# boxtui PATH";
const FILE_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
enum Installation {
    Script(ScriptInstallation),
    Debian(PathBuf),
    Unknown(PathBuf),
}

#[derive(Debug)]
struct ScriptInstallation {
    executable: PathBuf,
    path_script: PathBuf,
    manifest: Option<PathBuf>,
    startup_files: Vec<PathBuf>,
    mirror: bool,
}

impl Installation {
    fn detect() -> Result<Self> {
        let executable = env::current_exe().context("finding the running boxtui executable")?;
        if dpkg_owns(&executable)? {
            return Ok(Self::Debian(executable));
        }
        let Some(home) = dirs::home_dir().filter(|path| path.is_absolute()) else {
            return Ok(Self::Unknown(executable));
        };
        let home_config = home.join(".config/boxtui");
        let manifest = home_config.join(PATH_MANIFEST);
        let path_script = home_config.join("path.sh");
        let mut startup_files = shell_startup_files(&home);
        if let Some(contents) = read_owned(&manifest, 0o022)? {
            let text = std::str::from_utf8(&contents).context("reading boxtui install manifest")?;
            let (recorded, mirror, recorded_startup) = parse_manifest(text)?;
            if recorded == executable {
                check_self(&executable)?;
                startup_files.extend(recorded_startup);
                startup_files.sort();
                startup_files.dedup();
                return Ok(Self::Script(ScriptInstallation {
                    executable,
                    path_script,
                    manifest: Some(manifest),
                    startup_files,
                    mirror,
                }));
            }
        }
        let matching_path_script = match executable.parent().and_then(path_script_for) {
            Some(expected) => {
                owned_file(&path_script)?.is_some_and(|contents| contents == expected.as_bytes())
            }
            None => false,
        };
        if executable.file_name().is_some_and(|name| name == "boxtui") && matching_path_script {
            check_self(&executable)?;
            return Ok(Self::Script(ScriptInstallation {
                executable,
                path_script,
                manifest: None,
                startup_files,
                mirror: false,
            }));
        }
        Ok(Self::Unknown(executable))
    }
}

fn parse_manifest(text: &str) -> Result<(PathBuf, bool, Vec<PathBuf>)> {
    let mut lines = text.lines();
    ensure!(
        lines.next() == Some(MANIFEST_HEADER),
        "invalid boxtui install manifest format"
    );
    let executable = lines
        .next()
        .map(PathBuf::from)
        .context("no executable in install manifest")?;
    ensure!(
        executable.is_absolute() && executable.file_name().is_some_and(|n| n == "boxtui"),
        "invalid executable in install manifest"
    );
    let mirror = match lines.next() {
        Some("mirror=0") => false,
        Some("mirror=1") => true,
        _ => bail!("invalid mirror setting in install manifest"),
    };
    let mut startup_files = Vec::new();
    for path in lines.map(PathBuf::from) {
        ensure!(
            path.is_absolute()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| matches!(
                        name,
                        ".profile" | ".bash_profile" | ".bash_login" | ".bashrc" | ".zshrc"
                    )),
            "invalid shell startup path in install manifest"
        );
        startup_files.push(path);
    }
    Ok((executable, mirror, startup_files))
}

fn shell_startup_files(home: &Path) -> Vec<PathBuf> {
    let zsh = env::var_os("ZDOTDIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.to_path_buf());
    let mut paths = [
        ".profile",
        ".bash_profile",
        ".bash_login",
        ".bashrc",
        ".zshrc",
    ]
    .map(|name| home.join(name))
    .to_vec();
    paths.push(zsh.join(".zshrc"));
    paths.sort();
    paths.dedup();
    paths
}

fn path_script_for(directory: &Path) -> Option<String> {
    let directory = directory.to_str()?.replace('\'', "'\\''");
    Some(format!(
        "case :${{PATH-}}: in\n    *:'{directory}':*) ;;\n    *) export PATH='{directory}'${{PATH:+:$PATH}} ;;\nesac\n"
    ))
}

fn effective_user() -> u32 {
    // SAFETY: this system call takes no arguments.
    unsafe { libc::geteuid() }
}

fn check_self(executable: &Path) -> Result<fs::Metadata> {
    let running = fs::metadata("/proc/self/exe").context("identifying the running executable")?;
    let installed =
        fs::symlink_metadata(executable).context("checking the installed executable")?;
    ensure!(
        installed.is_file()
            && installed.uid() == effective_user()
            && installed.dev() == running.dev()
            && installed.ino() == running.ino()
            && installed.mode() & 0o022 == 0,
        "installed executable changed or is not owned by the current user"
    );
    Ok(installed)
}

fn owned_file(path: &Path) -> Result<Option<Vec<u8>>> {
    read_owned(path, 0o002)
}

fn read_owned(path: &Path, forbidden_mode: u32) -> Result<Option<Vec<u8>>> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == effective_user()
            && metadata.mode() & forbidden_mode == 0
            && metadata.len() <= FILE_LIMIT,
        "{} must be a regular file owned by the current user",
        path.display()
    );
    let mut contents = Vec::new();
    file.take(FILE_LIMIT + 1).read_to_end(&mut contents)?;
    ensure!(
        contents.len() as u64 <= FILE_LIMIT,
        "{} is too large",
        path.display()
    );
    Ok(Some(contents))
}

fn dpkg_owns(executable: &Path) -> Result<bool> {
    let output = match Command::new("/usr/bin/dpkg-query")
        .args(["--search", "--"])
        .arg(executable)
        .env("LC_ALL", "C")
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("identifying the Debian package"),
    };
    if !output.status.success() {
        return Ok(false);
    }
    let output = String::from_utf8_lossy(&output.stdout);
    let name = executable.to_string_lossy();
    for (package, path) in output.lines().filter_map(|line| line.split_once(": ")) {
        if path == name {
            ensure!(
                package == "boxtui" || package.starts_with("boxtui:"),
                "{} is owned by Debian package {package}",
                executable.display()
            );
            return Ok(true);
        }
    }
    Ok(false)
}

fn dpkg(args: &[&std::ffi::OsStr]) -> Result<ExitStatus> {
    let mut command = if effective_user() == 0 {
        Command::new("/usr/bin/dpkg")
    } else {
        let mut sudo = Command::new("/usr/bin/sudo");
        sudo.args(["--", "/usr/bin/dpkg"]);
        sudo
    };
    command
        .args(args)
        .status()
        .context("running Debian package manager")
}

fn quote_path(path: &Path) -> String {
    quote(&path.to_string_lossy()).into_owned()
}
