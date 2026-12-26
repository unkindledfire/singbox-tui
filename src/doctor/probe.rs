use std::net::SocketAddr;

use super::{network::Prefix, report::Report};

pub(super) struct NetworkInterface {
    pub name: String,
    pub prefix: Prefix,
    pub tun: bool,
    pub ipv6_disabled: Option<bool>,
}

pub(super) struct Listener {
    pub address: SocketAddr,
    pub managed: Option<bool>,
}

#[derive(Default)]
pub(super) struct System {
    pub listeners: Option<Vec<Listener>>,
    pub interfaces: Option<Vec<NetworkInterface>>,
    pub boot_ipv6_disabled: bool,
    pub default_ipv6_disabled: Option<bool>,
    pub proxy_env: bool,
}

#[derive(PartialEq, Eq)]
pub(super) enum ApiHealth {
    Online,
    Refused,
    Timeout,
    Authentication,
    Unexpected,
}

pub(super) trait Probe {
    async fn system(&self, pid: Option<u32>, auto_redirect: bool, report: &mut Report) -> System;

    async fn api(&self, address: SocketAddr, secret: &str) -> ApiHealth;
}

pub(super) async fn api(address: SocketAddr, secret: &str) -> ApiHealth {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(2))
        .build();
    let Ok(client) = client else {
        return ApiHealth::Unexpected;
    };
    let mut request = client.get(format!("http://{address}/version"));
    if !secret.is_empty() {
        request = request.bearer_auth(secret);
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => return ApiHealth::Timeout,
        Err(error) if error.is_connect() => return ApiHealth::Refused,
        Err(_) => return ApiHealth::Unexpected,
    };
    match response.status().as_u16() {
        401 | 403 => ApiHealth::Authentication,
        200 => {
            // Validate the shape while limiting exposure to oversized responses.
            let mut response = response;
            let mut bytes = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) if bytes.len() + chunk.len() <= 16 * 1024 => {
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(error) if error.is_timeout() => return ApiHealth::Timeout,
                    _ => return ApiHealth::Unexpected,
                }
            }
            if serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|value| {
                value["version"]
                    .as_str()
                    .is_some_and(|version| !version.is_empty())
            }) {
                ApiHealth::Online
            } else {
                ApiHealth::Unexpected
            }
        }
        _ => ApiHealth::Unexpected,
    }
}
