use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

#[cfg(target_os = "linux")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use anyhow::{Context, Result, bail};
use tokio::time::{self, Instant};

use super::{Running, kernel};
use crate::clash_api::Endpoint;

const DEADLINE: Duration = Duration::from_secs(4);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(75);
const NO_LISTENER_GRACE: Duration = Duration::from_millis(700);

pub(super) struct Readiness {
    endpoint: Option<Endpoint>,
    ports: BTreeMap<u16, String>,
}

pub(super) type Sockets = BTreeMap<u16, BTreeSet<u64>>;

impl Readiness {
    pub(super) fn from_config(bytes: &[u8]) -> Result<Self> {
        let mut ports = BTreeMap::new();
        let Some(config) = kernel::read_native_json(bytes) else {
            return Ok(Self {
                endpoint: None,
                ports,
            });
        };
        for inbound in config["inbounds"].as_array().into_iter().flatten() {
            // These inbounds have a TCP listener unless explicitly configured for UDP.
            if inbound["network"].as_str() == Some("udp")
                || !matches!(
                    inbound["type"].as_str(),
                    Some("mixed" | "socks" | "http" | "redirect" | "direct" | "tproxy")
                )
            {
                continue;
            }
            let Some(port) = inbound["listen_port"]
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port != 0)
            else {
                continue;
            };
            ports.insert(port, probe_host(inbound["listen"].as_str().unwrap_or("::")));
        }
        let endpoint = Endpoint::from_config(&config)?;
        if let Some((host, port)) = config
            .pointer("/experimental/clash_api/external_controller")
            .and_then(serde_json::Value::as_str)
            .and_then(|address| address.rsplit_once(':'))
            .and_then(|(host, port)| Some((host, port.parse().ok()?)))
            .filter(|(_, port)| *port != 0)
        {
            ports.insert(port, probe_host(host));
        }
        Ok(Self { endpoint, ports })
    }

    pub(super) fn endpoint(&self) -> Option<Endpoint> {
        self.endpoint.clone()
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn before_reload(&self, pid: u32) -> Option<Sockets> {
        if self.ports.is_empty() {
            return None;
        }
        let sockets = owned_listeners(pid).await.ok()?;
        // A snapshot with no listeners cannot prove that the incumbent was replaced.
        (!sockets.is_empty()).then_some(sockets)
    }

    pub(super) async fn confirm(
        &self,
        running: &mut Running,
        incumbent: Option<&Sockets>,
    ) -> Result<()> {
        let result = self.wait_for_listeners(running, incumbent).await;
        #[cfg(target_os = "linux")]
        if let Err(error) = result {
            // An early exit can remove the log files before the async tailer
            // delivers the fatal line. Read only this candidate's bounded tail.
            let files = super::KernelLogFiles::for_config(running.config.path());
            let credentials = running.credentials.clone();
            let detail = tokio::task::spawn_blocking(move || {
                [files.stderr, files.stdout].iter().find_map(|path| {
                    use std::io::{Read, Seek, SeekFrom};
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut file = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(path)
                        .ok()?;
                    let metadata = file.metadata().ok()?;
                    if !metadata.is_file() {
                        return None;
                    }
                    let offset = metadata.len().saturating_sub(16 * 1024);
                    file.seek(SeekFrom::Start(offset)).ok()?;
                    let mut bytes = Vec::new();
                    file.take(16 * 1024).read_to_end(&mut bytes).ok()?;
                    let text = String::from_utf8_lossy(&bytes);
                    let line = text
                        .lines()
                        .skip(usize::from(offset != 0))
                        .filter(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower.contains("fatal") || lower.contains("error")
                        })
                        .last()?;
                    let credentials = credentials
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    Some(kernel::redact(line, &credentials))
                })
            })
            .await
            .ok()
            .flatten();
            return Err(match detail {
                Some(line) => error.context(line),
                None => error,
            });
        }
        result
    }

    async fn wait_for_listeners(
        &self,
        running: &mut Running,
        incumbent: Option<&Sockets>,
    ) -> Result<()> {
        if self.ports.is_empty() {
            if let Ok(status) = time::timeout(NO_LISTENER_GRACE, running.process.wait()).await {
                bail!("sing-box exited while applying configuration ({})", status?);
            }
            return Ok(());
        }

        let until = Instant::now() + DEADLINE;
        let mut reason = anyhow::anyhow!("expected TCP listeners have not opened");
        while Instant::now() < until {
            if let Some(status) = running.process.poll_exit()? {
                bail!("sing-box exited while applying configuration ({status})");
            }
            match time::timeout_at(until, self.listeners_ready(running.process.id(), incumbent))
                .await
            {
                Ok(Ok(())) => {
                    if let Some(status) = running.process.poll_exit()? {
                        bail!("sing-box exited while applying configuration ({status})");
                    }
                    return Ok(());
                }
                Ok(Err(error)) => reason = error,
                Err(_) => break,
            }
            time::sleep(SAMPLE_INTERVAL).await;
        }
        Err(reason.context("sing-box readiness check timed out"))
    }

    async fn listeners_ready(&self, pid: u32, incumbent: Option<&Sockets>) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let sockets = owned_listeners(pid).await?;
            if !matches_generation(&sockets, self.ports.keys().copied(), incumbent) {
                bail!("expected TCP listeners for the new configuration have not opened");
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (pid, incumbent);
            for (port, host) in &self.ports {
                time::timeout(
                    Duration::from_millis(300),
                    tokio::net::TcpStream::connect((host.as_str(), *port)),
                )
                .await
                .context("TCP listener timed out")?
                .context("expected TCP listener has not opened")?;
            }
        }
        if let Some(endpoint) = &self.endpoint {
            time::timeout(Duration::from_millis(600), endpoint.readiness())
                .await
                .context("Clash API probe timed out")??;
        }
        Ok(())
    }
}

fn probe_host(host: &str) -> String {
    match host.trim_matches(['[', ']']) {
        "0.0.0.0" => "127.0.0.1".into(),
        "::" => "::1".into(),
        "" => "127.0.0.1".into(),
        value => value.to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn matches_generation(
    current: &Sockets,
    ports: impl Iterator<Item = u16>,
    incumbent: Option<&Sockets>,
) -> bool {
    if let Some(incumbent) = incumbent {
        let old: BTreeSet<_> = incumbent.values().flatten().collect();
        if current.values().flatten().any(|inode| old.contains(inode)) {
            return false;
        }
    }
    ports.into_iter().all(|port| current.contains_key(&port))
}

#[cfg(target_os = "linux")]
async fn owned_listeners(pid: u32) -> Result<Sockets> {
    tokio::task::spawn_blocking(move || {
        let (owned, listeners) = process_listeners(pid)?;
        Ok(group_owned_ports(&listeners, &owned))
    })
    .await?
}

#[cfg(target_os = "linux")]
fn group_owned_ports(listeners: &[(SocketAddr, u64)], owned: &BTreeSet<u64>) -> Sockets {
    let mut ports = Sockets::new();
    for (address, inode) in listeners {
        if owned.contains(inode) {
            ports.entry(address.port()).or_default().insert(*inode);
        }
    }
    ports
}

#[cfg(target_os = "linux")]
pub(super) fn owns_listener(pid: u32, address: SocketAddr) -> bool {
    let Ok((owned, listeners)) = process_listeners(pid) else {
        return false;
    };
    let mut found = false;
    for (addr, inode) in listeners {
        if addr.port() == address.port() {
            if !owned.contains(&inode) {
                return false;
            }
            found |= addr == address
                || (addr.ip().is_unspecified() && addr.is_ipv4() == address.is_ipv4());
        }
    }
    found
}

#[cfg(target_os = "linux")]
fn process_listeners(pid: u32) -> Result<(BTreeSet<u64>, ProcTcpListeners)> {
    let path = std::path::PathBuf::from(format!("/proc/{pid}"));
    let sockets = proc_socket_inodes(pid).context("inspecting sing-box file descriptors")?;
    let ipv4 = std::fs::read_to_string(path.join("net/tcp"))?;
    let mut listeners: ProcTcpListeners = proc_tcp_listeners(&ipv4).collect();
    match std::fs::read_to_string(path.join("net/tcp6")) {
        Ok(tcp6) => listeners.extend(proc_tcp_listeners(&tcp6)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((sockets, listeners))
}

#[cfg(target_os = "linux")]
type ProcTcpListeners = Vec<(SocketAddr, u64)>;

#[cfg(target_os = "linux")]
pub(crate) fn proc_socket_inodes(pid: u32) -> std::io::Result<BTreeSet<u64>> {
    let mut sockets = BTreeSet::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        let target = match std::fs::read_link(entry?.path()) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(inode) = target
            .to_str()
            .and_then(|value| value.strip_prefix("socket:["))
            .and_then(|value| value.strip_suffix(']'))
            .and_then(|value| value.parse().ok())
        {
            sockets.insert(inode);
        }
    }
    Ok(sockets)
}

#[cfg(target_os = "linux")]
pub(super) fn local_mixed_listener(
    pid: u32,
    config: &serde_json::Value,
) -> Result<Option<SocketAddr>> {
    let own_namespace = std::fs::read_link("/proc/self/ns/net")?;
    if std::fs::read_link(format!("/proc/{pid}/ns/net"))? != own_namespace {
        return Ok(None);
    }
    let (owned, listeners) = process_listeners(pid)?;
    Ok(mixed_candidate(config, &listeners, &owned))
}

#[cfg(target_os = "linux")]
pub(super) fn access_addresses(
    pid: u32,
    config: &serde_json::Value,
) -> Option<(SocketAddr, SocketAddr)> {
    let client = local_mixed_listener(pid, config).ok()??;
    let bind = config["inbounds"].as_array()?.iter().find(|inbound| {
        inbound["type"] == "mixed"
            && inbound["listen_port"].as_u64() == Some(client.port().into())
            && probe_host(inbound["listen"].as_str().unwrap_or("::")) == client.ip().to_string()
    })?;
    let ip = bind["listen"].as_str().unwrap_or("::").parse().ok()?;
    Some((SocketAddr::new(ip, client.port()), client))
}

#[cfg(target_os = "linux")]
fn mixed_candidate(
    config: &serde_json::Value,
    listeners: &[(SocketAddr, u64)],
    owned: &BTreeSet<u64>,
) -> Option<SocketAddr> {
    config["inbounds"].as_array()?.iter().find_map(|inbound| {
        if inbound["type"] != "mixed"
            || inbound["network"] == "udp"
            || inbound["users"]
                .as_array()
                .is_some_and(|users| !users.is_empty())
        {
            return None;
        }
        let host = inbound["listen"].as_str().unwrap_or("::");
        let bind: IpAddr = host.parse().ok()?;
        let loopback: IpAddr = probe_host(host).parse().ok()?;
        if !loopback.is_loopback() {
            return None;
        }
        let port = u16::try_from(inbound["listen_port"].as_u64()?).ok()?;
        let expected = SocketAddr::new(bind, port);
        let has_expected = listeners
            .iter()
            .any(|(address, inode)| *address == expected && owned.contains(inode));
        // A competing socket on the same port could receive the request on a
        // wildcard or dual-stack bind even though the managed socket also exists.
        let conflicting = listeners
            .iter()
            .any(|(address, inode)| address.port() == port && !owned.contains(inode));
        (has_expected && !conflicting).then_some(SocketAddr::new(loopback, port))
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_tcp_listeners(text: &str) -> impl Iterator<Item = (SocketAddr, u64)> + '_ {
    text.lines().skip(1).filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (address, port) = fields.nth(1)?.rsplit_once(':')?;
        // Only TCP_LISTEN matters. Established sockets may outlive a reload.
        if fields.nth(1) != Some("0A") {
            return None;
        }
        let inode = fields.nth(5)?.parse().ok()?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let ip = proc_ip(address)?;
        Some((SocketAddr::new(ip, port), inode))
    })
}

#[cfg(target_os = "linux")]
fn proc_ip(encoded: &str) -> Option<IpAddr> {
    let word = |part| u32::from_str_radix(part, 16).ok().map(u32::to_ne_bytes);
    match encoded.len() {
        8 => Some(Ipv4Addr::from(word(encoded)?).into()),
        32 => {
            let mut bytes = [0; 16];
            for (index, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                chunk.copy_from_slice(&word(encoded.get(index * 8..(index + 1) * 8)?)?);
            }
            Some(Ipv6Addr::from(bytes).into())
        }
        _ => None,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_real_proc_socket_ownership() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let sockets = owned_listeners(std::process::id()).await.unwrap();
        assert!(matches_generation(&sockets, [port].into_iter(), None));
        drop(listener);
        let after = owned_listeners(std::process::id()).await.unwrap();
        assert!(!after.contains_key(&port));
    }

    #[test]
    fn mixed_discovery_requires_an_unambiguous_owned_loopback_listener() {
        let config = serde_json::json!({"inbounds": [{
            "type":"mixed", "listen":"0.0.0.0", "listen_port":2080
        }]});
        let expected = "127.0.0.1:2080".parse().unwrap();
        let first = ("0.0.0.0:2080".parse().unwrap(), 10);
        let other = ("127.0.0.1:2080".parse().unwrap(), 11);
        let owned = [10].into_iter().collect();
        assert_eq!(mixed_candidate(&config, &[first], &owned), Some(expected));
        assert_eq!(mixed_candidate(&config, &[other], &owned), None);
        assert_eq!(mixed_candidate(&config, &[first, other], &owned), None);
        let mut private = config;
        private["inbounds"][0]["users"] = serde_json::json!([{"username":"authenticated"}]);
        assert_eq!(mixed_candidate(&private, &[first], &owned), None);
    }

    #[test]
    fn proc_listener_addresses_decode_v4_and_v6_in_native_word_order() {
        assert_eq!(
            proc_ip(&format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]))),
            Some(Ipv4Addr::LOCALHOST.into())
        );
        assert_eq!(
            proc_ip(&format!(
                "000000000000000000000000{:08X}",
                u32::from_ne_bytes([0, 0, 0, 1])
            )),
            Some(Ipv6Addr::LOCALHOST.into())
        );
    }

    #[test]
    fn reload_requires_new_owned_tcp_listeners() {
        let table = "header\n\
          0: 0100007F:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 123\n\
          1: 0100007F:1F90 0100007F:8BDB 01 0:0 0:0 0 1000 0 124\n\
          2: 0100007F:2382 00000000:0000 0A 0:0 0:0 0 1000 0 999";
        let listeners: Vec<_> = proc_tcp_listeners(table).collect();
        let old = group_owned_ports(&listeners, &[123, 124].into_iter().collect());
        assert_eq!(
            old,
            [(8080, [123].into_iter().collect())].into_iter().collect()
        );
        assert!(matches_generation(&old, [8080].into_iter(), None));
        assert!(!matches_generation(&old, [8080].into_iter(), Some(&old)));
        let replacement = [(8080, [321].into_iter().collect())].into_iter().collect();
        assert!(matches_generation(
            &replacement,
            [8080].into_iter(),
            Some(&old)
        ));
        assert!(!matches_generation(
            &replacement,
            [8080, 9090].into_iter(),
            Some(&old)
        ));
    }
}
