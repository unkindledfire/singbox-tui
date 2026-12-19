use std::{
    io,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
};

use anyhow::Context;
use windows_sys::Win32::{
    Networking::WinInet::{
        INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW,
    },
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
use winreg::{
    RegKey, RegValue,
    enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE},
};

use super::*;

const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[derive(Default)]
pub(super) struct NativeProxy {
    original: Option<RegistrySettings>,
}

struct RegistrySettings {
    enable: Option<RegValue<'static>>,
    server: Option<RegValue<'static>>,
}

impl RegistrySettings {
    fn snapshot(key: &RegKey) -> io::Result<Self> {
        Ok(Self {
            enable: read_value(key, "ProxyEnable")?,
            server: read_value(key, "ProxyServer")?,
        })
    }

    fn restore(&self, key: &RegKey) -> io::Result<()> {
        let server = restore_value(key, "ProxyServer", self.server.as_ref());
        let enable = restore_value(key, "ProxyEnable", self.enable.as_ref());
        let refresh = notify();
        server.and(enable).and(refresh)
    }
}

impl ProxySettings for NativeProxy {
    fn enable(&mut self, port: u16) -> Result<Option<String>> {
        let key = settings()?;
        let previous = RegistrySettings::snapshot(&key)?;
        let result = (|| {
            key.set_value("ProxyServer", &format!("127.0.0.1:{port}"))?;
            key.set_value("ProxyEnable", &1_u32)?;
            notify()
        })();
        if let Err(error) = result {
            if previous.restore(&key).is_err() && self.original.is_none() {
                self.original = Some(previous);
            }
            return Err(error).context("applying Windows Internet Settings proxy");
        }
        if self.original.is_none() {
            self.original = Some(previous);
        }
        Ok(None)
    }

    fn disable(&mut self) -> Result<Option<String>> {
        if let Some(original) = &self.original {
            original
                .restore(&settings()?)
                .context("restoring Windows Internet Settings proxy")?;
            self.original = None;
        }
        Ok(None)
    }
}

impl Drop for NativeProxy {
    fn drop(&mut self) {
        let _result = self.disable();
    }
}

fn settings() -> io::Result<RegKey> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(INTERNET_SETTINGS, KEY_QUERY_VALUE | KEY_SET_VALUE)
}

fn read_value(key: &RegKey, name: &str) -> io::Result<Option<RegValue<'static>>> {
    match key.get_raw_value(name) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn restore_value(key: &RegKey, name: &str, value: Option<&RegValue<'_>>) -> io::Result<()> {
    match value {
        Some(value) => key.set_raw_value(name, value),
        None => match key.delete_value(name) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

fn notify() -> io::Result<()> {
    let refresh = |option| {
        // A null session handle applies the notification to Internet Settings.
        if unsafe { InternetSetOptionW(null(), option, null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    let settings_changed = refresh(INTERNET_OPTION_SETTINGS_CHANGED);
    let refresh = refresh(INTERNET_OPTION_REFRESH);
    settings_changed.and(refresh)
}

pub(super) fn tun_permission() -> Result<()> {
    let mut handle = null_mut();
    // The pseudo process handle is valid for this process, and a successful call returns an owned token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
        return Err(io::Error::last_os_error()).context("opening current process token");
    }
    let token = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    // The buffer matches the TokenElevation information class.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("checking process elevation");
    }
    ensure!(
        elevation.TokenIsElevated != 0,
        "TUN requires running boxtui as Administrator"
    );
    Ok(())
}
