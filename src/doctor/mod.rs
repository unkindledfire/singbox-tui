#[cfg(target_os = "linux")]
mod linux;
mod network;
mod probe;
mod report;
#[cfg(test)]
mod tests;

use std::{
    fs,
    io::{self, Read},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde_json::Value;

use crate::{
    config::{self, Settings, profiles::Library},
    core::ownership::{self, EXTERNAL_UNIT, RuntimeOwnership},
    sub::Store,
};

pub use self::report::Report;
use self::{
    network::{NetworkConfig, Prefix, Tun},
    probe::{ApiHealth, Listener, NetworkInterface, Probe, System},
    report::Status,
};

#[derive(Clone, Copy)]
enum Session {
    Stopped,
    Running(u32),
    Unverified,
}

impl Session {
    fn pid(self) -> Option<u32> {
        match self {
            Self::Running(pid) => Some(pid),
            _ => None,
        }
    }
}

struct DiagnosticInput {
    session: Session,
    binary: Option<PathBuf>,
    config: Result<Option<Value>>,
}

pub async fn diagnose(settings: Settings) -> Result<Report> {
    let (service, input) = tokio::join!(
        ownership::external_service(),
        tokio::task::spawn_blocking(move || read_input(&settings)),
    );
    let input = input?;
    let managed = match input.session {
        Session::Unverified => Err(anyhow::anyhow!(
            "managed runtime state could not be verified"
        )),
        session => Ok(session.pid()),
    };
    let ownership = RuntimeOwnership::classify(service, managed);
    let mut report = Report::default();
    report_ownership(&mut report, ownership);
    let external_only = matches!(ownership, RuntimeOwnership::ExternalService { .. })
        || matches!(
            ownership,
            RuntimeOwnership::Conflict {
                managed_pid: None,
                ..
            }
        );
    #[cfg(target_os = "linux")]
    let probe = linux::Linux;
    #[cfg(not(target_os = "linux"))]
    let probe = Unsupported;
    if external_only {
        report.add(
            Status::Unknown,
            "Configuration",
            "External service configuration is outside this boxtui data directory",
            Some("Inspect the unit with systemctl cat boxtui-core.service."),
        );
        let system = probe.system(None, false, &mut report).await;
        report_proxy_env(&system, &mut report);
        return Ok(report);
    }
    let version = match crate::core::executable_version(input.binary.as_deref()).await {
        Ok(version) => {
            let version = config::KernelVersion::parse(&version);
            report.add(
                Status::Ok,
                "Executable",
                version.map_or_else(
                    || "sing-box is available".into(),
                    |version| version.to_string(),
                ),
                None,
            );
            version
        }
        Err(_) => {
            report.add(Status::Warning, "Executable", "sing-box version unavailable", Some("Select a sing-box binary with --sing-box PATH or download one from the Dashboard."));
            None
        }
    };
    let network = match input.config {
        Ok(Some(value)) => {
            report.add(Status::Ok, "Configuration", "Loaded for inspection", None);
            if let Some(version) = version {
                for warning in config::migration_warnings(&serde_json::to_vec(&value)?, version) {
                    report.add(Status::Warning, "Migration", warning, None);
                }
            }
            NetworkConfig::from_json(&value)
        }
        Ok(None) => {
            report.add(Status::Unknown, "Configuration", "No configuration has been written or selected", Some("Open boxtui to create a default profile or select a config with --config PATH."));
            NetworkConfig::default()
        }
        Err(_) => {
            report.add(Status::Error, "Configuration", "Configuration could not be read or parsed", Some("Check the settings and selected JSON/JSONC file, then run sing-box check -c PATH."));
            NetworkConfig::default()
        }
    };
    evaluate(&probe, input.session, &network, &mut report).await;
    Ok(report)
}

fn report_ownership(report: &mut Report, ownership: RuntimeOwnership) {
    let service_label = |pid| match pid {
        Some(pid) => format!("{EXTERNAL_UNIT} · PID {pid}"),
        None => EXTERNAL_UNIT.to_owned(),
    };
    match ownership {
        RuntimeOwnership::Managed { pid } => report.add(
            Status::Ok,
            "Core",
            format!("Managed sing-box · PID {pid}"),
            None,
        ),
        RuntimeOwnership::Stopped => report.add(
            Status::Warning,
            "Core",
            "No managed sing-box is running for this data directory",
            Some("Open boxtui and start the core with s."),
        ),
        RuntimeOwnership::Unknown => report.add(
            Status::Unknown,
            "Core",
            "Runtime ownership unknown · lifecycle controls unavailable",
            Some("Verify the boxtui user and data directory and check systemctl status boxtui-core.service."),
        ),
        RuntimeOwnership::ExternalService { main_pid } => report.add(
            Status::Ok,
            "Core",
            format!("External Service · {} · F4 service controls (root or polkit)", service_label(main_pid)),
            Some("Use systemctl status boxtui-core.service or journalctl -u boxtui-core.service. Stop the service with sudo systemctl stop boxtui-core.service."),
        ),
        RuntimeOwnership::Conflict { managed_pid, service_pid } => {
            let managed = match managed_pid {
                Some(pid) => format!("managed PID {pid}"),
                None => "unverified managed runtime".to_owned(),
            };
            report.add(
                Status::Warning,
                "Core",
                format!("Runtime ownership conflict · {managed} and {} · lifecycle controls unavailable", service_label(service_pid)),
                Some("Inspect the systemd service with systemctl status boxtui-core.service and verify the managed runtime separately."),
            );
        }
    }
}

fn read_input(settings: &Settings) -> DiagnosticInput {
    #[cfg(target_os = "linux")]
    match crate::core::diagnostic_session(&settings.runtime_dir) {
        Ok(Some((pid, executable, config))) => {
            return DiagnosticInput {
                session: Session::Running(pid),
                binary: Some(executable),
                config: read_config(&config).map(Some),
            };
        }
        Err(_) => {
            return DiagnosticInput {
                session: Session::Unverified,
                binary: settings.sing_box.clone(),
                config: read_selected(settings),
            };
        }
        Ok(None) => {}
    }
    DiagnosticInput {
        session: Session::Stopped,
        binary: settings.sing_box.clone(),
        config: read_selected(settings),
    }
}

fn read_selected(settings: &Settings) -> Result<Option<Value>> {
    if !settings.explicit_config {
        let library = Library::new(&settings.data_dir);
        if let Some(name) = library.active()? {
            let entry = library.list()?.into_iter().find(|entry| entry.name == name);
            if let Some(entry) = entry {
                let store = Store::load(&settings.data_dir.join("subscriptions.json"))?;
                let rendered = library.render(&entry, &settings.preferences, &store)?;
                return config::parse_native_json(&rendered.bytes).map(Some);
            }
            anyhow::bail!("Active profile is missing");
        }
    }
    if settings.explicit_config || settings.config_path.try_exists()? {
        return read_config(&settings.config_path).map(Some);
    }
    Ok(None)
}

fn read_config(path: &Path) -> Result<Value> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "Expected a regular config file").into(),
        );
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Config exceeds inspection limit"
    );
    config::parse_native_json(&bytes)
}

async fn evaluate(
    probe: &impl Probe,
    session: Session,
    config: &NetworkConfig,
    report: &mut Report,
) {
    let auto_redirect = config.tun.iter().any(|tun| tun.auto_redirect);
    let system = probe.system(session.pid(), auto_redirect, report).await;
    report_tun(session, config, &system, report);
    for address in &config.mixed {
        report_port("Mixed port", *address, true, session, &system, report);
    }
    report_api(probe, session, config, &system, report).await;
    report_proxy_env(&system, report);
}

fn report_proxy_env(system: &System, report: &mut Report) {
    if system.proxy_env {
        report.add(
            Status::Warning,
            "Proxy variables",
            "External commands may proxy loopback traffic. boxtui uses direct Clash API requests.",
            Some(
                "For curl diagnostics, run curl --noproxy '*' http://127.0.0.1:<api-port>/version.",
            ),
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn check_tun_candidate(bytes: &[u8]) -> Result<()> {
    let config = NetworkConfig::from_json(&crate::config::parse_native_json(bytes)?);
    anyhow::ensure!(
        !config.tun.is_empty() && !config.invalid_tun_address,
        "Missing TUN or invalid TUN CIDR · check F2 Doctor"
    );
    let interfaces = linux::interfaces()?;
    for prefix in config.tun.iter().flat_map(|t| &t.prefixes) {
        anyhow::ensure!(
            !interfaces.iter().any(|iface| prefix.overlaps(iface.prefix)),
            "TUN address overlaps a local interface · choose another subnet"
        );
    }
    Ok(())
}

fn report_tun(session: Session, config: &NetworkConfig, system: &System, report: &mut Report) {
    if config.tun.is_empty() {
        return;
    }
    if config.invalid_tun_address {
        report.add(
            Status::Error,
            "TUN CIDR",
            "Invalid TUN address or prefix",
            Some("Use CIDR notation in each tun.address entry."),
        );
    }
    let Some(interfaces) = system.interfaces.as_deref() else {
        report.add(
            Status::Unknown,
            "TUN CIDR",
            "Interface addresses unavailable",
            Some("Inspect with ip -br address in the core network namespace."),
        );
        if config
            .tun
            .iter()
            .any(|tun| tun.prefixes.iter().any(|prefix| prefix.address.is_ipv6()))
            && system.boot_ipv6_disabled
        {
            report.add(
                Status::Warning,
                "IPv6",
                "IPv6 disabled by ipv6.disable=1",
                Some("Use only IPv4 addresses for the TUN inbound."),
            );
        }
        return;
    };
    let mut overlaps = 0;
    let mut disabled = false;
    for tun in &config.tun {
        if tun.prefixes.iter().any(|prefix| prefix.address.is_ipv6()) {
            let interface_disabled = interfaces
                .iter()
                .find(|iface| matches_tun(session, tun, iface))
                .and_then(|iface| iface.ipv6_disabled);
            disabled |= system.boot_ipv6_disabled
                || interface_disabled.or(system.default_ipv6_disabled) == Some(true);
        }
        for prefix in &tun.prefixes {
            overlaps += interfaces
                .iter()
                .filter(|iface| !matches_tun(session, tun, iface) && prefix.overlaps(iface.prefix))
                .count();
        }
    }
    if disabled {
        report.add(Status::Warning, "IPv6", "TUN has IPv6 addresses while IPv6 is disabled", Some("Remove IPv6 addresses from the TUN inbound or enable IPv6 in the core network namespace."));
    }
    if overlaps != 0 {
        let fallback: Prefix = "198.18.0.1/30".parse().expect("valid diagnostic prefix");
        let free = interfaces
            .iter()
            .all(|iface| !fallback.overlaps(iface.prefix));
        report.add(
            Status::Error,
            "TUN CIDR",
            format!("{overlaps} overlaps with interface prefixes"),
            Some(if free { "Try 198.18.0.1/30, which has no overlap with the observed interfaces. Check routes with ip route." } else { "Choose a free subnet after inspecting ip -br address and ip route." }),
        );
    } else if !config.invalid_tun_address {
        report.add(
            Status::Ok,
            "TUN CIDR",
            "No overlap with the observed interface prefixes",
            None,
        );
    }
}

fn matches_tun(session: Session, tun: &Tun, interface: &NetworkInterface) -> bool {
    session.pid().is_some()
        && interface.tun
        && tun.interface.as_deref().map_or_else(
            || tun.prefixes.contains(&interface.prefix),
            |name| name == interface.name,
        )
}

fn matches_listener(address: SocketAddr, bind: SocketAddr, wildcard: bool) -> bool {
    let ip = |value: IpAddr| match value {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or(value, IpAddr::V4),
        _ => value,
    };
    let target = ip(address.ip());
    let listener = ip(bind.ip());
    address.port() == bind.port()
        && (target == listener
            || (target.is_ipv4() == listener.is_ipv4()
                && (listener.is_unspecified() || (wildcard && target.is_unspecified()))))
}

fn owner(
    listeners: Option<&[Listener]>,
    address: SocketAddr,
    wildcard: bool,
) -> Option<Option<bool>> {
    let listeners = listeners?;
    listeners
        .iter()
        .filter(|listener| matches_listener(address, listener.address, wildcard))
        .map(|listener| listener.managed)
        .max_by_key(|managed| match managed {
            Some(true) => 2,
            Some(false) => 1,
            None => 0,
        })
}

fn report_port(
    label: &'static str,
    address: SocketAddr,
    wildcard: bool,
    session: Session,
    system: &System,
    report: &mut Report,
) {
    let port = address.port();
    let listeners = system.listeners.as_deref();
    match owner(listeners, address, wildcard) {
        Some(Some(true)) => report.add(
            Status::Ok,
            label,
            format!("{port} belongs to managed sing-box"),
            None,
        ),
        Some(Some(false)) if matches!(session, Session::Unverified) => report.add(
            Status::Unknown,
            label,
            format!("{port} is listening, but core identity is unverified"),
            None,
        ),
        Some(Some(false)) => report.add(
            Status::Warning,
            label,
            format!("{port} is occupied outside this boxtui session"),
            Some("Identify the listener with ss -lntp."),
        ),
        Some(None) => report.add(
            Status::Unknown,
            label,
            format!("{port} is occupied, ownership unavailable"),
            Some("Inspect the owner using sudo ss -lntp."),
        ),
        None if listeners.is_none() => report.add(
            Status::Unknown,
            label,
            format!("{port} could not be inspected"),
            Some("Run ss -lntp in the core network namespace."),
        ),
        None if session.pid().is_some() => report.add(
            Status::Error,
            label,
            format!("No listener at expected port {port}"),
            Some("Compare the running core config with ss -lntp."),
        ),
        None => report.add(Status::Ok, label, format!("{port} is free"), None),
    }
}

async fn report_api(
    probe: &impl Probe,
    session: Session,
    config: &NetworkConfig,
    system: &System,
    report: &mut Report,
) {
    let controller = match &config.controller {
        Some(Ok(controller)) => controller,
        Some(Err(_)) => {
            report.add(
                Status::Warning,
                "Clash API",
                "Controller address is invalid or cannot be verified locally",
                Some("Set external_controller to a local IP address and port or localhost:PORT."),
            );
            return;
        }
        None => {
            report.add(
                Status::Unknown,
                "Clash API",
                "No controller is configured for the inspected config",
                None,
            );
            return;
        }
    };
    let listeners = system.listeners.as_deref();
    let verified = controller.addresses.iter().copied().find(|&address| {
        listeners.is_some_and(|listeners| {
            let mut matching = listeners
                .iter()
                .filter(|listener| matches_listener(address, listener.address, false));
            matching
                .next()
                .is_some_and(|listener| listener.managed == Some(true))
                && matching.all(|listener| listener.managed == Some(true))
        }) && (address.ip().is_loopback()
            || system.interfaces.as_ref().is_some_and(|interfaces| {
                interfaces
                    .iter()
                    .any(|iface| iface.prefix.address == address.ip())
            }))
    });
    let Some(verified) = verified else {
        let expected = controller
            .addresses
            .iter()
            .find(|&&address| owner(listeners, address, false).is_some())
            .unwrap_or(&controller.addresses[0]);
        report_port("Clash API port", *expected, false, session, system, report);
        let cause = match session {
            Session::Stopped => "No managed kernel is running",
            Session::Unverified => "The core identity could not be verified",
            Session::Running(_) if listeners.is_none() => "Listener inspection unavailable",
            Session::Running(_) => {
                "Expected namespace, bind address, port or listener owner does not match the configured controller"
            }
        };
        report.add(
            Status::Warning,
            "Clash API",
            cause,
            Some("Compare the core status and external_controller with ss -lntp."),
        );
        return;
    };
    let (status, detail, hint) = match probe.api(verified, &controller.secret).await {
        ApiHealth::Online => (Status::Ok, "Authenticated /version request succeeded", None),
        ApiHealth::Refused => (
            Status::Error,
            "The listener closed or refused the connection",
            Some("Recheck the core status and ss -lntp."),
        ),
        ApiHealth::Timeout => (
            Status::Error,
            "The controller did not reply before timeout",
            Some("Inspect the core logs, local firewall rules and controller address."),
        ),
        ApiHealth::Authentication => (
            Status::Error,
            "The controller rejected authentication",
            Some("Compare the API secret in the running and selected configs."),
        ),
        ApiHealth::Unexpected => (
            Status::Warning,
            "The listener did not return a compatible /version response",
            Some("Check the controller configuration and sing-box build features."),
        ),
    };
    report.add(
        status,
        "Clash API",
        format!("{} · {detail}", verified.port()),
        hint,
    );
}

fn proxy_env() -> bool {
    [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

#[cfg(not(target_os = "linux"))]
struct Unsupported;

#[cfg(not(target_os = "linux"))]
impl Probe for Unsupported {
    async fn system(&self, _: Option<u32>, _: bool, report: &mut Report) -> System {
        report.add(
            Status::Unknown,
            "Environment",
            "Host network diagnostics require Linux",
            None,
        );
        System {
            proxy_env: proxy_env(),
            ..System::default()
        }
    }

    async fn api(&self, address: SocketAddr, secret: &str) -> ApiHealth {
        probe::api(address, secret).await
    }
}
