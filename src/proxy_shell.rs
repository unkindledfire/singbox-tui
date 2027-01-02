use crate::core::{
    self,
    ownership::{self, RuntimeOwnership},
};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    io::IsTerminal,
    net::SocketAddr,
    path::{Path, PathBuf},
};

fn variables(host: SocketAddr) -> [(&'static str, String); 3] {
    [
        ("http_proxy", format!("http://{host}")),
        ("https_proxy", format!("http://{host}")),
        ("all_proxy", format!("socks5h://{host}")),
    ]
}

pub fn exports(host: SocketAddr) -> String {
    variables(host)
        .map(|(name, value)| format!("export {name}={value}"))
        .join("\n")
}

pub fn inherited(host: SocketAddr) -> &'static str {
    let mut count = 0;
    for (name, value) in variables(host) {
        let mut set = false;
        for key in [name.to_owned(), name.to_ascii_uppercase()] {
            if let Some(actual) = env::var_os(key).filter(|s| !s.is_empty()) {
                if actual != value.as_str() {
                    return "Conflict";
                }
                set = true;
            }
        }
        count += usize::from(set);
    }
    match count {
        0 => "Unset",
        3 => "Matched",
        _ => "Partial",
    }
}

// Interactive shells may change the foreground process group or leave echo disabled.
// Restore both even if the child fails or the supervisor cancels this future.
#[cfg(unix)]
struct Terminal {
    group: libc::pid_t,
    attrs: libc::termios,
}

#[cfg(unix)]
impl Terminal {
    fn capture() -> std::io::Result<Self> {
        let mut attrs = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes the entire object on success.
        unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, attrs.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                group: libc::tcgetpgrp(libc::STDIN_FILENO),
                attrs: attrs.assume_init(),
            })
        }
    }
}

#[cfg(unix)]
impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: block SIGTTOU only on this thread while reclaiming the TTY.
        // No suspension point occurs before the original mask is restored.
        unsafe {
            let mut signals = std::mem::zeroed();
            let mut prior = std::mem::zeroed();
            libc::sigemptyset(&mut signals);
            libc::sigaddset(&mut signals, libc::SIGTTOU);
            if libc::pthread_sigmask(libc::SIG_BLOCK, &signals, &mut prior) == 0 {
                if self.group > 0 && self.group == libc::getpgrp() {
                    libc::tcsetpgrp(libc::STDIN_FILENO, self.group);
                }
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.attrs);
                libc::pthread_sigmask(libc::SIG_SETMASK, &prior, std::ptr::null_mut());
            }
        }
    }
}

pub async fn run(runtime: &Path, expected: Option<SocketAddr>) -> Result<u8> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "Interactive terminal required · use c on the dashboard to copy proxy exports"
    );
    #[cfg(unix)]
    ensure!(
        unsafe { libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() }
            && ["SUDO_UID", "PKEXEC_UID"]
                .iter()
                .all(|key| env::var_os(key).is_none()),
        "Open the proxy shell as your normal user, without sudo/pkexec"
    );
    let shell = PathBuf::from(env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()));
    ensure!(
        shell.is_absolute()
            && shell.is_file()
            && shell.canonicalize()? != env::current_exe()?.canonicalize()?,
        "Invalid SHELL executable"
    );
    let owner = ownership::detect(runtime).await;
    ensure!(
        matches!(owner, RuntimeOwnership::Managed { .. }),
        "No verified managed kernel · run boxtui status"
    );
    let host = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        core::diagnostic_mixed_proxy(runtime),
    )
    .await?
    .context("No verified local Mixed listener · run boxtui doctor")?;
    ensure!(
        expected.is_none_or(|addr| addr == host) && ownership::detect(runtime).await == owner,
        "Kernel or listener changed · retry"
    );
    let mut command = tokio::process::Command::new(shell);
    command.arg("-i").kill_on_drop(true);
    for (name, value) in variables(host) {
        command
            .env(name, &value)
            .env(name.to_ascii_uppercase(), &value);
    }
    #[cfg(unix)]
    let _terminal = Terminal::capture()?;
    eprintln!("Proxy shell · exit or Ctrl+D to return");
    let status = command
        .status()
        .await
        .context("Starting interactive shell")?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Ok((128 + signal) as u8);
        }
    }
    Ok(status.code().unwrap_or(1) as u8)
}

#[cfg(test)]
mod tests {
    #[test]
    fn exports_use_bracketed_ipv6_and_remote_dns() {
        let commands = super::exports("[::1]:2080".parse().unwrap());
        assert_eq!(
            commands,
            "export http_proxy=http://[::1]:2080\nexport https_proxy=http://[::1]:2080\nexport all_proxy=socks5h://[::1]:2080"
        );
    }
}
