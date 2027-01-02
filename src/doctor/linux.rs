use std::{
    collections::{BTreeSet, HashSet},
    ffi::CStr,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::platform;

use super::{
    network::Prefix,
    probe::{self, ApiHealth, Listener, NetworkInterface, Probe, System},
    report::{Report, Status},
};

pub(super) struct Linux;

const NFT_HINT: &str = "Inspect active rules with sudo nft list ruleset.";
const TUN_HINT: &str = "Check /dev/net/tun and its permissions with ls -l /dev/net/tun.";
const CAP_HINT: &str =
    "Inspect inherited capabilities with capsh --print, or check the service capabilities.";

impl Probe for Linux {
    async fn system(&self, pid: Option<u32>, auto_redirect: bool, report: &mut Report) -> System {
        let local = tokio::task::spawn_blocking(move || collect(pid)).await;
        let (system, findings) = match local {
            Ok(values) => values,
            Err(_) => {
                report.add(Status::Unknown, "Linux", "System inspection failed", None);
                return System::default();
            }
        };
        for (status, label, detail, hint) in findings {
            report.add(status, label, detail, hint);
        }
        let (units, nftables) =
            tokio::join!(services(pid), firewall(pid.is_some() && auto_redirect));
        for (status, label, message, hint) in units.into_iter().chain([nftables]) {
            report.add(status, label, message, hint);
        }
        system
    }

    async fn api(&self, address: SocketAddr, secret: &str) -> ApiHealth {
        probe::api(address, secret).await
    }
}

type Finding = (Status, &'static str, String, Option<&'static str>);

fn collect(pid: Option<u32>) -> (System, Vec<Finding>) {
    let mut findings = Vec::new();
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let is_wsl = release.to_ascii_lowercase().contains("microsoft");
    let container = ["/.dockerenv", "/run/.containerenv"]
        .iter()
        .any(|path| std::path::Path::new(path).exists())
        || std::env::var_os("container").is_some();
    let environment = match (is_wsl, container) {
        (true, true) => "Linux / WSL / container",
        (true, false) => "Linux / WSL",
        (false, true) => "Linux / container",
        _ => "Linux",
    };
    findings.push((Status::Ok, "Environment", environment.into(), None));
    let boot_ipv6_disabled = fs::read_to_string("/proc/cmdline").ok().map(|cmdline| {
        cmdline
            .split_whitespace()
            .any(|item| item == "ipv6.disable=1")
    });
    let default_ipv6_disabled = read_ipv6("default");
    let all_ipv6_disabled = read_ipv6("all");
    let setting = |value: Option<bool>| match value {
        Some(true) => "disabled",
        Some(false) => "enabled",
        None => "unknown",
    };
    findings.push((
        if boot_ipv6_disabled == Some(true) {
            Status::Warning
        } else if default_ipv6_disabled.is_some() || all_ipv6_disabled.is_some() {
            Status::Ok
        } else {
            Status::Unknown
        },
        "IPv6",
        format!(
            "boot={} · new interfaces={} · conf.all={}",
            setting(boot_ipv6_disabled),
            setting(default_ipv6_disabled),
            setting(all_ipv6_disabled),
        ),
        None,
    ));
    let namespace = pid.map(proc_netns);
    let different_namespace = match namespace {
        Some(Ok(ns)) => fs::read_link("/proc/self/ns/net").ok().as_ref() != Some(&ns),
        Some(Err(_)) => true,
        None => false,
    };
    if different_namespace {
        findings.push((
            Status::Unknown,
            "Namespace",
            "Core network namespace differs or is inaccessible".into(),
            Some("Run boxtui doctor from the same container or network namespace as the core."),
        ));
    }
    match platform::tun_access() {
        Ok(()) => findings.push((
            Status::Ok,
            "TUN device",
            "/dev/net/tun accessible".into(),
            None,
        )),
        Err(error) => {
            let reason = match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::NotFound) => "/dev/net/tun missing",
                Some(io::ErrorKind::PermissionDenied) => "/dev/net/tun permission denied",
                _ => "/dev/net/tun is unavailable or is not a character device",
            };
            let hint = if container {
                "Pass --device=/dev/net/tun and --cap-add=NET_ADMIN to the container."
            } else if is_wsl {
                "Check WSL 2 with wsl.exe --list --verbose and inspect /dev/net/tun."
            } else {
                TUN_HINT
            };
            findings.push((Status::Warning, "TUN device", reason.into(), Some(hint)));
        }
    }
    let mut capability_pids = vec![("CAP_NET_ADMIN", None)];
    if let Some(pid) = pid {
        capability_pids.push(("Core capability", Some(pid)));
    }
    for (label, target) in capability_pids {
        match platform::tun_capabilities(target) {
            Ok(caps) => {
                let usable = caps.effective && (target.is_some() || caps.root_exec || caps.ambient);
                findings.push((
                    if usable { Status::Ok } else { Status::Warning },
                    label,
                    format!(
                        "effective={} ambient={} bounding={}{}",
                        caps.effective,
                        caps.ambient,
                        caps.bounding,
                        if target.is_none() && !usable {
                            " · unavailable to launched core"
                        } else {
                            ""
                        },
                    ),
                    (!usable).then_some(CAP_HINT),
                ));
            }
            Err(_) => findings.push((
                Status::Unknown,
                label,
                "Process capabilities are inaccessible".into(),
                Some(CAP_HINT),
            )),
        }
    }

    let system = System {
        listeners: (!different_namespace)
            .then(|| listeners(pid).ok())
            .flatten(),
        interfaces: (!different_namespace).then(|| interfaces().ok()).flatten(),
        boot_ipv6_disabled: boot_ipv6_disabled == Some(true),
        default_ipv6_disabled,
        proxy_env: super::proxy_env(),
    };
    (system, findings)
}

fn proc_netns(pid: u32) -> io::Result<std::path::PathBuf> {
    fs::read_link(format!("/proc/{pid}/ns/net"))
}

fn read_ipv6(interface: &str) -> Option<bool> {
    let value =
        fs::read_to_string(format!("/proc/sys/net/ipv6/conf/{interface}/disable_ipv6")).ok()?;
    match value.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

pub(super) fn interfaces() -> io::Result<Vec<NetworkInterface>> {
    let mut head = std::ptr::null_mut();
    // getifaddrs returns a list owned by the caller on success.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    struct Addresses(*mut libc::ifaddrs);
    impl Drop for Addresses {
        fn drop(&mut self) {
            // The pointer originated from a successful getifaddrs.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }
    let addresses = Addresses(head);
    let mut result = Vec::new();
    let mut current = addresses.0;
    while !current.is_null() {
        // The current entry remains valid until Addresses drops the list.
        let entry = unsafe { &*current };
        current = entry.ifa_next;
        let Some((address, mask)) = sockaddr(entry.ifa_addr).zip(sockaddr(entry.ifa_netmask))
        else {
            continue;
        };
        // ifa_name is NUL terminated and belongs to the live entry.
        let name = unsafe { CStr::from_ptr(entry.ifa_name) }.to_string_lossy();
        if name.chars().any(|c| c.is_control() || c == '/') {
            continue;
        }
        let length = match mask {
            IpAddr::V4(mask) => u32::from(mask).leading_ones(),
            IpAddr::V6(mask) => u128::from(mask).leading_ones(),
        };
        let tun = std::path::Path::new(&format!("/sys/class/net/{name}/tun_flags")).exists();
        result.push(NetworkInterface {
            ipv6_disabled: read_ipv6(&name),
            name: name.into_owned(),
            prefix: Prefix { address, length },
            tun,
        });
    }
    Ok(result)
}

fn sockaddr(address: *const libc::sockaddr) -> Option<IpAddr> {
    if address.is_null() {
        return None;
    }
    // getifaddrs returns sockaddr_in or sockaddr_in6 when the family says so.
    match unsafe { (*address).sa_family as libc::c_int } {
        libc::AF_INET => {
            let address = unsafe { &*address.cast::<libc::sockaddr_in>() };
            Some(Ipv4Addr::from(address.sin_addr.s_addr.to_ne_bytes()).into())
        }
        libc::AF_INET6 => {
            let address = unsafe { &*address.cast::<libc::sockaddr_in6>() };
            Some(Ipv6Addr::from(address.sin6_addr.s6_addr).into())
        }
        _ => None,
    }
}

fn listeners(pid: Option<u32>) -> io::Result<Vec<Listener>> {
    let owned = pid.and_then(|pid| crate::core::proc_socket_inodes(pid).ok());
    let ipv4 = fs::read_to_string("/proc/net/tcp")?;
    let ipv6 = match fs::read_to_string("/proc/net/tcp6") {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    Ok(parse_listeners(&ipv4, owned.as_ref(), pid.is_some())
        .chain(parse_listeners(&ipv6, owned.as_ref(), pid.is_some()))
        .collect())
}

pub(super) fn parse_listeners<'a>(
    proc_tcp: &'a str,
    owned: Option<&'a BTreeSet<u64>>,
    managed_running: bool,
) -> impl Iterator<Item = Listener> + 'a {
    crate::core::proc_tcp_listeners(proc_tcp).map(move |(address, inode)| Listener {
        address,
        managed: owned
            .map(|inodes| inodes.contains(&inode))
            .or((!managed_running).then_some(false)),
    })
}

async fn query(program: &str, args: &[&str], max_bytes: u64) -> Option<Vec<u8>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?.take(max_bytes + 1);
    let mut bytes = Vec::new();
    timeout(Duration::from_secs(2), async {
        stdout.read_to_end(&mut bytes).await.ok()?;
        if bytes.len() as u64 > max_bytes {
            return None;
        }
        child.wait().await.ok()?.success().then_some(bytes)
    })
    .await
    .ok()?
}

async fn services(pid: Option<u32>) -> Vec<Finding> {
    let mut units = vec![
        "boxtui-core.service".to_owned(),
        "sing-box.service".to_owned(),
    ];
    if let Some(pid) = pid
        && let Ok(cgroup) = tokio::fs::read_to_string(format!("/proc/{pid}/cgroup")).await
        && let Some(unit) = cgroup.lines().find_map(|line| {
            line.rsplit('/')
                .find(|item| {
                    item.ends_with(".service")
                        && item
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "_.@-".contains(c))
                })
                .map(str::to_owned)
        })
        && !units.contains(&unit)
    {
        units.truncate(1);
        units.push(unit);
    }
    let mut findings = Vec::new();
    for unit in units {
        let Some(bytes) = query(
            "systemctl",
            &[
                "show",
                "--no-pager",
                "--property=LoadState,MainPID,AmbientCapabilities,CapabilityBoundingSet",
                "--",
                &unit,
            ],
            8 * 1024,
        )
        .await
        else {
            continue;
        };
        let output = String::from_utf8_lossy(&bytes);
        let field = |name: &str| {
            output.lines().find_map(|line| {
                line.split_once('=')
                    .and_then(|(key, value)| (key == name).then_some(value))
            })
        };
        if field("LoadState") != Some("loaded") {
            continue;
        }
        let ambient = field("AmbientCapabilities").is_some_and(has_net_admin);
        let bounding = field("CapabilityBoundingSet").is_some_and(has_net_admin);
        let service_pid = field("MainPID")
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|&pid| pid != 0);
        let effective = service_pid
            .and_then(|pid| platform::tun_capabilities(Some(pid)).ok())
            .map(|caps| caps.effective);
        let detail = format!(
            "{unit} · PID {} · ambient={ambient} bounding={bounding} effective={}",
            service_pid.map_or_else(|| "none".into(), |pid| pid.to_string()),
            effective.map_or_else(|| "unknown".into(), |value| value.to_string()),
        );
        let missing = !bounding || effective == Some(false);
        findings.push((
            if missing { Status::Warning } else { Status::Ok },
            "systemd",
            detail,
            missing.then_some(CAP_HINT),
        ));
    }
    if findings.is_empty() {
        findings.push((
            Status::Unknown,
            "systemd",
            "No inspectable core unit".into(),
            None,
        ));
    }
    findings
}

fn has_net_admin(value: &str) -> bool {
    value
        .split_whitespace()
        .any(|token| token.eq_ignore_ascii_case("cap_net_admin"))
}

async fn firewall(managed_redirect: bool) -> Finding {
    if let Some(bytes) = query("nft", &["-j", "list", "ruleset"], 2 * 1024 * 1024).await
        && let Ok(value) = serde_json::from_slice(&bytes)
    {
        let count = suspicious_rules(&value, managed_redirect);
        if count == 0 {
            return (
                Status::Ok,
                "nftables",
                "No candidate foreign redirect rules".into(),
                None,
            );
        }
        return (
            Status::Warning,
            "nftables",
            format!("{count} redirect rules could intercept TUN or local traffic"),
            Some(NFT_HINT),
        );
    }
    (
        Status::Unknown,
        "nftables",
        "Rules unavailable (tool, permissions or output limit)".into(),
        Some(NFT_HINT),
    )
}

pub(super) fn suspicious_rules(value: &Value, managed_redirect: bool) -> usize {
    let Some(entries) = value["nftables"].as_array() else {
        return 0;
    };
    let redirected_chains = entries
        .iter()
        .filter_map(|item| item.get("chain"))
        .filter(|chain| matches!(chain["hook"].as_str(), Some("prerouting" | "output")))
        .filter_map(|chain| {
            Some((
                chain["family"].as_str()?,
                chain["table"].as_str()?,
                chain["name"].as_str()?,
            ))
        })
        .collect::<HashSet<_>>();
    entries
        .iter()
        .filter_map(|item| item.get("rule"))
        .filter(|rule| {
            if managed_redirect && rule["table"] == "sing-box" {
                return false;
            }
            let Some(expressions) = rule["expr"].as_array() else {
                return false;
            };
            let hooked = rule["family"]
                .as_str()
                .zip(rule["table"].as_str())
                .zip(rule["chain"].as_str())
                .is_some_and(|((family, table), chain)| {
                    redirected_chains.contains(&(family, table, chain))
                });
            expressions.iter().any(|expr| {
                expr.get("tproxy").is_some() || (hooked && expr.get("redirect").is_some())
            })
        })
        .count()
}
