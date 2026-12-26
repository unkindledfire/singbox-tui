use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::config::write_atomic;

const STATE_FILE: &str = "core_state.json";
const LOCK_FILE: &str = "core.lock";
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct CoreState {
    pub identity: Identity,
    pub executable: PathBuf,
    pub config: PathBuf,
    pub working_dir: PathBuf,
    pub started_at: u64,
    pub api: Option<serde_json::Value>,
    pub ports: Vec<u16>,
}

impl CoreState {
    pub fn load(runtime: &Path) -> Result<Option<Self>> {
        let path = runtime.join(STATE_FILE);
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("opening sing-box runtime state"),
        };
        check_private_file(&file).context("checking sing-box runtime state permissions")?;
        serde_json::from_reader(io::BufReader::new(file))
            .map(Some)
            .map_err(|error| {
                anyhow::anyhow!("invalid sing-box runtime state on line {}", error.line())
            })
    }

    pub fn save(&self, runtime: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self).context("serializing sing-box runtime state")?;
        write_atomic(&runtime.join(STATE_FILE), &bytes).context("saving sing-box runtime state")
    }

    pub fn clear(runtime: &Path) -> Result<()> {
        match fs::remove_file(runtime.join(STATE_FILE)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("removing sing-box runtime state"),
        }
    }
}

pub(super) struct RuntimeLock {
    _file: File,
}

impl RuntimeLock {
    pub fn acquire(runtime: &Path) -> Result<Self> {
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(runtime)
            .context("opening sing-box runtime directory")?;
        let metadata = directory.metadata()?;
        ensure!(
            metadata.uid() == effective_uid(),
            "sing-box runtime directory must be owned by the current user"
        );
        let mode = metadata.permissions().mode();
        // Older runtime directories may have been created with a group-writable umask.
        if mode & 0o022 != 0 {
            directory
                .set_permissions(fs::Permissions::from_mode(mode & !0o022))
                .context("securing sing-box runtime directory")?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(runtime.join(LOCK_FILE))
            .context("opening sing-box runtime lock")?;
        check_private_file(&file).context("checking sing-box runtime lock permissions")?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!("another boxtui instance is using this data directory")
            }
            Err(std::fs::TryLockError::Error(error)) => {
                Err(error).context("locking sing-box runtime")
            }
        }
    }
}

impl Drop for RuntimeLock {
    fn drop(&mut self) {
        // Release the lock even if a concurrent fork briefly inherited the file description.
        let _ = self._file.unlock();
    }
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no arguments and does not access application memory.
    unsafe { libc::geteuid() }
}

fn check_private_file(file: &File) -> Result<()> {
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == effective_uid()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1,
        "expected a private regular file owned by the current user"
    );
    Ok(())
}

pub(super) fn validate_snapshot(path: &Path) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("opening active sing-box configuration snapshot")?;
    check_private_file(&file).context("checking active sing-box configuration snapshot permissions")
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Identity {
    pub pid: u32,
    boot_id: String,
    start_ticks: u64,
    launcher: PathBuf,
    executable: Executable,
    argv_prefix: Vec<Vec<u8>>,
}

impl Identity {
    pub fn capture(pid: u32, executable: &Path, config: &Path) -> Result<Self> {
        ensure!(
            executable.is_absolute() && config.is_absolute(),
            "expected absolute sing-box start paths"
        );
        let proc =
            Proc::open(pid)?.context("sing-box exited before registering its process identity")?;
        let start_ticks = proc
            .start_ticks()?
            .context("sing-box exited before registering its process identity")?;
        let observed = Executable::read(&proc.path.join("exe"))?;
        let command = fs::read(proc.path.join("cmdline"))?;
        let argv_prefix = verify_launch(executable, config, &observed, &command)?;
        ensure!(
            !proc.exited()?,
            "sing-box exited before registering its process identity"
        );
        Ok(Self {
            pid,
            boot_id: boot_id()?,
            start_ticks,
            launcher: executable.to_path_buf(),
            executable: observed,
            argv_prefix,
        })
    }

    pub fn open(&self, executable: &Path, config: &Path) -> Result<Option<VerifiedProcess>> {
        ensure!(
            executable.is_absolute() && config.is_absolute(),
            "expected absolute sing-box runtime paths"
        );
        if self.boot_id != boot_id()? || self.launcher != executable {
            return Ok(None);
        }
        let Some(proc) = Proc::open(self.pid)? else {
            return Ok(None);
        };
        let process = VerifiedProcess {
            proc,
            identity: self.clone(),
            config: config.to_path_buf(),
        };
        Ok(process.alive()?.then_some(process))
    }
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string(BOOT_ID_PATH)?.trim().to_owned())
}

#[derive(Clone, Deserialize, Serialize)]
struct Executable {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Executable {
    fn read(link: &Path) -> io::Result<Self> {
        let path = fs::read_link(link)?;
        let metadata = fs::metadata(link)?;
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    fn matches_path(&self, configured: &Path) -> io::Result<bool> {
        let path = fs::canonicalize(configured)?;
        let metadata = fs::metadata(&path)?;
        Ok(self.path == path && self.device == metadata.dev() && self.inode == metadata.ino())
    }

    fn matches_process(&self, current: &Self) -> bool {
        let path = current.path.as_os_str().as_bytes();
        // Linux appends this suffix when a running executable is replaced on disk.
        let same_path = self.path == current.path
            || path.strip_suffix(b" (deleted)") == Some(self.path.as_os_str().as_bytes());
        same_path && self.device == current.device && self.inode == current.inode
    }
}

fn verify_launch(
    executable: &Path,
    config: &Path,
    observed: &Executable,
    command: &[u8],
) -> Result<Vec<Vec<u8>>> {
    let arguments = command.strip_suffix(b"\0").unwrap_or(command);
    let mut argv = arguments.split(|byte| *byte == 0).collect::<Vec<_>>();
    let positional = [b"run".as_slice(), b"-c", config.as_os_str().as_bytes()];
    ensure!(
        argv.ends_with(&positional),
        "unexpected sing-box command line"
    );
    argv.truncate(argv.len() - positional.len());
    let program = executable.as_os_str().as_bytes();
    let matches = match argv.as_slice() {
        [argument] if *argument == program => observed.matches_path(executable)?,
        [argument] => {
            // A custom script can exec the real kernel, keeping the directly spawned PID.
            let target = Path::new(std::ffi::OsStr::from_bytes(argument));
            target.is_absolute()
                && observed
                    .path
                    .file_name()
                    .is_some_and(|name| name == "sing-box")
                && observed.matches_path(target)?
                && script_header(executable)?.is_some()
        }
        arguments => {
            if let Some(prefix) = arguments.strip_suffix(&[program]) {
                verify_script(executable, observed, prefix)?
            } else {
                false
            }
        }
    };
    ensure!(matches, "unexpected sing-box executable");
    Ok(argv.into_iter().map(<[u8]>::to_vec).collect())
}

fn script_header(script: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut buffer = [0; 256];
    let count = File::open(script)?.read(&mut buffer)?;
    let line = buffer[..count]
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    Ok(line.strip_prefix(b"#!").map(<[u8]>::to_vec))
}

fn verify_script(script: &Path, observed: &Executable, prefix: &[&[u8]]) -> io::Result<bool> {
    let Some(shebang) = script_header(script)? else {
        return Ok(false);
    };
    let shebang = shebang.trim_ascii();
    let interpreter_end = shebang
        .iter()
        .position(|byte| matches!(byte, b' ' | b'\t'))
        .unwrap_or(shebang.len());
    let (interpreter, optional_argument) = shebang.split_at(interpreter_end);
    let optional_argument = optional_argument.trim_ascii();
    let prefix_matches = if optional_argument.is_empty() {
        prefix == [interpreter]
    } else {
        prefix == [interpreter, optional_argument]
    };
    let interpreter = Path::new(std::ffi::OsStr::from_bytes(interpreter));
    Ok(prefix_matches && interpreter.is_absolute() && observed.matches_path(interpreter)?)
}

struct Proc {
    path: PathBuf,
    fd: OwnedFd,
}

impl Proc {
    fn open(pid: u32) -> io::Result<Option<Self>> {
        let pid = libc::pid_t::try_from(pid)
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid sing-box PID"))?;
        let status = fs::read_to_string("/proc/self/status")?;
        if !status.lines().any(|line| {
            line.strip_prefix("NSpid:")
                .is_some_and(|field| field.trim().parse() == Ok(std::process::id()))
        }) {
            return Err(io::Error::other(
                "/proc does not use boxtui's PID namespace",
            ));
        }
        // SAFETY: pidfd_open takes a positive PID and zero flags and returns an owned descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd == -1 {
            return missing_process(io::Error::last_os_error());
        }
        // SAFETY: a successful pidfd_open returns a fresh file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        Ok(Some(Self {
            path: PathBuf::from(format!("/proc/{pid}")),
            fd,
        }))
    }

    fn exited(&self) -> io::Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: poll is initialized and writable for exactly one pollfd, and never blocks.
            match unsafe { libc::poll(&mut poll, 1, 0) } {
                0 => return Ok(false),
                -1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                _ => return Ok(true),
            }
        }
    }

    fn start_ticks(&self) -> io::Result<Option<u64>> {
        match fs::read(self.path.join("stat")) {
            Ok(stat) => parse_start_ticks(&stat),
            Err(error) => missing_process(error),
        }
    }
}

fn missing_process<T>(error: io::Error) -> io::Result<Option<T>> {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ESRCH) => Ok(None),
        _ => Err(error),
    }
}

fn parse_start_ticks(stat: &[u8]) -> io::Result<Option<u64>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid /proc process stat");
    // The command name can contain whitespace and parentheses. The numeric fields follow its last ')'.
    let end = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or_else(invalid)?;
    let mut fields = stat[end + 1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields.next().ok_or_else(invalid)?;
    if matches!(state, b"Z" | b"X" | b"x") {
        return Ok(None);
    }
    let start = fields.nth(18).ok_or_else(invalid)?;
    let ticks = std::str::from_utf8(start)
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or_else(invalid)?;
    Ok(Some(ticks))
}

pub(super) struct VerifiedProcess {
    proc: Proc,
    identity: Identity,
    config: PathBuf,
}

impl VerifiedProcess {
    pub fn id(&self) -> u32 {
        self.identity.pid
    }

    pub fn alive(&self) -> io::Result<bool> {
        if self.proc.exited()? || self.proc.start_ticks()? != Some(self.identity.start_ticks) {
            return Ok(false);
        }
        let executable = match Executable::read(&self.proc.path.join("exe")) {
            Ok(executable) => executable,
            Err(error) => return missing_process(error).map(|_: Option<()>| false),
        };
        if !self.identity.executable.matches_process(&executable) {
            return Ok(false);
        }
        let command = match fs::read(self.proc.path.join("cmdline")) {
            Ok(command) => command,
            Err(error) => return missing_process(error).map(|_: Option<()>| false),
        };
        let arguments = command.strip_suffix(b"\0").unwrap_or(&command);
        let positional = [b"run".as_slice(), b"-c", self.config.as_os_str().as_bytes()];
        let expected = self
            .identity
            .argv_prefix
            .iter()
            .map(Vec::as_slice)
            .chain(positional);
        Ok(expected.eq(arguments.split(|byte| *byte == 0)) && !self.proc.exited()?)
    }

    pub fn signal(&self, signal: i32) -> io::Result<()> {
        if !self.alive()? {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
        // SAFETY: the descriptor was opened by pidfd_open and pins the verified process identity.
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.proc.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn resident_bytes(&self) -> Option<u64> {
        let status = fs::read_to_string(self.proc.path.join("status")).ok()?;
        if self.proc.exited().ok()? {
            return None;
        }
        let kibibytes: u64 = status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })?;
        kibibytes.checked_mul(1024)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        process::{Child, Command},
    };

    use super::*;

    struct TestChild(Child);

    impl Drop for TestChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_fixture(command: &mut Command) -> TestChild {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match command.spawn() {
                Ok(child) => return TestChild(child),
                // A concurrent fork can briefly retain a copy of the fixture's write descriptor.
                Err(error)
                    if error.raw_os_error() == Some(libc::ETXTBSY)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => panic!("launching fixture executable: {error}"),
            }
        }
    }

    fn wait_for_fixture(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !path.is_file() {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn launch(runtime: &Path) -> (TestChild, PathBuf, PathBuf) {
        let executable = runtime.join("sing-box");
        let config = runtime.join("run config.json");
        fs::write(
            &executable,
            "#!/bin/sh
: >ready
while :; do :; done
",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let child = spawn_fixture(
            Command::new(&executable)
                .args(["run", "-c"])
                .arg(&config)
                .current_dir(runtime),
        );
        wait_for_fixture(&runtime.join("ready"));
        (child, executable, config)
    }

    #[test]
    fn round_trips_private_state_and_clears_it() {
        let runtime = tempfile::tempdir().unwrap();
        let runtime = runtime.path();
        let (child, executable, config) = launch(runtime);
        let state = CoreState {
            identity: Identity::capture(child.0.id(), &executable, &config).unwrap(),
            executable,
            config,
            working_dir: runtime.to_owned(),
            started_at: 17,
            api: Some(
                serde_json::json!({"external_controller": "127.0.0.1:9090", "secret": "local-api-token"}),
            ),
            ports: vec![7890, 9090],
        };

        assert!(CoreState::load(runtime).unwrap().is_none());
        state.save(runtime).unwrap();
        let metadata = fs::metadata(runtime.join(STATE_FILE)).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.uid(), effective_uid());
        let loaded = CoreState::load(runtime).unwrap().unwrap();
        assert_eq!(loaded.executable, state.executable);
        assert_eq!(loaded.config, state.config);
        assert_eq!(loaded.working_dir, state.working_dir);
        assert_eq!(loaded.started_at, state.started_at);
        assert_eq!(loaded.api, state.api);
        assert_eq!(loaded.ports, state.ports);
        let verified = loaded
            .identity
            .open(&loaded.executable, &loaded.config)
            .unwrap()
            .unwrap();
        assert_eq!(verified.id(), child.0.id());
        assert!(verified.alive().unwrap());
        assert!(verified.resident_bytes().is_some());
        CoreState::clear(runtime).unwrap();
        CoreState::clear(runtime).unwrap();
        assert!(CoreState::load(runtime).unwrap().is_none());
    }

    #[test]
    fn rejects_mismatched_identity_and_detects_exit_without_signalling_another_process() {
        let runtime = tempfile::tempdir().unwrap();
        let (mut child, executable, config) = launch(runtime.path());
        let pid = child.0.id();
        let other_config = runtime.path().join("another config.json");
        assert!(Identity::capture(pid, &executable, &other_config).is_err());
        assert!(Identity::capture(pid, Path::new("/bin/sh"), &config).is_err());
        assert!(Identity::capture(0, &executable, &config).is_err());
        assert!(Identity::capture(u32::MAX, &executable, &config).is_err());

        let identity = Identity::capture(pid, &executable, &config).unwrap();
        assert!(identity.open(&executable, &other_config).unwrap().is_none());
        let mut reused = identity.clone();
        reused.start_ticks += 1;
        assert!(reused.open(&executable, &config).unwrap().is_none());
        let mut replaced = identity.clone();
        replaced.executable.inode += 1;
        assert!(replaced.open(&executable, &config).unwrap().is_none());
        let mut rebooted = identity.clone();
        rebooted.boot_id.clear();
        assert!(rebooted.open(&executable, &config).unwrap().is_none());
        assert!(child.0.try_wait().unwrap().is_none());

        let verified = identity.open(&executable, &config).unwrap().unwrap();
        verified.signal(libc::SIGTERM).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !verified.proc.exited().unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "test child did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!verified.alive().unwrap());
        assert_eq!(
            verified.signal(libc::SIGTERM).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(identity.open(&executable, &config).unwrap().is_none());
        child.0.wait().unwrap();
    }

    #[test]
    fn keeps_identity_when_running_native_executable_is_replaced() {
        let runtime = tempfile::tempdir().unwrap();
        let executable = runtime.path().join("sing-box");
        let config = runtime.path().join("run config.json");
        fs::copy("/bin/sh", &executable).unwrap();
        // /bin/sh treats `run` as its script filename and passes -c and the configuration path to it.
        fs::write(
            runtime.path().join("run"),
            ": >ready
while :; do :; done
",
        )
        .unwrap();
        let child = spawn_fixture(
            Command::new(&executable)
                .args(["run", "-c"])
                .arg(&config)
                .current_dir(runtime.path()),
        );
        wait_for_fixture(&runtime.path().join("ready"));
        let identity = Identity::capture(child.0.id(), &executable, &config).unwrap();
        fs::remove_file(&executable).unwrap();
        fs::copy("/bin/sh", &executable).unwrap();
        let verified = identity.open(&executable, &config).unwrap().unwrap();
        assert!(verified.alive().unwrap());
    }

    #[test]
    fn captures_actual_sing_box_after_shell_wrapper_exec() {
        let runtime = tempfile::tempdir().unwrap();
        let runtime = runtime.path();
        let launcher = runtime.join("launch-kernel");
        let executable = runtime.join("sing-box");
        let config = runtime.join("run config.json");
        let ready = runtime.join("ready");
        fs::copy("/bin/sh", &executable).unwrap();
        fs::write(runtime.join("run"), ": >ready\nwhile :; do :; done\n").unwrap();
        fs::write(&launcher, "#!/bin/sh\nexec \"$PWD/sing-box\" \"$@\"\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(&launcher);
        command
            .args(["run", "-c"])
            .arg(&config)
            .env("LC_ALL", "C")
            .stderr(std::process::Stdio::piped())
            .current_dir(runtime);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let child = 'launch: loop {
            let mut child = spawn_fixture(&mut command);
            while !ready.is_file() {
                if let Some(status) = child.0.try_wait().unwrap() {
                    let stderr = child.0.stderr.take().unwrap();
                    let message = io::read_to_string(stderr).unwrap();
                    if status.code() == Some(126)
                        && message.contains("Text file busy")
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue 'launch;
                    }
                    panic!("wrapper fixture exited ({status}): {message}");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "wrapper fixture did not start"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            break child;
        };
        let identity = Identity::capture(child.0.id(), &launcher, &config).unwrap();
        assert_eq!(
            identity.executable.path,
            fs::canonicalize(&executable).unwrap()
        );
        assert_eq!(identity.launcher, launcher);
        assert!(identity.open(&executable, &config).unwrap().is_none());
        fs::remove_file(&launcher).unwrap();
        let verified = identity.open(&launcher, &config).unwrap().unwrap();
        assert!(verified.alive().unwrap());
    }

    #[test]
    fn locks_runtime_and_rejects_unsafe_files() {
        let runtime = tempfile::tempdir().unwrap();
        let runtime = runtime.path();
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o775)).unwrap();
        let lock = RuntimeLock::acquire(runtime).unwrap();
        assert_eq!(fs::metadata(runtime).unwrap().mode() & 0o777, 0o755);
        assert!(RuntimeLock::acquire(runtime).is_err());
        assert_eq!(
            fs::metadata(runtime.join(LOCK_FILE)).unwrap().mode() & 0o777,
            0o600
        );
        drop(lock);
        assert!(RuntimeLock::acquire(runtime).is_ok());

        let other = runtime.join("other");
        fs::write(&other, "untouched").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();
        let state = runtime.join(STATE_FILE);
        symlink(&other, &state).unwrap();
        assert!(CoreState::load(runtime).is_err());
        fs::remove_file(&state).unwrap();
        fs::write(&state, "{}").unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(CoreState::load(runtime).is_err());
        assert!(state.exists());

        let lock = runtime.join(LOCK_FILE);
        fs::remove_file(&lock).unwrap();
        symlink(&other, lock).unwrap();
        assert!(RuntimeLock::acquire(runtime).is_err());
        assert_eq!(fs::read_to_string(other).unwrap(), "untouched");
    }

    #[test]
    fn accepts_only_private_regular_snapshots_with_one_link() {
        let runtime = tempfile::tempdir().unwrap();
        let snapshot = runtime.path().join("snapshot.json");
        let alias = runtime.path().join("alias.json");
        fs::write(&snapshot, "{}").unwrap();
        fs::set_permissions(&snapshot, fs::Permissions::from_mode(0o600)).unwrap();
        validate_snapshot(&snapshot).unwrap();
        assert!(validate_snapshot(runtime.path()).is_err());

        symlink(&snapshot, &alias).unwrap();
        assert!(validate_snapshot(&alias).is_err());
        fs::remove_file(&alias).unwrap();
        fs::hard_link(&snapshot, &alias).unwrap();
        assert!(validate_snapshot(&alias).is_err());
        assert!(validate_snapshot(&snapshot).is_err());
        fs::remove_file(&alias).unwrap();

        fs::set_permissions(&snapshot, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(validate_snapshot(&snapshot).is_err());
    }

    #[test]
    fn parses_process_stat_with_parentheses_and_rejects_zombies() {
        let stat = |state| {
            format!(
                "42 (name (with) spaces) {state} 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 123456 20"
            )
        };
        assert_eq!(
            parse_start_ticks(stat('S').as_bytes()).unwrap(),
            Some(123456)
        );
        assert_eq!(parse_start_ticks(stat('Z').as_bytes()).unwrap(), None);
        assert!(parse_start_ticks(b"42 (truncated) S 1 2").is_err());
    }
}
