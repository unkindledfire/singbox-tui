use std::{fmt, net::IpAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use reqwest::{
    Method, Response, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
    redirect::Policy,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time,
};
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
use super::{Event, FEED_COUNT, FIRST_RETRY, Feed, Health, MAX_RETRY};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const DELAY_TIMEOUT_MS: u64 = 5000;
const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOG_MESSAGE_BYTES: usize = 32 * 1024;
const MAX_LOG_EVENTS_PER_SECOND: usize = 64;

#[derive(Debug)]
struct HttpStatus(StatusCode);

impl fmt::Display for HttpStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatus {}

fn authorization_status(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

pub(super) fn failure_health(error: &anyhow::Error) -> Health {
    if error
        .downcast_ref::<HttpStatus>()
        .is_some_and(|status| authorization_status(status.0))
    {
        Health::Unauthorized
    } else {
        Health::Reconnecting
    }
}

pub(super) fn is_delay_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HttpStatus>().is_some_and(|status| {
        matches!(
            status.0,
            StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT
        )
    })
}

#[derive(Clone)]
pub struct Endpoint {
    base: Url,
    auth: Option<HeaderValue>,
}

impl Endpoint {
    #[cfg(target_os = "linux")]
    pub(crate) fn local_address(&self) -> Option<std::net::SocketAddr> {
        let ip = match self.base.host()? {
            Host::Ipv4(addr) => IpAddr::V4(addr),
            Host::Ipv6(addr) => IpAddr::V6(addr),
            _ => return None,
        };
        ip.is_loopback().then_some(std::net::SocketAddr::new(
            ip,
            self.base.port_or_known_default()?,
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn traffic(&self) -> Option<super::Traffic> {
        let mut url = self.url(&["traffic"]).ok()?;
        url.set_scheme("ws").ok()?;
        let mut request = url.as_str().into_client_request().ok()?;
        if let Some(auth) = self.auth.clone() {
            request.headers_mut().insert(AUTHORIZATION, auth);
        }
        let config = WebSocketConfig::default()
            .max_message_size(Some(4096))
            .max_frame_size(Some(4096));
        let (mut stream, _) = connect_async_with_config(request, Some(config), false)
            .await
            .ok()?;
        let message = stream.next().await?.ok()?;
        serde_json::from_slice(&message.into_data()).ok()
    }
    pub async fn readiness(&self) -> Result<()> {
        Client::new(self.clone())?.mode().await.map(drop)
    }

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

    fn redact_secret(&self, message: &mut String) {
        if let Some(secret) = self
            .auth
            .as_ref()
            .and_then(|auth| auth.to_str().ok()?.strip_prefix("Bearer "))
            && message.contains(secret)
        {
            *message = message.replace(secret, "…");
        }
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
            return Err(anyhow::Error::new(HttpStatus(response.status())).context(action));
        }
        Ok(response)
    }

    pub(super) async fn watch<T: DeserializeOwned>(
        &self,
        feed: Feed,
        frequency: Duration,
        emit: impl Fn(T) -> Event,
        events: &mpsc::Sender<Event>,
        feeds: &watch::Sender<[Health; FEED_COUNT]>,
    ) {
        let Ok(mut url) = self.endpoint.url(&[feed.path()]) else {
            return;
        };
        url.set_scheme("ws").expect("controller URL uses HTTP");
        let idle = match feed {
            Feed::Connections => {
                url.query_pairs_mut()
                    .append_pair("interval", &frequency.as_millis().to_string());
                Some(frequency.saturating_mul(3).max(Duration::from_secs(10)))
            }
            Feed::Logs => {
                url.query_pairs_mut().append_pair("level", "debug");
                None
            }
            Feed::Traffic | Feed::Memory => {
                Some(frequency.saturating_mul(3).max(Duration::from_secs(10)))
            }
        };
        let mut retry = FIRST_RETRY;
        let mut log_budget = LogBudget::new();
        let mut messages = 0;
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
            let failure = match connected {
                Ok(Ok((mut stream, _))) => {
                    if matches!(feed, Feed::Logs)
                        && events.send(Event::LogHealth(Health::Online)).await.is_err()
                    {
                        return;
                    }
                    if matches!(feed, Feed::Logs | Feed::Memory) {
                        set_feed(feeds, feed, Health::Online);
                    }
                    let since = time::Instant::now();
                    let mut deadline = idle.map(|timeout| since + timeout);
                    while let Some(Ok(message)) = match deadline {
                        Some(deadline) => time::timeout_at(deadline, stream.next())
                            .await
                            .ok()
                            .flatten(),
                        None => stream.next().await,
                    } {
                        messages += 1;
                        if messages == 32 {
                            messages = 0;
                            tokio::task::yield_now().await;
                        }
                        if events.is_closed() {
                            return;
                        }
                        let bytes = match &message {
                            Message::Text(text) => text.as_bytes(),
                            Message::Binary(bytes) => bytes.as_ref(),
                            Message::Close(_) => break,
                            _ => continue,
                        };
                        // Reserve channel space for status and requested operations.
                        // A full log burst must leave room for the feed transition.
                        let reserve = if matches!(feed, Feed::Logs) {
                            (events.max_capacity() / 8).max(2)
                        } else {
                            events.max_capacity() / 8
                        };
                        if matches!(feed, Feed::Logs)
                            && (bytes.len() > MAX_LOG_MESSAGE_BYTES
                                || events.capacity() <= reserve
                                || !log_budget.allow())
                        {
                            log_budget.omit();
                            continue;
                        }
                        if let Ok(data) = serde_json::from_slice(bytes) {
                            deadline = idle.map(|timeout| time::Instant::now() + timeout);
                            retry = FIRST_RETRY;
                            set_feed(feeds, feed, Health::Online);
                            if events.capacity() <= reserve {
                                continue;
                            }
                            let mut event = emit(data);
                            if let Event::Log(log) = &mut event {
                                self.endpoint.redact_secret(&mut log.payload);
                                if log_budget.omitted > 0 && events.capacity() > reserve + 1 {
                                    let omitted = std::mem::take(&mut log_budget.omitted);
                                    let _ = events.try_send(Event::Log(super::Log {
                                        level: "warning".into(),
                                        payload: format!("{omitted} live log messages skipped"),
                                    }));
                                }
                            }
                            let _ = events.try_send(event);
                        }
                    }
                    if since.elapsed() >= Duration::from_secs(2) {
                        retry = FIRST_RETRY;
                    }
                    Health::Reconnecting
                }
                Ok(Err(SocketError::Http(response)))
                    if matches!(feed, Feed::Memory)
                        && matches!(
                            response.status(),
                            StatusCode::NOT_FOUND
                                | StatusCode::METHOD_NOT_ALLOWED
                                | StatusCode::NOT_IMPLEMENTED
                        ) =>
                {
                    return;
                }
                Ok(Err(SocketError::Http(response))) if authorization_status(response.status()) => {
                    Health::Unauthorized
                }
                _ => Health::Reconnecting,
            };
            if matches!(feed, Feed::Logs) && events.send(Event::LogHealth(failure)).await.is_err() {
                return;
            }
            set_feed(feeds, feed, failure);
            tokio::select! {
                _ = time::sleep(retry) => {}
                _ = events.closed() => return,
            }
            retry = retry.saturating_mul(2).min(MAX_RETRY);
        }
    }
}

fn set_feed(feeds: &watch::Sender<[Health; FEED_COUNT]>, feed: Feed, health: Health) {
    feeds.send_if_modified(|current| {
        let state = &mut current[feed as usize];
        let changed = *state != health;
        *state = health;
        changed
    });
}

struct LogBudget {
    window: time::Instant,
    emitted: usize,
    omitted: u64,
}

impl LogBudget {
    fn new() -> Self {
        Self {
            window: time::Instant::now(),
            emitted: 0,
            omitted: 0,
        }
    }

    fn allow(&mut self) -> bool {
        if self.window.elapsed() >= Duration::from_secs(1) {
            self.window = time::Instant::now();
            self.emitted = 0;
        }
        if self.emitted >= MAX_LOG_EVENTS_PER_SECOND {
            return false;
        }
        self.emitted += 1;
        true
    }

    fn omit(&mut self) {
        self.omitted = self.omitted.saturating_add(1);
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
