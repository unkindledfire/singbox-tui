mod updates;

pub use self::updates::{Release, install, latest};

use anyhow::{Result, ensure};

#[cfg(unix)]
use self::unix::{NativeProxy, tun_permission};
#[cfg(windows)]
use self::windows::{NativeProxy, tun_permission};

#[derive(Default)]
pub struct SystemProxy {
    native: NativeProxy,
    enabled: bool,
}

trait ProxySettings {
    fn enable(&mut self, port: u16) -> Result<Option<String>>;
    fn disable(&mut self) -> Result<Option<String>>;
}

impl SystemProxy {
    pub fn set(&mut self, port: u16, enabled: bool) -> Result<Option<String>> {
        let result = if enabled {
            ensure!(port != 0, "system proxy requires a nonzero Mixed port");
            self.native.enable(port)?
        } else {
            self.native.disable()?
        };
        self.enabled = enabled;
        Ok(result)
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

pub fn remote_session() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

pub fn check_tun() -> Result<()> {
    tun_permission()
}

#[cfg(target_os = "linux")]
pub(crate) use self::unix::{tun_access, tun_capabilities};

#[cfg(unix)]
mod unix {
    use super::*;

    #[derive(Default)]
    pub(super) struct NativeProxy;

    const CLEAR: &str = "unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY";

    impl ProxySettings for NativeProxy {
        fn enable(&mut self, port: u16) -> Result<Option<String>> {
            let value = format!("http://127.0.0.1:{port}");
            Ok(Some(format!(
                "export http_proxy='{value}' https_proxy='{value}' HTTP_PROXY='{value}' HTTPS_PROXY='{value}'"
            )))
        }

        fn disable(&mut self) -> Result<Option<String>> {
            Ok(Some(CLEAR.to_owned()))
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) struct TunCapabilities {
        pub effective: bool,
        pub ambient: bool,
        pub bounding: bool,
        pub root_exec: bool,
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn tun_capabilities(pid: Option<u32>) -> Result<TunCapabilities> {
        use anyhow::Context;
        let path = pid.map_or_else(
            || "/proc/self/status".into(),
            |pid| format!("/proc/{pid}/status"),
        );
        let status = std::fs::read_to_string(path).context("reading Linux process capabilities")?;
        // Linux exec keeps an ambient capability for ordinary binaries. Effective-only
        // file capabilities on boxtui do not transfer to the child.
        let bounding = has_net_admin(&status, "CapBnd:");
        let root_exec = pid.is_none() && unsafe { libc::geteuid() } == 0 && {
            const SECBIT_NOROOT: libc::c_int = 1;
            let securebits = unsafe { libc::prctl(libc::PR_GET_SECUREBITS, 0, 0, 0, 0) };
            securebits >= 0 && securebits & SECBIT_NOROOT == 0 && bounding
        };
        Ok(TunCapabilities {
            effective: has_net_admin(&status, "CapEff:"),
            ambient: has_net_admin(&status, "CapAmb:"),
            bounding,
            root_exec,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn tun_permission() -> Result<()> {
        let capabilities = tun_capabilities(None)?;
        ensure!(
            capabilities.effective,
            "TUN requires effective CAP_NET_ADMIN"
        );
        ensure!(
            capabilities.root_exec || capabilities.ambient,
            "TUN requires CAP_NET_ADMIN inherited by sing-box. Run with root privileges or ambient CAP_NET_ADMIN."
        );
        tun_access()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn tun_access() -> Result<()> {
        use anyhow::Context;
        use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

        ensure!(
            std::fs::metadata("/dev/net/tun")
                .context("reading /dev/net/tun")?
                .file_type()
                .is_char_device(),
            "/dev/net/tun must be a character device"
        );
        let tun = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/net/tun")
            .context("opening /dev/net/tun for TUN mode")?;
        ensure!(
            tun.metadata()?.file_type().is_char_device(),
            "/dev/net/tun must be a character device"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn has_net_admin(status: &str, capability_set: &str) -> bool {
        const CAP_NET_ADMIN: u64 = 1 << 12;
        status
            .lines()
            .find_map(|line| line.strip_prefix(capability_set))
            .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
            .is_some_and(|bits| bits & CAP_NET_ADMIN != 0)
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn tun_permission() -> Result<()> {
        anyhow::bail!("TUN permission detection is available on Linux and Windows")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn proxy_prints_safe_shell_commands_without_updating_current_environment() {
            let mut proxy = SystemProxy::default();
            let command = proxy.set(8080, true).unwrap().unwrap();
            assert!(proxy.enabled());
            assert_eq!(command.matches("'http://127.0.0.1:8080'").count(), 4);
            assert!(proxy.set(0, true).is_err());
            assert_eq!(proxy.set(0, false).unwrap().as_deref(), Some(CLEAR));
            assert!(!proxy.enabled());
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn checks_effective_network_admin_bit() {
            let status =
                "CapEff:\t0000000000001000\nCapAmb:\t0000000000000001\nCapBnd:\t0000000000001000\n";
            assert!(has_net_admin(status, "CapEff:"));
            assert!(has_net_admin(status, "CapBnd:"));
            assert!(!has_net_admin(status, "CapAmb:"));
            assert!(!has_net_admin("CapEff:\tinvalid", "CapEff:"));
        }
    }
}

#[cfg(windows)]
mod windows;
