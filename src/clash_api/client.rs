use std::{net::IpAddr, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{
    Method, Response, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as SocketError, Message, client::IntoClientRequest, protocol::WebSocketConfig,
    },
};
use url::{Host, Url};

use super::model::{
    ConfigResponse, DelayResponse, Group, Mode, ProxiesResponse, Rule, RulesResponse,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DELAY_TIMEOUT_MS: u64 = 5000;
const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub struct Endpoint {
    base: Url,
    auth: Option<HeaderValue>,
}

impl Endpoint {
    pub fn from_config(config: &Value) -> Result<Option<Self>> {
        let Some(api) = config.pointer("/experimental/clash_api") else {
            return Ok(None);
        };
        let Some(address) = api.get("external_controller") else {
            return Ok(None);
        };
        let address = address
            .as_str()
            .context("controller address must be a string")?;
        if address.is_empty() {
            return Ok(None);
        }
        let secret = api
            .get("secret")
            .map(|value| value.as_str().context("controller secret must be a string"))
            .transpose()?
            .unwrap_or_default();
        Ok(Some(Self::new(address, secret)?))
    }

    fn new(address: &str, secret: &str) -> Result<Self> {
        let (host, port) = address
            .rsplit_once(':')
            .context("controller address requires a port")?;
        let port = port.parse::<u16>().context("invalid controller port")?;
        ensure!(port != 0, "controller port must be nonzero");

        let host = if host.is_empty() { "127.0.0.1" } else { host };
        let mut base = Url::parse(&format!("http://{host}:{port}/"))
            .map_err(|_| anyhow::anyhow!("invalid controller address"))?;
        ensure!(
            base.username().is_empty()
                && base.password().is_none()
                && base.path() == "/"
                && base.query().is_none()
                && base.fragment().is_none()
                && base.port_or_known_default() == Some(port),
            "invalid controller address",
        );
        match base.host() {
            Some(Host::Ipv4(ip)) if ip.is_unspecified() => {
                base.set_ip_host(IpAddr::from([127, 0, 0, 1]))
                    .expect("HTTP controller host");
            }
            Some(Host::Ipv6(ip)) if ip.is_unspecified() => {
                base.set_ip_host(IpAddr::from(std::net::Ipv6Addr::LOCALHOST))
                    .expect("HTTP controller host");
            }
            _ => {}
        }

        let auth = if secret.is_empty() {
            None
        } else {
            let mut value = HeaderValue::from_str(&format!("Bearer {secret}"))
                .context("invalid controller secret")?;
            value.set_sensitive(true);
            Some(value)
        };
        Ok(Self { base, auth })
    }

    fn url(&self, segments: &[&str]) -> Result<Url> {
        ensure!(
            segments
                .iter()
                .all(|segment| !matches!(*segment, "" | "." | "..")),
            "invalid controller path segment"
        );
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP controller URL")
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }
}

#[derive(Clone)]
pub(super) struct Client {
    http: reqwest::Client,
    endpoint: Endpoint,
}

impl Client {
    pub(super) fn new(endpoint: Endpoint) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("initializing controller HTTP client")?;
        Ok(Self { http, endpoint })
    }

    pub(super) async fn groups(&self) -> Result<Vec<Group>> {
        let url = self.endpoint.url(&["proxies"])?;
        let data: ProxiesResponse = self.json_get(url, "reading proxy groups").await?;
        Ok(data.into_groups())
    }

    pub(super) async fn mode(&self) -> Result<Option<Mode>> {
        let url = self.endpoint.url(&["configs"])?;
        let data: ConfigResponse = self.json_get(url, "reading proxy mode").await?;
        Ok(data.mode.parse().ok())
    }

    pub(super) async fn rules(&self) -> Result<Vec<Rule>> {
        let url = self.endpoint.url(&["rules"])?;
        let data: RulesResponse = self.json_get(url, "reading routing rules").await?;
        Ok(data.rules)
    }

    pub(super) async fn select(&self, group: &str, node: &str) -> Result<()> {
        let url = self.endpoint.url(&["proxies", group])?;
        self.request(
            Method::PUT,
            url,
            "selecting outbound",
            Some(&json!({ "name": node })),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn set_mode(&self, mode: Mode) -> Result<Mode> {
        let url = self.endpoint.url(&["configs"])?;
        self.request(
            Method::PATCH,
            url,
            "setting proxy mode",
            Some(&json!({ "mode": mode.as_str() })),
        )
        .await?;
        let actual = self
            .mode()
            .await?
            .context("controller returned an unknown proxy mode")?;
        ensure!(
            actual == mode,
            "controller did not apply the requested proxy mode"
        );
        Ok(actual)
    }

    pub(super) async fn disconnect(&self, id: Option<&str>) -> Result<()> {
        let mut path = vec!["connections"];
        path.extend(id);
        let url = self.endpoint.url(&path)?;
        self.request(Method::DELETE, url, "closing connections", None)
            .await?;
        Ok(())
    }

    pub(super) async fn delay(&self, name: &str, destination: &str) -> Result<u64> {
        let mut url = self.endpoint.url(&["proxies", name, "delay"])?;
        url.query_pairs_mut()
            .append_pair("url", destination)
            .append_pair("timeout", &DELAY_TIMEOUT_MS.to_string());
        let data: DelayResponse = self.json_get(url, "testing outbound delay").await?;
        Ok(data.delay)
    }

    async fn json_get<T: DeserializeOwned>(&self, url: Url, action: &'static str) -> Result<T> {
        let mut response = self.request(Method::GET, url, action, None).await?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| error.without_url())
            .context(action)?
        {
            ensure!(
                bytes.len() + chunk.len() <= MAX_PAYLOAD_BYTES,
                "{action}: response too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("{action}: invalid controller response"))
    }

    async fn request(
        &self,
        method: Method,
        url: Url,
        action: &'static str,
        body: Option<&Value>,
    ) -> Result<Response> {
        let mut request = self.http.request(method, url);
        if let Some(auth) = self.endpoint.auth.clone() {
            request = request.header(AUTHORIZATION, auth);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| error.without_url())
            .context(action)?;
        if !response.status().is_success() {
            bail!("{action}: HTTP {}", response.status());
        }
        Ok(response)
    }

    pub(super) async fn watch<T: DeserializeOwned, E>(
        &self,
        resource: &str,
        query: &[(&str, &str)],
        optional: bool,
        idle: Option<Duration>,
        emit: impl Fn(T) -> E,
        events: &tokio::sync::mpsc::Sender<E>,
    ) {
        let Ok(mut url) = self.endpoint.url(&[resource]) else {
            return;
        };
        url.set_scheme("ws").expect("controller URL uses HTTP");
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut retry = Duration::from_millis(300);
        let max_retry = Duration::from_secs(8);
        loop {
            let Ok(mut request) = url.as_str().into_client_request() else {
                return;
            };
            if let Some(auth) = self.endpoint.auth.clone() {
                request.headers_mut().insert(AUTHORIZATION, auth);
            }
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_PAYLOAD_BYTES))
                .max_frame_size(Some(MAX_PAYLOAD_BYTES));
            let connected = time::timeout(
                REQUEST_TIMEOUT,
                connect_async_with_config(request, Some(config), false),
            )
            .await;
            match connected {
                Ok(Ok((mut stream, _))) => {
                    while let Some(Ok(message)) = match idle {
                        Some(timeout) => time::timeout(timeout, stream.next()).await.ok().flatten(),
                        None => stream.next().await,
                    } {
                        let data = match message {
                            Message::Text(text) => serde_json::from_slice(text.as_bytes()),
                            Message::Binary(bytes) => serde_json::from_slice(&bytes),
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        if let Ok(data) = data {
                            retry = Duration::from_millis(300);
                            if events.send(emit(data)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Ok(Err(SocketError::Http(response)))
                    if optional
                        && matches!(
                            response.status(),
                            StatusCode::NOT_FOUND
                                | StatusCode::METHOD_NOT_ALLOWED
                                | StatusCode::NOT_IMPLEMENTED
                        ) =>
                {
                    return;
                }
                _ => {}
            }
            tokio::select! {
                _ = time::sleep(retry) => {}
                _ = events.closed() => return,
            }
            retry = retry.saturating_mul(2).min(max_retry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_bind_addresses_normalize_to_loopback_and_keep_secrets_out_of_urls() {
        let endpoint = Endpoint::from_config(&json!({
            "experimental": { "clash_api": { "external_controller": "0.0.0.0:9090", "secret": "secret" } }
        })).unwrap().unwrap();
        let route = endpoint.url(&["proxies", "办公 / 100%?", "delay"]).unwrap();
        assert_eq!(
            route.as_str(),
            "http://127.0.0.1:9090/proxies/%E5%8A%9E%E5%85%AC%20%2F%20100%25%3F/delay"
        );
        assert!(endpoint.auth.as_ref().unwrap().is_sensitive());
        assert_eq!(
            Endpoint::new("[::]:9091", "").unwrap().base.as_str(),
            "http://[::1]:9091/"
        );
        assert!(Endpoint::from_config(&json!({})).unwrap().is_none());
    }

    #[test]
    fn invalid_authorities_and_secrets_are_rejected() {
        for address in [
            "127.0.0.1",
            "localhost:0",
            "user@localhost:9900",
            "localhost/evil:80",
        ] {
            assert!(Endpoint::new(address, "").is_err(), "{address}");
        }
        assert!(Endpoint::new("localhost:9090", "one\ntwo").is_err());
        assert!(
            Endpoint::new("localhost:9090", "")
                .unwrap()
                .url(&["proxies", ".."])
                .is_err()
        );
    }
}
