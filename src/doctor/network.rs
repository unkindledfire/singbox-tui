use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Prefix {
    pub address: IpAddr,
    pub length: u32,
}

impl FromStr for Prefix {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let (address, length) = value.split_once('/').context("Expected an IP prefix")?;
        let address = address.parse::<IpAddr>()?;
        let length = length.parse()?;
        ensure!(
            length <= if address.is_ipv4() { 32 } else { 128 },
            "Invalid prefix length"
        );
        Ok(Self { address, length })
    }
}

impl Prefix {
    pub(super) fn overlaps(self, other: Self) -> bool {
        let length = self.length.min(other.length);
        match (self.address, other.address) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                length == 0 || (u32::from(a) ^ u32::from(b)) >> (32 - length) == 0
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                length == 0 || (u128::from(a) ^ u128::from(b)) >> (128 - length) == 0
            }
            _ => false,
        }
    }
}

pub(super) struct Tun {
    pub interface: Option<String>,
    pub prefixes: Vec<Prefix>,
    pub auto_redirect: bool,
}

pub(super) struct Controller {
    pub addresses: Vec<SocketAddr>,
    pub secret: String,
}

impl Controller {
    fn parse(address: &str, secret: &str) -> Result<Self> {
        let addresses = if let Some(port) = address.strip_prefix("localhost:") {
            let port = port.parse()?;
            vec![
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ]
        } else {
            let mut address: SocketAddr = match address.strip_prefix(':') {
                Some(port) => SocketAddr::from((Ipv4Addr::LOCALHOST, port.parse()?)),
                None => address.parse()?,
            };
            address.set_ip(match address.ip() {
                IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
                ip => ip,
            });
            vec![address]
        };
        ensure!(addresses[0].port() > 0, "Invalid Clash API port");
        Ok(Self {
            addresses,
            secret: secret.into(),
        })
    }
}

#[derive(Default)]
pub(super) struct NetworkConfig {
    pub tun: Vec<Tun>,
    pub mixed: Vec<SocketAddr>,
    pub controller: Option<Result<Controller>>,
    pub invalid_tun_address: bool,
}

impl NetworkConfig {
    pub(super) fn from_json(value: &Value) -> Self {
        let mut config = Self::default();
        for inbound in value["inbounds"].as_array().into_iter().flatten() {
            match inbound["type"].as_str() {
                Some("tun") => {
                    let mut prefixes = Vec::new();
                    let field = &inbound["address"];
                    let addresses = match field {
                        Value::Array(values) => values.as_slice(),
                        Value::String(_) => std::slice::from_ref(field),
                        Value::Null => &[],
                        _ => {
                            config.invalid_tun_address = true;
                            &[]
                        }
                    };
                    for address in addresses {
                        match address.as_str().and_then(|value| value.parse().ok()) {
                            Some(prefix) => prefixes.push(prefix),
                            None => config.invalid_tun_address = true,
                        }
                    }
                    config.tun.push(Tun {
                        interface: inbound["interface_name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned),
                        prefixes,
                        auto_redirect: inbound["auto_redirect"].as_bool() == Some(true),
                    });
                }
                Some("mixed") => {
                    if let Some(port) = inbound["listen_port"]
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .filter(|&p| p != 0)
                    {
                        let address = inbound["listen"]
                            .as_str()
                            .and_then(|address| address.parse().ok())
                            .unwrap_or(Ipv6Addr::UNSPECIFIED.into());
                        config.mixed.push(SocketAddr::new(address, port));
                    }
                }
                _ => {}
            }
        }

        let api = value.pointer("/experimental/clash_api");
        if let Some(api) = api
            && let Some(address) = api.get("external_controller")
            && address.as_str() != Some("")
        {
            config.controller = Some(
                address
                    .as_str()
                    .context("Controller must be an address and port")
                    .and_then(|address| {
                        let secret = api
                            .get("secret")
                            .map_or(Some(""), Value::as_str)
                            .context("Invalid controller secret")?;
                        Controller::parse(address, secret)
                    }),
            );
        }
        config
    }
}
