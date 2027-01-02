mod client;
mod model;

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time,
};
use url::Url;

use self::{client::Client, model::MemoryResponse};
pub use self::{
    client::Endpoint,
    model::{Connection, Connections, Group, Log, Mode, Node, Rule, Traffic},
};

#[derive(Clone)]
pub struct Options {
    pub delay_url: String,
    pub refresh: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            delay_url: "https://www.gstatic.com/generate_204".into(),
            refresh: Duration::from_secs(3),
        }
    }
}

pub enum Command {
    Configure(Options),
    Refresh,
    Select { group: String, node: String },
    Delay { nodes: Vec<String> },
    Mode(Mode),
    Disconnect(Option<String>),
    DisconnectMany(Vec<String>),
}

pub enum Event {
    Reset { controller: bool },
    Health(Health),
    Groups(Vec<Group>),
    Delays(Vec<(String, DelayResult)>),
    DelayProgress(Option<(usize, usize)>),
    DisconnectComplete { closed: usize, failed: usize },
    Mode(Mode),
    Traffic(Traffic),
    Memory(u64),
    Connections(Connections, std::time::Instant),
    LogHealth(Health),
    Log(Log),
    Rules(Vec<Rule>),
    RulesUnavailable,
    Notice(Result<(), String>),
    Busy(Option<&'static str>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DelayResult {
    Measured(u64),
    TimedOut,
    Failed,
}

impl DelayResult {
    pub fn millis(self) -> Option<u64> {
        match self {
            Self::Measured(millis) => Some(millis),
            Self::TimedOut | Self::Failed => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Health {
    #[default]
    Connecting,
    Online,
    Reconnecting,
    Unauthorized,
}

#[derive(Clone, Copy)]
enum Feed {
    Traffic,
    Memory,
    Connections,
    Logs,
}

impl Feed {
    fn path(self) -> &'static str {
        match self {
            Self::Traffic => "traffic",
            Self::Memory => "memory",
            Self::Connections => "connections",
            Self::Logs => "logs",
        }
    }
}

const FEED_COUNT: usize = 4;
const FIRST_RETRY: Duration = Duration::from_millis(300);
const MAX_RETRY: Duration = Duration::from_secs(8);
const MAX_PARALLEL_REQUESTS: usize = 8;
const LATENCY_ACTIVITY: &str = "Testing latency…";
const REFRESH_ACTIVITY: &str = "Refreshing runtime data…";

pub async fn run(
    mut commands: mpsc::Receiver<Command>,
    mut lifecycle: mpsc::Receiver<Option<Endpoint>>,
    events: mpsc::Sender<Event>,
    mut options: Options,
) -> Result<()> {
    let mut current: Option<Endpoint> = None;
    loop {
        let next = if let Some(endpoint) = &current {
            let client = Client::new(endpoint.clone())?;
            tokio::select! {
                biased;
                endpoint = lifecycle.recv() => endpoint,
                next = client_session(&client, &mut commands, &events, &options) => {
                    let Some(next) = next else { return Ok(()) };
                    options = next;
                    continue;
                },
                _ = events.closed() => return Ok(()),
            }
        } else {
            tokio::select! {
                biased;
                endpoint = lifecycle.recv() => endpoint,
                command = commands.recv() => {
                    match command {
                        Some(Command::Configure(next)) => options = next,
                        Some(_) => send(&events, Event::Notice(Err(
                            "Controller is unavailable for this kernel configuration".into()
                        ))).await,
                        None => return Ok(()),
                    }
                    continue;
                }
                _ = events.closed() => return Ok(()),
            }
        };
        let Some(endpoint) = next else {
            return Ok(());
        };
        // All old session futures have been dropped. Results queued before Reset are
        // ordered ahead of it, and no old request can publish afterwards.
        while let Ok(command) = commands.try_recv() {
            if let Command::Configure(next) = command {
                options = next;
            }
        }
        if events
            .send(Event::Reset {
                controller: endpoint.is_some(),
            })
            .await
            .is_err()
        {
            return Ok(());
        }
        current = endpoint;
    }
}

async fn client_session(
    client: &Client,
    commands: &mut mpsc::Receiver<Command>,
    events: &mpsc::Sender<Event>,
    options: &Options,
) -> Option<Options> {
    let frequency = options
        .refresh
        .clamp(Duration::from_millis(250), Duration::from_secs(60));
    let (feeds, feed_health) = watch::channel([Health::Connecting; FEED_COUNT]);
    let streams = async {
        tokio::join!(
            client.watch(Feed::Traffic, frequency, Event::Traffic, events, &feeds),
            client.watch(
                Feed::Memory,
                frequency,
                |sample: MemoryResponse| Event::Memory(sample.inuse),
                events,
                &feeds,
            ),
            client.watch(
                Feed::Connections,
                frequency,
                |sample| Event::Connections(sample, std::time::Instant::now()),
                events,
                &feeds,
            ),
            client.watch(Feed::Logs, frequency, Event::Log, events, &feeds),
        );
    };

    tokio::select! {
        next = api_requests(client, commands, events, options, frequency, feed_health) => next,
        () = streams => None,
    }
}

async fn api_requests(
    client: &Client,
    commands: &mut mpsc::Receiver<Command>,
    events: &mpsc::Sender<Event>,
    options: &Options,
    frequency: Duration,
    mut feeds: watch::Receiver<[Health; FEED_COUNT]>,
) -> Option<Options> {
    let mut next_refresh = time::Instant::now();
    let mut retry = FIRST_RETRY;
    let mut http = Health::Connecting;
    let mut health = Health::Connecting;
    let mut streams_interrupted = false;
    let mut refresh = JoinSet::new();
    let mut discard_refresh = false;
    let mut manual_refresh = false;
    let mut actions = JoinSet::new();
    let mut measurements = JoinSet::new();
    let (progress, mut delay_progress) = watch::channel(None);
    let mut activity = None;
    send(events, Event::Health(health)).await;
    loop {
        tokio::select! {
            _ = feeds.changed() => {}
            _ = time::sleep_until(next_refresh), if refresh.is_empty() && actions.is_empty() => {
                let client = client.clone();
                refresh.spawn(async move { Snapshot::fetch(&client).await });
            }
            result = refresh.join_next(), if !refresh.is_empty() => {
                if std::mem::take(&mut discard_refresh) {
                    continue;
                }
                let result = result.expect("refresh is pending")
                    .context("runtime refresh task failed")
                    .and_then(|result| result);
                let delay = match &result {
                    Ok(_) => {
                        http = Health::Online;
                        retry = FIRST_RETRY;
                        frequency
                    }
                    Err(error) => {
                        http = client::failure_health(error);
                        let delay = retry;
                        retry = retry.saturating_mul(2).min(MAX_RETRY);
                        delay
                    }
                };
                next_refresh = time::Instant::now() + delay;
                let result = match result {
                    Ok(snapshot) => {
                        snapshot.publish(events).await;
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                if std::mem::take(&mut manual_refresh) {
                    send(events, Event::Busy(activity.or(measurement_activity(&measurements)))).await;
                    notice(events, result).await;
                }
            }
            result = actions.join_next(), if !actions.is_empty() => {
                activity = None;
                let result = result.expect("runtime action is pending")
                    .context("runtime action task failed")
                    .and_then(|result| result);
                let busy = manual_refresh.then_some(REFRESH_ACTIVITY)
                    .or(measurement_activity(&measurements));
                send(events, Event::Busy(busy)).await;
                match result {
                    Ok(Some(report @ Event::DisconnectComplete { .. })) => send(events, report).await,
                    Ok(update) => {
                        if let Some(update) = update {
                            send(events, update).await;
                        }
                        notice(events, Ok(())).await;
                    }
                    Err(error) => notice(events, Err(error)).await,
                }
                next_refresh = time::Instant::now();
            }
            _ = delay_progress.changed(), if !measurements.is_empty() => {
                let update = *delay_progress.borrow_and_update();
                send(events, Event::DelayProgress(update)).await;
            }
            finished = measurements.join_next(), if !measurements.is_empty() => {
                progress.send_replace(None);
                let _ = *delay_progress.borrow_and_update();
                send(events, Event::DelayProgress(None)).await;
                let busy = activity.or(manual_refresh.then_some(REFRESH_ACTIVITY));
                send(events, Event::Busy(busy)).await;
                let result = finished.expect("measurement is pending")
                    .context("outbound delay task failed")
                    .and_then(|result| result);
                match result {
                    Ok(delays) => send(events, Event::Delays(delays)).await,
                    Err(error) => notice(events, Err(error)).await,
                }
            }
            command = commands.recv(), if actions.is_empty() => {
                match command? {
                    Command::Configure(next) => {
                        send(events, Event::DelayProgress(None)).await;
                        send(events, Event::Busy(None)).await;
                        return Some(next);
                    }
                    Command::Delay { nodes } if measurements.is_empty() => {
                        let busy = if manual_refresh { REFRESH_ACTIVITY } else { LATENCY_ACTIVITY };
                        send(events, Event::Busy(Some(busy))).await;
                        let client = client.clone();
                        let delay_url = options.delay_url.clone();
                        let progress = progress.clone();
                        measurements.spawn(async move {
                            measure(&client, nodes, &delay_url, &progress).await
                        });
                    }
                    Command::Delay { .. } => {
                        notice(events, Err(anyhow::anyhow!("Outbound delay test is already running"))).await;
                    }
                    Command::Refresh => {
                        manual_refresh = true;
                        next_refresh = time::Instant::now();
                        send(events, Event::Busy(Some(REFRESH_ACTIVITY))).await;
                    }
                    command => {
                        // A periodic response started before a mutation could overwrite
                        // the new state. Cancel it and ignore a result already queued.
                        discard_refresh = !refresh.is_empty();
                        refresh.abort_all();
                        activity = Some(match &command {
                            Command::Select { .. } => "Switching node…",
                            Command::Mode(_) => "Switching mode…",
                            Command::Disconnect(_) => "Disconnecting…",
                            Command::DisconnectMany(_) => "Disconnecting filtered connections…",
                            _ => unreachable!("handled above"),
                        });
                        send(events, Event::Busy(activity)).await;
                        let client = client.clone();
                        actions.spawn(async move { execute_command(&client, command).await });
                    }
                }
            }
        }
        let stream_health = required_stream_health(&feeds.borrow_and_update());
        match stream_health {
            Health::Reconnecting | Health::Unauthorized => streams_interrupted = true,
            Health::Online if std::mem::take(&mut streams_interrupted) => {
                if http == Health::Online {
                    http = Health::Reconnecting;
                }
                discard_refresh = !refresh.is_empty();
                refresh.abort_all();
                next_refresh = time::Instant::now();
            }
            _ => {}
        }
        let next = combined_health(http, stream_health);
        if next != health {
            health = next;
            send(events, Event::Health(health)).await;
        }
    }
}

fn required_stream_health(feeds: &[Health; FEED_COUNT]) -> Health {
    // /memory is optional. /logs can be quiet for long periods, so its
    // WebSocket handshake is sufficient to confirm the subscription.
    [
        feeds[Feed::Traffic as usize],
        feeds[Feed::Connections as usize],
        feeds[Feed::Logs as usize],
    ]
    .into_iter()
    .fold(Health::Online, combined_health)
}

fn combined_health(first: Health, second: Health) -> Health {
    match (first, second) {
        (Health::Unauthorized, _) | (_, Health::Unauthorized) => Health::Unauthorized,
        (Health::Reconnecting, _) | (_, Health::Reconnecting) => Health::Reconnecting,
        (Health::Connecting, _) | (_, Health::Connecting) => Health::Connecting,
        (Health::Online, Health::Online) => Health::Online,
    }
}

fn measurement_activity<T>(measurements: &JoinSet<T>) -> Option<&'static str> {
    (!measurements.is_empty()).then_some(LATENCY_ACTIVITY)
}

struct Snapshot {
    groups: Vec<Group>,
    mode: Option<Mode>,
    rules: Option<Vec<Rule>>,
}

impl Snapshot {
    async fn fetch(client: &Client) -> Result<Self> {
        let (groups, mode, rules) = tokio::try_join!(
            client.groups(),
            async { Ok(client.mode().await.ok().flatten()) },
            async { Ok(client.rules().await.ok()) },
        )?;
        Ok(Self {
            groups,
            mode,
            rules,
        })
    }

    async fn publish(self, events: &mpsc::Sender<Event>) {
        if let Some(mode) = self.mode {
            send(events, Event::Mode(mode)).await;
        }
        if let Some(rules) = self.rules {
            send(events, Event::Rules(rules)).await;
        } else {
            send(events, Event::RulesUnavailable).await;
        }
        send(events, Event::Groups(self.groups)).await;
    }
}

async fn execute_command(client: &Client, command: Command) -> Result<Option<Event>> {
    match command {
        Command::Configure(_) | Command::Delay { .. } | Command::Refresh => {
            unreachable!("handled by the runtime supervisor")
        }
        Command::Select { group, node } => {
            client.select(&group, &node).await?;
            Ok(Some(Event::Groups(client.groups().await?)))
        }
        Command::Mode(mode) => Ok(Some(Event::Mode(client.set_mode(mode).await?))),
        Command::Disconnect(id) => {
            client.disconnect(id.as_deref()).await?;
            Ok(None)
        }
        Command::DisconnectMany(ids) => disconnect_many(client, ids).await.map(Some),
    }
}

async fn measure(
    client: &Client,
    nodes: Vec<String>,
    delay_url: &str,
    progress: &watch::Sender<Option<(usize, usize)>>,
) -> Result<Vec<(String, DelayResult)>> {
    let destination = Url::parse(delay_url).context("invalid delay test URL")?;
    anyhow::ensure!(
        destination.scheme() == "https"
            && destination.username().is_empty()
            && destination.password().is_none(),
        "delay test requires an HTTPS URL without credentials"
    );
    let names = unique_nonempty(nodes);
    let count = names.len();
    anyhow::ensure!(count > 0, "No outbound nodes to test");
    progress.send_replace(Some((0, count)));
    let measurements = stream::iter(names)
        .map(|name| {
            let destination = destination.as_str();
            async move {
                let duration = match client.delay(&name, destination).await {
                    Ok(delay) => DelayResult::Measured(delay),
                    Err(error) if client::is_delay_timeout(&error) => DelayResult::TimedOut,
                    Err(_) => DelayResult::Failed,
                };
                (name, duration)
            }
        })
        .buffer_unordered(MAX_PARALLEL_REQUESTS);
    tokio::pin!(measurements);
    let mut results = Vec::with_capacity(count);
    while let Some(result) = measurements.next().await {
        results.push(result);
        progress.send_replace(Some((results.len(), count)));
    }
    Ok(results)
}

async fn disconnect_many(client: &Client, ids: Vec<String>) -> Result<Event> {
    let ids = unique_nonempty(ids);
    anyhow::ensure!(!ids.is_empty(), "No filtered connections to disconnect");
    let count = ids.len();
    let closed = stream::iter(ids)
        .map(|id| async move { client.disconnect(Some(&id)).await.is_ok() })
        .buffer_unordered(MAX_PARALLEL_REQUESTS)
        .fold(0, |closed, ok| async move { closed + usize::from(ok) })
        .await;
    Ok(Event::DisconnectComplete {
        closed,
        failed: count - closed,
    })
}

fn unique_nonempty(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| !value.is_empty() && seen.insert(value.clone()))
        .collect()
}

async fn send(events: &mpsc::Sender<Event>, event: Event) {
    let _ = events.send(event).await;
}

async fn notice(events: &mpsc::Sender<Event>, result: Result<()>) {
    send(
        events,
        Event::Notice(result.map_err(|error| format!("{error:#}"))),
    )
    .await;
}

#[cfg(test)]
mod tests;
