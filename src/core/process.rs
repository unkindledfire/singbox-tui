use std::{
    io,
    process::{Child, Command, ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    process::{ChildStderr, ChildStdout},
    time,
};

const POLL_INTERVAL: Duration = Duration::from_millis(25);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

trait ProcessTree: Sized {
    fn initialize() -> io::Result<()>;
    fn spawn(command: &mut Command, detached: bool) -> io::Result<(Child, Self)>;
    fn has_exited(&self, child: &mut Child) -> io::Result<bool>;
    fn request_stop(&self, child: &Child) -> io::Result<()>;
    fn kill(&self, child: &Child) -> io::Result<()>;
    fn reap(&self, child: &Child) -> io::Result<()>;
    fn resident_bytes(&self, child: &Child) -> Option<u64>;
}

pub fn initialize() -> io::Result<()> {
    platform::NativeTree::initialize()
}

struct ActiveChild {
    child: Child,
    tree: platform::NativeTree,
}

impl ActiveChild {
    fn kill_and_reap(mut self) -> io::Result<ExitStatus> {
        if self.tree.kill(&self.child).is_err() {
            self.child.kill()?;
        }
        let status = self.child.wait()?;
        self.tree.reap(&self.child)?;
        Ok(status)
    }
}

pub struct Process {
    id: u32,
    active: Option<ActiveChild>,
    reaper: Option<tokio::sync::oneshot::Receiver<io::Result<ExitStatus>>>,
    status: Option<ExitStatus>,
    #[cfg(target_os = "linux")]
    preserve: bool,
}

impl Process {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self::spawn_with_session(command, false)
    }

    #[cfg(target_os = "linux")]
    pub fn background(
        command: &mut Command,
        stdout: std::fs::File,
        stderr: std::fs::File,
    ) -> io::Result<Self> {
        command.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
        Self::spawn_with_session(command, true)
    }

    fn spawn_with_session(command: &mut Command, detached: bool) -> io::Result<Self> {
        let (child, tree) = platform::NativeTree::spawn(command, detached)?;
        Ok(Self {
            id: child.id(),
            active: Some(ActiveChild { child, tree }),
            reaper: None,
            status: None,
            #[cfg(target_os = "linux")]
            preserve: false,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn preserve_on_drop(&mut self) {
        self.preserve = true;
    }

    pub fn pipes(&mut self) -> io::Result<(ChildStdout, ChildStderr)> {
        let missing_pipe = || io::Error::other("child process output pipe is missing");
        let child = &mut self.active.as_mut().ok_or_else(missing_pipe)?.child;
        let stdout = child.stdout.take().ok_or_else(missing_pipe)?;
        let stderr = child.stderr.take().ok_or_else(missing_pipe)?;
        Ok((
            ChildStdout::from_std(stdout)?,
            ChildStderr::from_std(stderr)?,
        ))
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    #[cfg(target_os = "linux")]
    pub fn reload(&mut self) -> io::Result<()> {
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| io::Error::other("sing-box already exited"))?;
        if active.tree.has_exited(&mut active.child)? {
            return Err(io::Error::other("sing-box already exited"));
        }
        if unsafe { libc::kill(self.id as libc::pid_t, libc::SIGHUP) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn resident_bytes(&self) -> Option<u64> {
        let active = self.active.as_ref()?;
        active.tree.resident_bytes(&active.child)
    }

    pub fn poll_exit(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        if let Some(active) = &mut self.active {
            if !active.tree.has_exited(&mut active.child)? {
                return Ok(None);
            }
            self.begin_reaping()?;
        }
        if self.status.is_some() {
            return Ok(self.status);
        }
        let reaper = self
            .reaper
            .as_mut()
            .ok_or_else(|| io::Error::other("child reaper unavailable"))?;
        match reaper.try_recv() {
            Ok(result) => {
                self.reaper = None;
                self.status = Some(result?);
                Ok(self.status)
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                Err(io::Error::other("child reaper failed"))
            }
        }
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.poll_exit()? {
                return Ok(status);
            }
            time::sleep(POLL_INTERVAL).await;
        }
    }

    pub async fn stop(&mut self) -> io::Result<()> {
        if let Some(active) = &self.active
            && active.tree.request_stop(&active.child).is_ok()
            && let Ok(result) = time::timeout(STOP_TIMEOUT, self.wait()).await
        {
            return result.map(|_| ());
        }
        self.begin_reaping()?;
        time::timeout(STOP_TIMEOUT, self.wait()).await?.map(|_| ())
    }

    fn begin_reaping(&mut self) -> io::Result<()> {
        let Some(active) = self.active.take() else {
            return Ok(());
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            // Keep ownership of the child and its private process group until every wait finishes.
            let (result, reaper) = tokio::sync::oneshot::channel();
            self.reaper = Some(reaper);
            runtime.spawn_blocking(move || {
                let _ = result.send(active.kill_and_reap());
            });
        } else {
            self.status = Some(active.kill_and_reap()?);
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.preserve {
            return;
        }
        let _ = self.begin_reaping();
    }
}

#[cfg(unix)]
mod platform {
    use std::os::unix::process::CommandExt;

    use super::*;

    pub struct NativeTree;

    impl NativeTree {
        fn signal_group(child: &Child, signal: libc::c_int) -> io::Result<()> {
            // A private process group is created before exec, with the child PID as its ID.
            let result = unsafe { libc::killpg(child.id() as libc::pid_t, signal) };
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            Ok(())
        }
    }

    impl ProcessTree for NativeTree {
        fn initialize() -> io::Result<()> {
            // Linux reparents descendants here when their group leader exits so we can reap them.
            #[cfg(target_os = "linux")]
            if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn spawn(command: &mut Command, detached: bool) -> io::Result<(Child, Self)> {
            if detached {
                // setsid is async-signal-safe and creates a group with the child PID as its ID.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() == -1 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(())
                        }
                    });
                }
            } else {
                command.process_group(0);
            }
            Ok((command.spawn()?, Self))
        }

        fn has_exited(&self, child: &mut Child) -> io::Result<bool> {
            // Observe exit without reaping so the group ID cannot be reused before cleanup.
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id() as libc::id_t,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    return Ok(false);
                }
                return Err(error);
            }
            Ok(unsafe { info.assume_init().si_pid() } != 0)
        }

        fn request_stop(&self, child: &Child) -> io::Result<()> {
            Self::signal_group(child, libc::SIGTERM)
        }

        fn kill(&self, child: &Child) -> io::Result<()> {
            Self::signal_group(child, libc::SIGKILL)
        }

        fn reap(&self, child: &Child) -> io::Result<()> {
            #[cfg(target_os = "linux")]
            loop {
                // Group members have already received SIGKILL and the leader has been reaped.
                let result =
                    unsafe { libc::waitpid(-(child.id() as libc::pid_t), std::ptr::null_mut(), 0) };
                if result == -1 {
                    let error = io::Error::last_os_error();
                    match error.raw_os_error() {
                        Some(libc::ECHILD) => return Ok(()),
                        Some(libc::EINTR) => continue,
                        _ => return Err(error),
                    }
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = child;
                Ok(())
            }
        }

        fn resident_bytes(&self, child: &Child) -> Option<u64> {
            let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).ok()?;
            let kibibytes = status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?;
            kibibytes.checked_mul(1024)
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        mem::size_of,
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        ptr::null,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{
                CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            },
        },
    };

    use super::*;

    pub struct NativeTree {
        job: OwnedHandle,
    }

    impl NativeTree {
        fn new() -> io::Result<Self> {
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // The job handle is private and non-inheritable.
            let job = unsafe { OwnedHandle::from_raw_handle(handle) };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = unsafe {
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if configured == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { job })
        }

        fn assign_and_resume(&self, child: &Child) -> io::Result<()> {
            let assigned = unsafe {
                AssignProcessToJobObject(self.job.as_raw_handle(), child.as_raw_handle())
            };
            if assigned == 0 {
                return Err(io::Error::last_os_error());
            }

            // std::process keeps the process handle. Find the suspended primary thread by PID.
            let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..THREADENTRY32::default()
            };
            let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
            while found != 0 {
                if entry.th32OwnerProcessID == child.id() {
                    let thread =
                        unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                    if thread.is_null() {
                        return Err(io::Error::last_os_error());
                    }
                    let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                    if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(());
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
            }
            Err(io::Error::other("child process has no primary thread"))
        }
    }

    impl ProcessTree for NativeTree {
        fn initialize() -> io::Result<()> {
            Ok(())
        }

        fn spawn(command: &mut Command, _detached: bool) -> io::Result<(Child, Self)> {
            let tree = Self::new()?;
            let mut child = command
                .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
                .spawn()?;
            if let Err(error) = tree.assign_and_resume(&child) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
            Ok((child, tree))
        }

        fn has_exited(&self, child: &mut Child) -> io::Result<bool> {
            Ok(child.try_wait()?.is_some())
        }

        fn request_stop(&self, child: &Child) -> io::Result<()> {
            self.kill(child)
        }

        fn kill(&self, _child: &Child) -> io::Result<()> {
            if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn reap(&self, _child: &Child) -> io::Result<()> {
            Ok(())
        }

        fn resident_bytes(&self, child: &Child) -> Option<u64> {
            let mut memory = PROCESS_MEMORY_COUNTERS {
                cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
                ..PROCESS_MEMORY_COUNTERS::default()
            };
            let handle: HANDLE = child.as_raw_handle();
            let read = unsafe { K32GetProcessMemoryInfo(handle, &mut memory, memory.cb) };
            (read != 0).then_some(memory.WorkingSetSize as u64)
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use tokio::io::{AsyncBufReadExt, BufReader};

    use super::*;

    #[tokio::test]
    async fn unexpected_exit_kills_and_reaps_group_descendants() -> io::Result<()> {
        initialize()?;
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & echo $!; exit 7"]);
        let mut process = Process::spawn(&mut command)?;
        let (stdout, _stderr) = process.pipes()?;
        let mut pid = String::new();
        BufReader::new(stdout).read_line(&mut pid).await?;
        let pid = pid.trim().parse::<u32>().unwrap();

        let status = time::timeout(Duration::from_secs(3), process.wait()).await??;
        assert_eq!(status.code(), Some(7));
        assert!(!std::path::Path::new("/proc").join(pid.to_string()).exists());
        Ok(())
    }

    #[test]
    fn unwinding_reaps_a_running_child() -> io::Result<()> {
        initialize()?;
        let mut pid = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut command = Command::new("sleep");
            command.arg("60");
            let process = Process::spawn(&mut command).unwrap();
            pid = Some(process.id());
            panic!("unwind with a running child");
        }));

        assert!(result.is_err());
        let pid = pid.expect("child must have started before the panic");
        assert!(!std::path::Path::new("/proc").join(pid.to_string()).exists());
        Ok(())
    }
}
