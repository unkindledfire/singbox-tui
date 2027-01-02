use std::net::IpAddr;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::Preferences;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkSettings {
    pub allow_lan: bool,
    pub tun: bool,
    pub mixed_port: u16,
    pub api_port: u16,
    pub tun_stack: String,
    pub tun_addresses: Vec<String>,
    pub tun_auto_route: bool,
    pub tun_auto_redirect: bool,
    pub tun_filter_ipv6: bool,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Preferences::default().network()
    }
}

pub(super) fn default_tun_addresses() -> Vec<String> {
    ["172.19.0.1/30", "fdfe:dcba:9876::1/126"]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

impl NetworkSettings {
    pub fn tun_changed(&self, next: &Self) -> bool {
        self.tun != next.tun
            || self.tun_auto_route != next.tun_auto_route
            || self.tun_auto_redirect != next.tun_auto_redirect
            || self.tun_filter_ipv6 != next.tun_filter_ipv6
            || self.tun_stack != next.tun_stack
            || self.tun_addresses != next.tun_addresses
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.mixed_port != 0 && self.api_port != 0 && self.mixed_port != self.api_port,
            "Mixed and API ports must be nonzero and different"
        );
        self.validate_tun()
    }

    fn validate_tun(&self) -> Result<()> {
        ensure!(
            matches!(self.tun_stack.as_str(), "system" | "gvisor" | "mixed"),
            "TUN stack must be system, gvisor or mixed"
        );
        ensure!(
            !self.tun_auto_redirect || self.tun_auto_route,
            "TUN auto_redirect requires auto_route"
        );
        ensure!(
            !self.tun_auto_redirect || cfg!(target_os = "linux"),
            "TUN auto_redirect requires Linux"
        );
        ensure!(
            !self.tun_addresses.is_empty() && self.tun_addresses.len() <= 64,
            "TUN needs between 1 and 64 CIDR addresses"
        );
        for item in &self.tun_addresses {
            let (address, length) = item
                .split_once('/')
                .context("TUN addresses require CIDR prefixes")?;
            let address: IpAddr = address.parse().context("Invalid TUN IP address")?;
            let length: u8 = length.parse().context("Invalid TUN prefix length")?;
            ensure!(
                length <= if address.is_ipv4() { 32 } else { 128 },
                "Invalid TUN prefix length"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub(crate) struct RawNetwork {
    pub allow_lan: Option<bool>,
    pub tun: Option<bool>,
    pub mixed_port: Option<u16>,
    pub api_port: Option<u16>,
    pub tun_stack: Option<String>,
    pub tun_addresses: Option<Vec<String>>,
    pub tun_auto_route: Option<bool>,
    pub tun_auto_redirect: Option<bool>,
}

impl RawNetwork {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    fn update(&mut self, before: &NetworkSettings, after: &NetworkSettings) {
        if before.allow_lan != after.allow_lan {
            self.allow_lan = Some(after.allow_lan);
        }
        if before.tun != after.tun {
            self.tun = Some(after.tun);
        }
        if before.mixed_port != after.mixed_port {
            self.mixed_port = Some(after.mixed_port);
        }
        if before.api_port != after.api_port {
            self.api_port = Some(after.api_port);
        }
        if before.tun_stack != after.tun_stack {
            self.tun_stack = Some(after.tun_stack.clone());
        }
        if before.tun_addresses != after.tun_addresses {
            self.tun_addresses = Some(after.tun_addresses.clone());
        }
        if before.tun_auto_route != after.tun_auto_route {
            self.tun_auto_route = Some(after.tun_auto_route);
        }
        if before.tun_auto_redirect != after.tun_auto_redirect {
            self.tun_auto_redirect = Some(after.tun_auto_redirect);
        }
    }
}

impl Preferences {
    pub fn network(&self) -> NetworkSettings {
        NetworkSettings {
            allow_lan: self.allow_lan,
            tun: self.tun,
            mixed_port: self.mixed_port,
            api_port: self.api_port,
            tun_stack: self.tun_stack.clone(),
            tun_addresses: self.tun_addresses.clone(),
            tun_auto_route: self.tun_auto_route,
            tun_auto_redirect: self.tun_auto_redirect,
            tun_filter_ipv6: self.tun_filter_ipv6,
        }
    }

    pub fn update_network(
        &mut self,
        before: &NetworkSettings,
        after: &NetworkSettings,
        raw: bool,
    ) -> Result<()> {
        ensure!(
            before.tun_stack == after.tun_stack || self.explicit_tun_stack(),
            "This sing-box version uses its default TUN stack"
        );
        if raw {
            after.validate_tun()?;
            let mixed_changed = before.mixed_port != after.mixed_port;
            let api_changed = before.api_port != after.api_port;
            ensure!(
                (!mixed_changed || after.mixed_port != 0) && (!api_changed || after.api_port != 0),
                "New mixed and API ports must be nonzero"
            );
            ensure!(
                !(mixed_changed || api_changed) || after.mixed_port != after.api_port,
                "Mixed and API ports must be different"
            );
            self.raw_network.update(before, after);
            self.tun_filter_ipv6 = after.tun_filter_ipv6;
            return Ok(());
        }
        after.validate()?;
        let mut changes = RawNetwork::default();
        changes.update(before, after);
        self.allow_lan = changes.allow_lan.unwrap_or(self.allow_lan);
        self.tun = changes.tun.unwrap_or(self.tun);
        self.mixed_port = changes.mixed_port.unwrap_or(self.mixed_port);
        self.api_port = changes.api_port.unwrap_or(self.api_port);
        if let Some(stack) = changes.tun_stack {
            self.tun_stack = stack;
        }
        if let Some(addresses) = changes.tun_addresses {
            self.tun_addresses = addresses;
        }
        self.tun_auto_route = changes.tun_auto_route.unwrap_or(self.tun_auto_route);
        self.tun_auto_redirect = changes.tun_auto_redirect.unwrap_or(self.tun_auto_redirect);
        self.tun_filter_ipv6 = after.tun_filter_ipv6;
        Ok(())
    }

    pub(super) fn explicit_tun_stack(&self) -> bool {
        self.kernel_version
            .is_none_or(super::KernelVersion::supports_explicit_tun_stack)
    }
}

pub(super) fn ipv6_disabled(interface: Option<&str>) -> bool {
    #[cfg(target_os = "linux")]
    {
        if std::fs::read_to_string("/proc/cmdline")
            .is_ok_and(|line| line.split_whitespace().any(|part| part == "ipv6.disable=1"))
        {
            return true;
        }
        let safe = interface.filter(|name| {
            !name.is_empty()
                && !matches!(*name, "." | "..")
                && !name.contains('/')
                && !name.chars().any(char::is_control)
        });
        let read = |name: &str| {
            let value =
                std::fs::read_to_string(format!("/proc/sys/net/ipv6/conf/{name}/disable_ipv6"))
                    .ok()?;
            match value.trim() {
                "0" => Some(false),
                "1" => Some(true),
                _ => None,
            }
        };
        safe.and_then(read).or_else(|| read("default")) == Some(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = interface;
        false
    }
}
