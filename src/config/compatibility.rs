#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct KernelVersion(u16, u16, u16);

impl KernelVersion {
    pub fn parse(value: &str) -> Option<Self> {
        let value = value
            .trim()
            .strip_prefix("sing-box version ")
            .unwrap_or(value.trim());
        let value = value.strip_prefix('v').unwrap_or(value);
        let numeric = value.split(['-', '+']).next()?;
        let mut components = numeric.split('.');
        let version = Self(
            components.next()?.parse().ok()?,
            components.next()?.parse().ok()?,
            components.next()?.parse().ok()?,
        );
        components.next().is_none().then_some(version)
    }

    pub fn supports_explicit_tun_stack(self) -> bool {
        self < Self(1, 15, 0)
    }
}

impl std::fmt::Display for KernelVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.0, self.1, self.2)
    }
}

pub fn migration_warnings(bytes: &[u8], version: KernelVersion) -> Vec<String> {
    let Ok(config) = super::parse_native_json(bytes) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    let mut warn =
        |path: String, deprecated: KernelVersion, removed: KernelVersion, action: &str| {
            if version >= deprecated {
                let status = if version >= removed {
                    "Removed"
                } else {
                    "Deprecated"
                };
                warnings.push(format!("{status} at {path} · {action}"));
            }
        };
    if config
        .pointer("/experimental/cache_file/store_rdrc")
        .is_some()
    {
        warn(
            "/experimental/cache_file/store_rdrc".into(),
            KernelVersion(1, 14, 0),
            KernelVersion(1, 16, 0),
            "Remove this field. Use store_dns only if you want to cache full DNS responses.",
        );
    }
    for (index, inbound) in config["inbounds"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if inbound["type"] == "tun" {
            for (old, current) in [
                ("inet4_address", "address"),
                ("inet6_address", "address"),
                ("inet4_route_address", "route_address"),
                ("inet6_route_address", "route_address"),
                ("inet4_route_exclude_address", "route_exclude_address"),
                ("inet6_route_exclude_address", "route_exclude_address"),
            ] {
                if inbound.get(old).is_some() {
                    warn(
                        format!("/inbounds/{index}/{old}"),
                        KernelVersion(1, 10, 0),
                        KernelVersion(1, 12, 0),
                        &format!("Use {current}."),
                    );
                }
            }
            if inbound.get("stack").is_some() && !version.supports_explicit_tun_stack() {
                warn(
                    format!("/inbounds/{index}/stack"),
                    KernelVersion(1, 15, 0),
                    KernelVersion(1, 17, 0),
                    "Remove stack to use the kernel default.",
                );
            }
        }
        for key in [
            "sniff",
            "sniff_override_destination",
            "sniff_timeout",
            "domain_strategy",
            "udp_disable_domain_unmapping",
        ] {
            if inbound.get(key).is_some() {
                warn(
                    format!("/inbounds/{index}/{key}"),
                    KernelVersion(1, 11, 0),
                    KernelVersion(1, 13, 0),
                    "Review the migration guide for route actions and DNS resolution.",
                );
            }
        }
    }
    for (index, outbound) in config["outbounds"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if matches!(outbound["type"].as_str(), Some("block" | "dns")) {
            warn(
                format!("/outbounds/{index}/type"),
                KernelVersion(1, 11, 0),
                KernelVersion(1, 13, 0),
                "Use the reject or hijack-dns route action.",
            );
        }
    }
    for (index, server) in config["dns"]["servers"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        if server.is_object() && server.get("type").is_none() && server.get("address").is_some() {
            warn(
                format!("/dns/servers/{index}"),
                KernelVersion(1, 12, 0),
                KernelVersion(1, 14, 0),
                "Use a typed DNS server.",
            );
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_versions_and_checks_tun_stack_boundary() {
        let version = KernelVersion::parse("sing-box version 1.14.10").unwrap();
        assert!(version.supports_explicit_tun_stack());
        assert_eq!(version.to_string(), "1.14.10");
        assert!(
            !KernelVersion::parse("v1.15.0-alpha.7")
                .unwrap()
                .supports_explicit_tun_stack()
        );
        assert!(KernelVersion::parse("unrelated 1.14.10").is_none());
    }

    #[test]
    fn emits_versioned_paths_without_values() {
        let bytes = br#"{
            // Accepted by sing-box JSONC.
            "experimental":{"cache_file":{"store_rdrc":true}},
            "inbounds":[{"type":"tun","inet4_address":["198.18.0.1/30"],"stack":"gvisor","sniff":true}],
            "outbounds":[{"type":"block","tag":"private-name"}],
            "dns":{"servers":[{"address":"https://private.invalid/key"},{"type":"https","server":"1.1.1.1"}]}
        }"#;
        let warnings = migration_warnings(bytes, KernelVersion::parse("1.14.10").unwrap());
        assert!(warnings.iter().any(|warning| {
            warning.starts_with("Deprecated at /experimental/cache_file/store_rdrc")
        }));
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("Removed at /inbounds/0/inet4_address"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("Removed at /outbounds/0/type"))
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("Removed at /dns/servers/0"))
        );
        assert!(warnings.iter().all(|warning| !warning.contains("private")
            && !warning.contains("/stack")
            && !warning.contains("/servers/1")));
        let warnings = migration_warnings(bytes, KernelVersion::parse("1.17.0").unwrap());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("Removed at /inbounds/0/stack"))
        );
    }
}
