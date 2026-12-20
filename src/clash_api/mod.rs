mod client;
mod model;

use std::{collections::HashSet, time::Duration};

use anyhow::{Context, Result};
use futures_util::{StreamExt, stream};
use tokio::{sync::mpsc, task::JoinSet, time};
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
}

pub enum Event {
    Reset { controller: bool },
    Groups(Vec<Group>),
    Delays(Vec<(String, Option<u64>)>),
    Mode(Mode),
    Traffic(Traffic),
    Memory(u64),
    Connections(Connections),
    Log(Log),
    Rules(Vec<Rule>),
    Notice(Result<(), String>),
    Busy(Option<&'static str>),
}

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
        if events
            .send(Event::Reset {
                controller: endpoint.is_some(),
            })
            .await
            .is_err()
        {
            return Ok(());
        }
        // Drop requests queued for a previous kernel before activating the new endpoint.
        while let Ok(command) = commands.try_recv() {
            if let Command::Configure(next) = command {
                options = next;
            }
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
    let interval_ms = frequency.as_millis().to_string();
    let connection_query = [("interval", interval_ms.as_str())];
    let idle = Some(frequency.saturating_mul(3).max(Duration::from_secs(10)));
    let streams = async {
        tokio::join!(
            client.watch("traffic", &[], false, idle, Event::Traffic, events),
            client.watch(
                "memory",
                &[],
                true,
                idle,
                |sample: MemoryResponse| Event::Memory(sample.inuse),
                events
            ),
            client.watch(
                "connections",
                &connection_query,
                false,
                idle,
                Event::Connections,
                events
            ),
            client.watch(
                "logs",
                &[("level", "debug")],
                false,
                None,
                Event::Log,
                events
            ),
        );
    };

    tokio::select! {
        next = api_requests(client, commands, events, options, frequency) => next,
        () = streams => None,
    }
}

async fn api_requests(
    client: &Client,
    commands: &mut mpsc::Receiver<Command>,
    events: &mpsc::Sender<Event>,
    options: &Options,
    frequency: Duration,
) -> Option<Options> {
    let mut ticker = time::interval(frequency);
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut available = false;
    let mut consecutive_failures = 0_u32;
    let mut measurements = JoinSet::new();
    loop {
        tokio::select! {
            _ = ticker.tick() => match refresh(client, events).await {
                Ok(()) => {
                    available = true;
                    consecutive_failures = 0;
                }
                Err(error) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures == 1 && available || consecutive_failures == 3 && !available {
                        notice(events, Err(error)).await;
                    }
                }
            },
            finished = measurements.join_next(), if !measurements.is_empty() => {
                if let Some(result) = finished {
                    send(events, Event::Busy(None)).await;
                    let result = result.context("outbound delay task failed").and_then(|result| result);
                    match result {
                        Ok(delays) => send(events, Event::Delays(delays)).await,
                        Err(error) => notice(events, Err(error)).await,
                    }
                }
            }
            command = commands.recv() => {
                let command = command?;
                match command {
                    Command::Configure(next) => {
                        send(events, Event::Busy(None)).await;
                        return Some(next);
                    }
                    Command::Delay { nodes } => {
                        if measurements.is_empty() {
                            send(events, Event::Busy(Some("Testing latency…"))).await;
                            let client = client.clone();
                            let delay_url = options.delay_url.clone();
                            measurements.spawn(async move {
                                measure(&client, nodes, &delay_url).await
                            });
                        } else {
                            notice(events, Err(anyhow::anyhow!("Outbound delay test is already running"))).await;
                        }
                    }
                    _ => {
                        let activity = match &command {
                            Command::Refresh => "Refreshing runtime data…",
                            Command::Select { .. } => "Switching node…",
                            Command::Mode(_) => "Switching mode…",
                            Command::Disconnect(_) => "Disconnecting…",
                            Command::Configure(_) | Command::Delay { .. } => unreachable!(),
                        };
                        send(events, Event::Busy(Some(activity))).await;
                        let result = execute_command(client, events, command).await;
                        send(events, Event::Busy(
                            (!measurements.is_empty()).then_some("Testing latency…")
                        )).await;
                        notice(events, result).await;
                    }
                }
            }
        }
    }
}

async fn refresh(client: &Client, events: &mpsc::Sender<Event>) -> Result<()> {
    let (groups, mode, rules) = tokio::join!(client.groups(), client.mode(), client.rules());
    if let Ok(Some(mode)) = mode {
        send(events, Event::Mode(mode)).await;
    }
    if let Ok(rules) = rules {
        send(events, Event::Rules(rules)).await;
    }
    send(events, Event::Groups(groups?)).await;
    Ok(())
}

async fn execute_command(
    client: &Client,
    events: &mpsc::Sender<Event>,
    command: Command,
) -> Result<()> {
    match command {
        Command::Configure(_) | Command::Delay { .. } => {
            unreachable!("configuration and delay tests are handled by the runtime supervisor")
        }
        Command::Refresh => refresh(client, events).await,
        Command::Select { group, node } => {
            client.select(&group, &node).await?;
            send(events, Event::Groups(client.groups().await?)).await;
            Ok(())
        }
        Command::Mode(mode) => {
            let mode = client.set_mode(mode).await?;
            send(events, Event::Mode(mode)).await;
            Ok(())
        }
        Command::Disconnect(id) => client.disconnect(id.as_deref()).await,
    }
}

async fn measure(
    client: &Client,
    nodes: Vec<String>,
    delay_url: &str,
) -> Result<Vec<(String, Option<u64>)>> {
    let destination = Url::parse(delay_url).context("invalid delay test URL")?;
    anyhow::ensure!(
        destination.scheme() == "https"
            && destination.username().is_empty()
            && destination.password().is_none(),
        "delay test requires an HTTPS URL without credentials"
    );
    let mut seen = HashSet::new();
    let names = nodes.into_iter().filter(|name| seen.insert(name.clone()));
    Ok(stream::iter(names)
        .map(|name| {
            let destination = destination.as_str();
            async move {
                let duration = client.delay(&name, destination).await.ok();
                (name, duration)
            }
        })
        .buffer_unordered(8)
        .collect::<Vec<_>>()
        .await)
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
