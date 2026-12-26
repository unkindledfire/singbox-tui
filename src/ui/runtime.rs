use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Flex, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Row, Sparkline, Table, Wrap},
};

use crate::{
    clash_api::{
        Command, Connection, Connections, DelayResult, Event, Group, Health, Mode, Node, Rule,
        Traffic,
    },
    core::{KernelState, NoticeLevel},
};

use super::{
    app::{Action, Hit, HitMap, display_text},
    view::{column, elide, focus_panel, focus_row, panel},
};

const TRAFFIC_SAMPLES: usize = 90;

#[derive(Default)]
pub(super) struct Runtime {
    pub groups: Vec<Group>,
    pub proxies: Proxies,
    pub connections: ConnectionView,
    pub rules: Vec<Rule>,
    pub mode: Option<Mode>,
    pub busy: Option<&'static str>,
    pub health: Option<Health>,
    groups_loaded: bool,
    pub memory: Option<u64>,
    pub traffic: Traffic,
    pub up: VecDeque<u64>,
    pub down: VecDeque<u64>,
    pub total_up: u64,
    pub total_down: u64,
    pub privacy: bool,
    delay_progress: Option<(usize, usize)>,
    delays: HashMap<String, DelayResult>,
}

impl Runtime {
    pub fn event(&mut self, event: Event) -> Option<(NoticeLevel, String)> {
        match event {
            Event::Reset { controller } => {
                let mut view = std::mem::take(&mut self.proxies);
                view.order.clear();
                view.fastest = None;
                *self = Self {
                    health: controller.then_some(Health::Connecting),
                    privacy: self.privacy,
                    ..Self::default()
                };
                self.proxies = view;
            }
            Event::Health(health) => {
                if self.health != Some(health) && health != Health::Online {
                    self.connections.reset_rates();
                }
                self.health = Some(health);
            }
            Event::Groups(groups) => {
                let old_group = self.group().map(|group| group.name.clone());
                let old_node = self.node().map(|node| node.name.clone());
                self.groups = groups;
                self.groups_loaded = true;
                if let Some(old_group) = old_group
                    && let Some(index) =
                        self.groups.iter().position(|group| group.name == old_group)
                {
                    self.proxies.group.index = index;
                }
                self.restore_node(old_node);
            }
            Event::Delays(delays) => {
                let tested = delays.len();
                let timed_out = delays
                    .iter()
                    .filter(|(_, result)| *result == DelayResult::TimedOut)
                    .count();
                let failed = delays
                    .iter()
                    .filter(|(_, result)| *result == DelayResult::Failed)
                    .count();
                let old_node = self.node().map(|node| node.name.clone());
                self.delays.extend(delays);
                self.restore_node(old_node);
                return Some((
                    if failed > 0 {
                        NoticeLevel::Warning
                    } else {
                        NoticeLevel::Info
                    },
                    format!(
                        "Latency test complete · {tested} tested · {timed_out} timed out · {failed} failed"
                    ),
                ));
            }
            Event::DelayProgress(progress) => self.delay_progress = progress,
            Event::DisconnectComplete { closed, failed } => {
                let level = match (closed, failed) {
                    (_, 0) => NoticeLevel::Info,
                    (0, _) => NoticeLevel::Error,
                    _ => NoticeLevel::Warning,
                };
                return Some((level, format!("Disconnected {closed} · {failed} failed")));
            }
            Event::Mode(mode) => self.mode = Some(mode),
            Event::Traffic(traffic) => {
                sample(&mut self.up, traffic.up);
                sample(&mut self.down, traffic.down);
                self.traffic = traffic;
            }
            Event::Memory(bytes) => self.memory = Some(bytes),
            Event::Connections(connections, received_at) => {
                self.total_up = connections.upload_total;
                self.total_down = connections.download_total;
                self.connections.update(connections, received_at);
            }
            Event::Rules(rules) => self.rules = rules,
            Event::Busy(busy) => self.busy = busy,
            Event::Notice(result) => {
                return Some(match result {
                    Ok(()) => (NoticeLevel::Info, "Runtime action completed".into()),
                    Err(error) => (NoticeLevel::Error, error),
                });
            }
            Event::Log(_) => return None,
        }
        None
    }

    pub(super) fn latency_status(&self) -> Option<String> {
        let (complete, total) = self.delay_progress?;
        Some(format!("Testing latency… {complete}/{total}"))
    }

    pub(super) fn stale(&self) -> bool {
        self.health.is_some_and(|health| health != Health::Online)
            && (self.groups_loaded || self.connections.received || !self.up.is_empty())
    }

    pub(super) fn health_label(&self) -> Option<(&'static str, Color)> {
        match self.health {
            None => None,
            Some(Health::Connecting) => Some(("Connecting to API…", Color::Yellow)),
            Some(Health::Online) => Some(("Online", Color::Green)),
            Some(Health::Reconnecting) => Some(("Reconnecting...", Color::Yellow)),
            Some(Health::Unauthorized) => Some(("API unauthorized", Color::Red)),
        }
    }

    fn empty_data_hint(&self, state: KernelState) -> Option<&'static str> {
        match state {
            KernelState::Stopped | KernelState::Failed => Some("1 Dashboard · s Start"),
            KernelState::Starting => Some("Waiting for sing-box…"),
            KernelState::Running { .. } => match self.health {
                None => Some("Clash API is unavailable"),
                Some(Health::Reconnecting | Health::Unauthorized) => {
                    self.health_label().map(|(label, _)| label)
                }
                Some(Health::Connecting | Health::Online) => None,
            },
        }
    }

    fn group(&self) -> Option<&Group> {
        self.groups.get(self.proxies.group.index)
    }

    fn node(&self) -> Option<&Node> {
        self.node_at(self.proxies.node.index)
    }

    fn node_at(&self, index: usize) -> Option<&Node> {
        self.group()?.nodes.get(*self.proxies.order.get(index)?)
    }

    fn delay(&self, node: &Node) -> Option<DelayResult> {
        self.delays
            .get(&node.name)
            .copied()
            .or_else(|| node.delay.map(DelayResult::Measured))
    }

    fn restore_node(&mut self, old: Option<String>) {
        self.proxies.group.clamp(self.groups.len());
        let mut order = std::mem::take(&mut self.proxies.order);
        order.clear();
        let Some(group) = self.group() else {
            self.proxies.order = order;
            self.proxies.fastest = None;
            self.proxies.node.clamp(0);
            return;
        };
        order.extend(
            (0..group.nodes.len())
                .filter(|&index| self.proxies.search.matches(&group.nodes[index].name)),
        );
        let delay = |index| {
            self.delay(&group.nodes[index])
                .and_then(DelayResult::millis)
        };
        match self.proxies.sort {
            Sort::Default => (),
            Sort::Delay => {
                order.sort_by_key(|&index| delay(index).map_or((true, 0), |millis| (false, millis)))
            }
            Sort::Name => order.sort_by_cached_key(|&index| group.nodes[index].name.to_lowercase()),
        }
        let fastest = order
            .iter()
            .copied()
            .filter_map(|index| delay(index).map(|millis| (index, millis)))
            .min_by_key(|(_, millis)| *millis)
            .map(|(index, _)| index);
        let index = old.and_then(|name| {
            order
                .iter()
                .position(|&index| group.nodes[index].name == name)
        });
        if let Some(index) = index {
            self.proxies.node.index = index;
        }
        self.proxies.node.clamp(order.len());
        self.proxies.order = order;
        self.proxies.fastest = fastest;
    }

    pub(super) fn proxy_search_key(&mut self, key: KeyEvent) {
        self.proxies.search.key(key);
        self.proxies.node = Cursor::default();
        self.restore_node(None);
    }

    pub(super) fn has_proxy_group_nodes(&self) -> bool {
        self.group().is_some_and(|group| !group.nodes.is_empty())
    }

    pub fn proxy_key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Left => self.proxies.focus_nodes = false,
            KeyCode::Right => self.proxies.focus_nodes = true,
            KeyCode::Char('s') => {
                let old = self.node().map(|node| node.name.clone());
                self.proxies.sort = self.proxies.sort.next();
                self.restore_node(old);
            }
            KeyCode::Char('/') => self.proxies.search.active = true,
            KeyCode::Esc => {
                self.proxies.search.clear();
                self.proxies.node = Cursor::default();
                self.restore_node(None);
            }
            KeyCode::Enter if !self.proxies.focus_nodes => self.proxies.focus_nodes = true,
            KeyCode::Enter => return self.select(),
            KeyCode::Char('t') => {
                if let Some(node) = self.node() {
                    return Action::Runtime(Command::Delay {
                        nodes: vec![node.name.clone()],
                    });
                }
            }
            KeyCode::Char('T') => {
                if let Some(group) = self.group() {
                    return Action::Runtime(Command::Delay {
                        nodes: group.nodes.iter().map(|node| node.name.clone()).collect(),
                    });
                }
            }
            KeyCode::Char('R') => return Action::Runtime(Command::Refresh),
            code => {
                if self.proxies.focus_nodes {
                    let len = self.proxies.order.len();
                    self.proxies.node.key(code, len);
                } else {
                    let before = self.proxies.group.index;
                    self.proxies.group.key(code, self.groups.len());
                    if before != self.proxies.group.index {
                        self.proxies.node = Cursor::default();
                        self.restore_node(None);
                    }
                }
            }
        }
        Action::Continue
    }

    pub fn click(&mut self, hit: Hit) -> Action {
        match hit {
            Hit::Group(name) => {
                let Some(index) = self.groups.iter().position(|group| group.name == name) else {
                    return Action::Continue;
                };
                if self.proxies.group.index != index {
                    self.proxies.group.index = index;
                    self.proxies.node = Cursor::default();
                    self.restore_node(None);
                }
                self.proxies.focus_nodes = false;
            }
            Hit::Node { group, node } => {
                let Some(group_index) = self
                    .groups
                    .iter()
                    .position(|candidate| candidate.name == group)
                else {
                    return Action::Continue;
                };
                if self.proxies.group.index != group_index {
                    self.proxies.group.index = group_index;
                    self.restore_node(None);
                }
                let Some(index) = (0..self.proxies.order.len())
                    .position(|index| self.node_at(index).is_some_and(|item| item.name == node))
                else {
                    return Action::Continue;
                };
                self.proxies.node.index = index;
                self.proxies.focus_nodes = true;
                return self.select();
            }
            Hit::Connection(id) => {
                if let Some(index) = self.connections.index_of(&id) {
                    self.connections.cursor.index = index;
                }
            }
            _ => (),
        }
        Action::Continue
    }

    fn select(&self) -> Action {
        match (self.group(), self.node()) {
            (Some(group), Some(node)) => Action::Runtime(Command::Select {
                group: group.name.clone(),
                node: node.name.clone(),
            }),
            _ => Action::Continue,
        }
    }

    pub fn next_mode(&self) -> Action {
        Action::Runtime(Command::Mode(match self.mode {
            None | Some(Mode::Direct) => Mode::Rule,
            Some(Mode::Rule) => Mode::Global,
            Some(Mode::Global) => Mode::Direct,
        }))
    }
}

fn sample(series: &mut VecDeque<u64>, value: u64) {
    if series.len() == TRAFFIC_SAMPLES {
        series.pop_front();
    }
    series.push_back(value);
}

#[derive(Default)]
pub(super) struct Proxies {
    group: Cursor,
    pub node: Cursor,
    pub(super) focus_nodes: bool,
    sort: Sort,
    pub search: Search,
    order: Vec<usize>,
    fastest: Option<usize>,
}

#[derive(Clone, Copy, Default)]
enum Sort {
    #[default]
    Default,
    Delay,
    Name,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Self::Default => Self::Delay,
            Self::Delay => Self::Name,
            Self::Name => Self::Default,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Default => "kernel order",
            Self::Delay => "latency",
            Self::Name => "name",
        }
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    pub index: usize,
    offset: usize,
}

impl Cursor {
    pub fn clamp(&mut self, len: usize) {
        self.index = self.index.min(len.saturating_sub(1));
    }

    pub fn key(&mut self, code: KeyCode, len: usize) {
        match code {
            KeyCode::Char('j') | KeyCode::Down => self.index = self.index.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.index = self.index.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.index = 0,
            KeyCode::Char('G') | KeyCode::End => self.index = len.saturating_sub(1),
            _ => (),
        }
        self.clamp(len);
    }

    pub fn window(&mut self, len: usize, height: u16) -> Range<usize> {
        let height = usize::from(height);
        self.clamp(len);
        if height == 0 {
            return 0..0;
        }
        self.offset = self
            .offset
            .clamp(self.index.saturating_sub(height - 1), self.index);
        self.offset = self.offset.min(len.saturating_sub(height));
        self.offset..len.min(self.offset + height)
    }
}

#[derive(Default)]
pub(super) struct Search {
    pub active: bool,
    pub query: String,
    needle: String,
}

impl Search {
    pub fn key(&mut self, event: KeyEvent) {
        match event.code {
            KeyCode::Char(ch) if !ch.is_control() => self.query.push(ch),
            KeyCode::Backspace => {
                self.query.pop();
            }
            KeyCode::Enter => self.active = false,
            KeyCode::Esc => self.clear(),
            _ => return,
        }
        self.needle = self.query.to_lowercase();
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn matches(&self, text: &str) -> bool {
        self.needle.is_empty() || fuzzy_match(&text.to_lowercase(), &self.needle)
    }
}

pub(super) fn fuzzy_match(text: &str, needle: &str) -> bool {
    let mut text = text.chars();
    needle
        .chars()
        .all(|ch| text.any(|candidate| candidate == ch))
}

#[derive(Default)]
pub(super) struct ConnectionView {
    pending: Option<ConnectionFrame>,
    shown: ConnectionFrame,
    received: bool,
    pub cursor: Cursor,
    pub search: Search,
    pub(super) paused: bool,
    sort: ConnectionSort,
    order: Vec<usize>,
}

#[derive(Default)]
struct ConnectionFrame {
    snapshot: Connections,
    received_at: Option<Instant>,
    rates: Vec<Option<Rate>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rate {
    up: u64,
    down: u64,
}

impl ConnectionFrame {
    fn new(snapshot: Connections, received_at: Instant, previous: &Self) -> Self {
        let elapsed = previous
            .received_at
            .and_then(|before| received_at.checked_duration_since(before))
            .filter(|span| !span.is_zero());
        let rates = if let Some(span) = elapsed {
            let by_id: HashMap<_, _> = previous
                .snapshot
                .connections
                .iter()
                .map(|item| (item.id.as_str(), item))
                .collect();
            snapshot
                .connections
                .iter()
                .map(|item| {
                    let before = by_id.get(item.id.as_str())?;
                    if before.started != item.started {
                        return None;
                    }
                    Some(Rate {
                        up: rate_per_second(item.upload.checked_sub(before.upload)?, span),
                        down: rate_per_second(item.download.checked_sub(before.download)?, span),
                    })
                })
                .collect()
        } else {
            vec![None; snapshot.connections.len()]
        };
        Self {
            snapshot,
            received_at: Some(received_at),
            rates,
        }
    }

    fn reset_rates(&mut self) {
        self.received_at = None;
        self.rates.fill(None);
    }
}

fn rate_per_second(delta: u64, span: Duration) -> u64 {
    let bytes = u128::from(delta) * 1_000_000_000 / span.as_nanos();
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum ConnectionSort {
    #[default]
    Default,
    Traffic,
    Duration,
    Rate,
    Rule,
    Target,
}

impl ConnectionSort {
    fn next(self) -> Self {
        match self {
            Self::Default => Self::Traffic,
            Self::Traffic => Self::Duration,
            Self::Duration => Self::Rate,
            Self::Rate => Self::Rule,
            Self::Rule => Self::Target,
            Self::Target => Self::Default,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::Traffic => " · total traffic",
            Self::Duration => " · age",
            Self::Rate => " · rate",
            Self::Rule => " · rule",
            Self::Target => " · destination",
        }
    }
}

impl ConnectionView {
    fn update(&mut self, connections: Connections, received_at: Instant) {
        self.received = true;
        let frame = ConnectionFrame::new(
            connections,
            received_at,
            self.pending.as_ref().unwrap_or(&self.shown),
        );
        if self.paused {
            self.pending = Some(frame);
        } else {
            self.replace_shown(frame);
        }
    }

    fn replace_shown(&mut self, frame: ConnectionFrame) {
        let before = self.selected().map(|connection| connection.id.clone());
        self.shown = frame;
        self.rebuild_order(before);
    }

    fn reset_rates(&mut self) {
        self.shown.reset_rates();
        if let Some(pending) = &mut self.pending {
            pending.reset_rates();
        }
        if self.sort == ConnectionSort::Rate {
            let before = self.selected().map(|connection| connection.id.clone());
            self.rebuild_order(before);
        }
    }

    fn rebuild_order(&mut self, before: Option<String>) {
        let connections = &self.shown.snapshot.connections;
        let search = &self.search;
        self.order.clear();
        self.order.extend(
            connections
                .iter()
                .enumerate()
                .filter_map(|(index, connection)| {
                    (search.needle.is_empty()
                        || search.matches(&target(connection))
                        || search.matches(&connection.rule)
                        || search.matches(&connection.rule_payload)
                        || search.matches(&connection.chains.join(" ")))
                    .then_some(index)
                }),
        );
        match self.sort {
            ConnectionSort::Default => (),
            ConnectionSort::Traffic => self.order.sort_by_key(|&index| {
                let row = &connections[index];
                std::cmp::Reverse(row.upload.saturating_add(row.download))
            }),
            ConnectionSort::Duration => self.order.sort_by_key(|&index| {
                let start = connections[index].started;
                (start.is_none(), start)
            }),
            ConnectionSort::Rate => self.order.sort_by_key(|&index| {
                let rate = self.shown.rates[index];
                (
                    rate.is_none(),
                    std::cmp::Reverse(rate.map_or(0, |rate| rate.up.saturating_add(rate.down))),
                )
            }),
            ConnectionSort::Rule => self.order.sort_by_cached_key(|&index| {
                let row = &connections[index];
                (row.rule.to_lowercase(), row.rule_payload.to_lowercase())
            }),
            ConnectionSort::Target => self
                .order
                .sort_by_cached_key(|&index| target(&connections[index]).to_lowercase()),
        }
        if let Some(index) = before.and_then(|id| self.index_of(&id)) {
            self.cursor.index = index;
        }
        self.cursor.clamp(self.order.len());
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.order
            .iter()
            .position(|&index| self.shown.snapshot.connections[index].id == id)
    }

    fn selected(&self) -> Option<&Connection> {
        let index = *self.order.get(self.cursor.index)?;
        self.shown.snapshot.connections.get(index)
    }

    pub fn active(&self) -> usize {
        self.pending
            .as_ref()
            .unwrap_or(&self.shown)
            .snapshot
            .connections
            .len()
    }

    pub(super) fn search_key(&mut self, key: KeyEvent) {
        self.search.key(key);
        self.cursor = Cursor::default();
        self.rebuild_order(None);
    }

    pub(super) fn can_disconnect_filtered(&self) -> bool {
        !self.search.query.trim().is_empty()
            && self
                .order
                .iter()
                .any(|&index| !self.shown.snapshot.connections[index].id.is_empty())
    }

    pub fn key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Char('/') => self.search.active = true,
            KeyCode::Esc => {
                self.search.clear();
                self.cursor = Cursor::default();
                self.rebuild_order(None);
            }
            KeyCode::Char('s') => {
                let before = self.selected().map(|connection| connection.id.clone());
                self.sort = self.sort.next();
                self.rebuild_order(before);
            }
            KeyCode::Char(' ') => {
                self.paused = !self.paused;
                if !self.paused
                    && let Some(pending) = self.pending.take()
                {
                    self.replace_shown(pending);
                }
            }
            KeyCode::Char('x') => {
                if let Some(connection) = self.selected() {
                    return Action::Runtime(Command::Disconnect(Some(connection.id.clone())));
                }
            }
            KeyCode::Char('X') => {
                return Action::Confirm(
                    "Disconnect all active connections?",
                    Command::Disconnect(None),
                );
            }
            KeyCode::Char('D') if self.can_disconnect_filtered() => {
                let mut seen = std::collections::HashSet::new();
                let ids: Vec<_> = self
                    .order
                    .iter()
                    .map(|&index| &self.shown.snapshot.connections[index].id)
                    .filter(|id| !id.is_empty() && seen.insert(*id))
                    .cloned()
                    .collect();
                let label = if ids.len() == 1 {
                    "connection"
                } else {
                    "connections"
                };
                return Action::ConfirmOwned(
                    format!("Disconnect {} matching {label}?", ids.len()),
                    Command::DisconnectMany(ids),
                );
            }
            code => self.cursor.key(code, self.order.len()),
        }
        Action::Continue
    }
}

fn target(connection: &Connection) -> String {
    let metadata = &connection.metadata;
    let host = if metadata.host.is_empty() {
        &metadata.destination_ip
    } else {
        &metadata.host
    };
    if metadata.destination_port.is_empty() {
        host.clone()
    } else if host.contains(':') {
        format!("[{host}]:{}", metadata.destination_port)
    } else {
        format!("{host}:{}", metadata.destination_port)
    }
}

fn display_label(text: &str, private: bool) -> String {
    let text = display_text(text);
    if private {
        crate::privacy::mask(&text)
    } else {
        text
    }
}

fn display_target(connection: &Connection, private: bool) -> String {
    if !private {
        return display_text(&target(connection));
    }
    let hidden = crate::privacy::HIDDEN;
    match connection.metadata.destination_port.parse::<u16>() {
        Ok(port) => format!("{hidden}:{port}"),
        Err(_) => hidden.into(),
    }
}

pub(super) fn draw_proxies(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
) -> bool {
    let stale = runtime.stale();
    let group_hint = runtime
        .empty_data_hint(state)
        .unwrap_or(if runtime.groups_loaded {
            "No strategy groups"
        } else {
            "Waiting for strategy groups…"
        });
    let both = area.width >= 45;
    let (groups, nodes) = if both {
        let [groups, nodes] =
            Layout::horizontal([Constraint::Percentage(34), Constraint::Min(0)]).areas(area);
        (groups, nodes)
    } else if runtime.proxies.focus_nodes {
        (Rect::default(), area)
    } else {
        (area, Rect::default())
    };
    if !groups.is_empty() {
        let focused = !runtime.proxies.focus_nodes;
        let title = if stale { "Groups · stale" } else { "Groups" };
        let inner = focus_panel(frame, groups, title, focused);
        let range = runtime
            .proxies
            .group
            .window(runtime.groups.len(), inner.height);
        let mut lines = Vec::new();
        for (row, index) in range.enumerate() {
            let group = &runtime.groups[index];
            hits.row(inner, row, Hit::Group(group.name.clone()));
            let name = display_label(&group.name, runtime.privacy);
            let label = if inner.width >= 24 {
                let kind = display_label(&group.kind, runtime.privacy);
                let width = inner.width.saturating_sub(12);
                format!("{}  {}", column(&name, width), elide(&kind, 10))
            } else {
                elide(&name, inner.width)
            };
            lines.push(Line::styled(
                label,
                focus_row(index == runtime.proxies.group.index, focused),
            ));
        }
        if lines.is_empty() && focused {
            frame.render_widget(
                Paragraph::new(group_hint)
                    .style(Style::default().fg(Color::Gray))
                    .wrap(Wrap { trim: true }),
                inner,
            );
        } else {
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }
    if nodes.is_empty() {
        return false;
    }
    let focused = runtime.proxies.focus_nodes;
    let title = if stale { "Nodes · stale" } else { "Nodes" };
    let inner = focus_panel(frame, nodes, title, focused);
    let footer = u16::from(inner.height > 1);
    let mut cursor = std::mem::take(&mut runtime.proxies.node);
    let group = runtime.group();
    let current = group.map(|group| group.current.as_str());
    let node_count = runtime.proxies.order.len();
    let range = cursor.window(node_count, inner.height - footer);
    let protocol_width = if inner.width >= 30 { 12 } else { 0 };
    let delay_width = inner.width.min(10);
    let name_width = inner.width.saturating_sub(delay_width + protocol_width + 2);
    let mut lines = Vec::new();
    for (row, index) in range.enumerate() {
        let Some(node) = runtime.node_at(index) else {
            continue;
        };
        if let Some(group) = group {
            hits.row(
                inner,
                row,
                Hit::Node {
                    group: group.name.clone(),
                    node: node.name.clone(),
                },
            );
        }
        let (badge, color) = match runtime.delay(node) {
            Some(DelayResult::Measured(delay)) => {
                let color = match delay {
                    0..200 => Color::Green,
                    200..500 => Color::Yellow,
                    _ => Color::Red,
                };
                let value = if delay >= 1_000_000 {
                    "≥1000 s".into()
                } else {
                    format!("{delay} ms")
                };
                (value, color)
            }
            Some(DelayResult::TimedOut) => ("timeout".into(), Color::Red),
            Some(DelayResult::Failed) => ("API error".into(), Color::Red),
            None => ("unmeasured".into(), Color::Gray),
        };
        let fastest = runtime.proxies.fastest == runtime.proxies.order.get(index).copied();
        let current_marker = if current == Some(node.name.as_str()) {
            '●'
        } else {
            ' '
        };
        let best_marker = if fastest { '★' } else { ' ' };
        let name = format!(
            "{current_marker}{best_marker} {}",
            display_label(&node.name, runtime.privacy)
        );
        let mut spans = Vec::new();
        if name_width > 0 {
            spans.push(Span::raw(format!("{}  ", column(&name, name_width))));
        }
        if protocol_width > 0 {
            let protocol = display_label(&node.kind, runtime.privacy);
            spans.push(Span::styled(
                format!("{}  ", column(&protocol, protocol_width - 2)),
                Style::default().fg(Color::Gray),
            ));
        }
        spans.push(Span::styled(
            elide(&badge, delay_width),
            Style::default().fg(color).add_modifier(if fastest {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ));
        lines.push(Line::from(spans).style(focus_row(index == cursor.index, focused)));
    }
    if lines.is_empty() {
        let hint = match group {
            Some(group) if !group.nodes.is_empty() => Some("No matching nodes"),
            Some(_) => Some("This group has no nodes"),
            None if focused => Some(group_hint),
            None => None,
        };
        if let Some(hint) = hint {
            lines.push(Line::styled(hint, Style::default().fg(Color::Gray)));
        }
    }
    let paragraph = Paragraph::new(lines);
    let paragraph = if node_count == 0 {
        paragraph.wrap(Wrap { trim: true })
    } else {
        paragraph
    };
    frame.render_widget(
        paragraph,
        Rect {
            height: inner.height - footer,
            ..inner
        },
    );
    if footer > 0 && node_count > 0 {
        let state = runtime.proxies.sort.label();
        frame.render_widget(
            Line::raw(state),
            Rect {
                y: inner.bottom() - 1,
                height: 1,
                ..inner
            },
        );
    }
    runtime.proxies.node = cursor;
    node_count > 0
}

pub(super) fn draw_connections(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
) -> bool {
    let empty_data = runtime.empty_data_hint(state);
    let stale = runtime.stale();
    let view = &mut runtime.connections;
    let paused_label = if view.paused { " · paused" } else { "" };
    let stale_label = if stale { " · stale" } else { "" };
    let title = format!(
        " Connections{paused_label}{stale_label}{} ",
        view.sort.label()
    );
    let inner = panel(frame, area, title);
    let mut cursor = std::mem::take(&mut view.cursor);
    let range = cursor.window(view.order.len(), inner.height.saturating_sub(1));
    let has_connections = !view.order.is_empty();
    if !has_connections {
        let hint = if !view.shown.snapshot.connections.is_empty() {
            "No matching connections"
        } else if view.paused {
            "Updates paused"
        } else {
            empty_data.unwrap_or(if view.received {
                "No active connections"
            } else {
                "Waiting for connections…"
            })
        };
        frame.render_widget(
            Paragraph::new(hint)
                .style(Style::default().fg(Color::Gray))
                .wrap(Wrap { trim: true }),
            inner,
        );
    } else {
        let (up, down) = if view.sort == ConnectionSort::Rate {
            ("Up/s", "Down/s")
        } else {
            ("Up", "Down")
        };
        let (header, widths): (&[_], &[_]) = match inner.width {
            0..=44 => (
                &["Destination", "Net"],
                &[Constraint::Min(8), Constraint::Length(4)],
            ),
            45..=93 => (
                &["Destination", "Net", up, down],
                &[
                    Constraint::Min(12),
                    Constraint::Length(4),
                    Constraint::Length(10),
                    Constraint::Length(10),
                ],
            ),
            _ => (
                &["Destination", "Net", "Rule", "Chain", up, down, "Age"],
                &[
                    Constraint::Fill(3),
                    Constraint::Length(4),
                    Constraint::Fill(2),
                    Constraint::Fill(2),
                    Constraint::Length(10),
                    Constraint::Length(10),
                    Constraint::Length(6),
                ],
            ),
        };
        let columns = Layout::horizontal(widths.iter().copied())
            .flex(Flex::Start)
            .spacing(1)
            .split(inner);
        let table_rows = range
            .enumerate()
            .map(|(row, index)| {
                let source = view.order[index];
                let item = &view.shown.snapshot.connections[source];
                hits.row(inner, row + 1, Hit::Connection(item.id.clone()));
                let mut values = vec![
                    display_target(item, runtime.privacy),
                    display_label(&item.metadata.network, runtime.privacy),
                ];
                if columns.len() == 7 {
                    values.push(display_label(
                        &format!("{} {}", item.rule, item.rule_payload),
                        runtime.privacy,
                    ));
                    values.push(display_label(&item.chains.join(" → "), runtime.privacy));
                }
                if columns.len() >= 4 {
                    let counters = if view.sort == ConnectionSort::Rate {
                        view.shown.rates[source].map_or_else(
                            || ["—".into(), "—".into()],
                            |rate| [bytes(rate.up), bytes(rate.down)],
                        )
                    } else {
                        [bytes(item.upload), bytes(item.download)]
                    };
                    values.extend(counters);
                }
                if columns.len() == 7 {
                    let age = item.started.map_or_else(
                        || "—".into(),
                        |start| {
                            let elapsed = (time::OffsetDateTime::now_utc() - start)
                                .whole_seconds()
                                .max(0);
                            format!("{elapsed}s")
                        },
                    );
                    values.push(age);
                }
                Row::new(
                    values
                        .into_iter()
                        .zip(columns.iter())
                        .map(|(value, col)| elide(&value, col.width)),
                )
                .style(selected(index == cursor.index))
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            Table::new(table_rows, widths).header(
                Row::new(header.iter().copied()).style(Style::default().fg(Color::LightBlue)),
            ),
            inner,
        );
    }
    view.cursor = cursor;
    has_connections
}

pub(super) fn draw_traffic(frame: &mut Frame<'_>, area: Rect, runtime: &Runtime) {
    let title = if runtime.stale() {
        " Traffic · stale "
    } else {
        " Traffic "
    };
    let inner = panel(frame, area, title);
    let [summary, up, down] = Layout::vertical([
        Constraint::Length(inner.height.min(3)),
        Constraint::Fill(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let lines = [
        Line::raw(format!(
            "↑ {}/s  ↓ {}/s",
            bytes(runtime.traffic.up),
            bytes(runtime.traffic.down)
        )),
        Line::raw(format!(
            "Total  ↑ {}  ↓ {}",
            bytes(runtime.total_up),
            bytes(runtime.total_down)
        )),
        Line::raw(format!(
            "{} active connections",
            runtime.connections.active()
        )),
    ];
    frame.render_widget(Paragraph::new(Vec::from(lines)), summary);
    let upload = newest_samples(&runtime.up, up.width);
    let download = newest_samples(&runtime.down, down.width);
    frame.render_widget(
        Sparkline::default()
            .style(Style::default().fg(Color::Green))
            .data(&upload),
        up,
    );
    frame.render_widget(
        Sparkline::default()
            .style(Style::default().fg(Color::Cyan))
            .data(&download),
        down,
    );
}

fn newest_samples(samples: &VecDeque<u64>, width: u16) -> Vec<u64> {
    let first = samples.len().saturating_sub(usize::from(width));
    samples.iter().skip(first).copied().collect()
}

pub(super) fn selected(is_selected: bool) -> Style {
    if is_selected {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    }
}

pub(super) fn bytes(value: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut amount = value as f64;
    let mut units = UNITS.iter();
    let mut unit = units.next().unwrap_or(&"B");
    for next in units {
        if amount < 1024.0 {
            break;
        }
        amount /= 1024.0;
        unit = next;
    }
    if *unit == "B" {
        format!("{value} B")
    } else {
        format!("{amount:.1} {unit}")
    }
}

pub(super) fn log_color(level: &str) -> Color {
    match level {
        "debug" | "trace" => Color::DarkGray,
        "info" => Color::Cyan,
        "warning" | "warn" => Color::Yellow,
        "error" | "fatal" | "panic" => Color::Red,
        _ => Color::Reset,
    }
}

pub(super) fn normalized_level(level: &str) -> &str {
    match level {
        "trace" => "debug",
        "warn" => "warning",
        "fatal" | "panic" => "error",
        level => level,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn fuzzy_proxy_search_accepts_subsequences_only_in_order() {
        assert!(fuzzy_match("united kingdom", "uk"));
        assert!(!fuzzy_match("united kingdom", "ku"));
        assert!(fuzzy_match("测试线路", "测路"));
    }

    #[test]
    fn selection_stays_visible_at_list_end() {
        let mut cursor = Cursor::default();
        cursor.key(KeyCode::Char('G'), 9);
        assert_eq!(cursor.window(9, 3), 6..9);
        assert_eq!(cursor.window(1, 1), 0..1);
        assert_eq!(cursor.index, 0);
    }

    #[test]
    fn rates_have_bounded_history() {
        let mut data = VecDeque::new();
        for index in 0..=TRAFFIC_SAMPLES {
            sample(&mut data, index as u64);
        }
        assert_eq!(data.len(), TRAFFIC_SAMPLES);
        assert_eq!(data.front(), Some(&1));
    }

    #[test]
    fn narrow_graph_displays_latest_rates_in_order() {
        let samples = VecDeque::from([1, 2, 3, 4, 5]);
        assert_eq!(newest_samples(&samples, 2), [4, 5]);
        assert!(newest_samples(&samples, 0).is_empty());
    }

    #[test]
    fn click_switches_the_displayed_node_after_a_runtime_reorder() {
        let node = |name: &str| Node {
            name: name.into(),
            kind: "Direct".into(),
            delay: None,
        };
        let mut runtime = Runtime::default();
        runtime.event(Event::Groups(vec![Group {
            name: "strategy".into(),
            kind: "Selector".into(),
            current: "first".into(),
            nodes: vec![node("second"), node("first")],
        }]));
        let result = runtime.click(Hit::Node {
            group: "strategy".into(),
            node: "first".into(),
        });
        assert!(
            matches!(result, Action::Runtime(Command::Select { group, node }) if group == "strategy" && node == "first")
        );
    }

    fn connection(id: &str, host: &str, upload: u64) -> Connection {
        let mut value = Connection {
            id: id.into(),
            upload,
            ..Connection::default()
        };
        value.metadata.host = host.into();
        value
    }

    fn snapshot(connections: Vec<Connection>) -> Connections {
        Connections {
            connections,
            ..Connections::default()
        }
    }

    #[test]
    fn connection_rates_use_timestamp_and_id_and_discard_previous_session_counters() {
        let mut view = ConnectionView::default();
        let time = Instant::now();
        view.update(
            snapshot(vec![
                connection("a", "a.example.test", 10_000),
                connection("b", "b.example.test", 13_000),
                connection("c", "c.example.test", 50),
            ]),
            time,
        );
        assert!(view.shown.rates.iter().all(Option::is_none));

        view.update(
            snapshot(vec![
                connection("b", "b.example.test", 13_000),
                connection("a", "a.example.test", 12_000),
                connection("c", "c.example.test", 12),
                connection("d", "d.example.test", 90),
            ]),
            time + Duration::from_secs(2),
        );
        assert_eq!(
            view.shown.rates,
            [
                Some(Rate { up: 0, down: 0 }),
                Some(Rate { up: 1000, down: 0 }),
                None,
                None,
            ]
        );
        view.sort = ConnectionSort::Rate;
        view.rebuild_order(None);
        assert_eq!(view.order, [1, 0, 2, 3]);
        view.reset_rates();
        view.update(
            snapshot(vec![connection("a", "a.example.test", 30_000)]),
            time + Duration::from_secs(3),
        );
        assert_eq!(view.shown.rates, [None]);
    }

    #[test]
    fn connection_sort_retains_selection_and_updates_cached_rule_and_host_order() {
        let mut view = ConnectionView::default();
        let mut z = connection("z", "z.example.test", 100);
        z.rule = "Alpha".into();
        let mut a = connection("a", "a.example.test", 900);
        a.rule = "zulu".into();
        view.update(snapshot(vec![z, a]), Instant::now());

        assert_eq!(view.selected().unwrap().id, "z");
        view.key(KeyCode::Char('s')); // total
        assert_eq!(view.order, [1, 0]);
        assert_eq!(view.selected().unwrap().id, "z");
        for _ in 0..3 {
            view.key(KeyCode::Char('s')); // age, rate, rule
        }
        assert!(view.sort == ConnectionSort::Rule);
        assert_eq!(view.order, [0, 1]);
        view.key(KeyCode::Char('s'));
        assert!(view.sort == ConnectionSort::Target);
        assert_eq!(view.order, [1, 0]);
        assert_eq!(view.selected().unwrap().id, "z");
    }

    #[test]
    fn filtered_confirmation_freezes_matching_ids_and_requires_a_query() {
        let mut view = ConnectionView::default();
        let time = Instant::now();
        view.update(
            snapshot(vec![
                connection("first", "a.example.test", 0),
                connection("second", "b.example.test", 0),
            ]),
            time,
        );
        assert!(!view.can_disconnect_filtered());
        assert!(matches!(view.key(KeyCode::Char('D')), Action::Continue));
        for ch in "z".chars() {
            view.search_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(matches!(view.key(KeyCode::Char('D')), Action::Continue));
        view.key(KeyCode::Esc);
        for ch in "a.ex".chars() {
            view.search_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let confirm = view.key(KeyCode::Char('D'));
        view.update(
            snapshot(vec![connection("new", "a.example.test", 0)]),
            time + Duration::from_secs(1),
        );
        assert!(matches!(
            confirm,
            Action::ConfirmOwned(message, Command::DisconnectMany(ids))
            if message.contains("1") && ids == ["first"]
        ));
    }

    #[test]
    fn proxy_render_distinguishes_results_and_keeps_real_action_ids_under_masking() {
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        let mut runtime = Runtime {
            privacy: true,
            ..Runtime::default()
        };
        let names = [
            "host.example.test",
            "timed.example.test",
            "failed.example.test",
        ];
        runtime.event(Event::Groups(vec![Group {
            name: "main".into(),
            current: names[0].into(),
            kind: "Selector".into(),
            nodes: names
                .iter()
                .map(|name| Node {
                    name: (*name).into(),
                    kind: "Direct".into(),
                    delay: None,
                })
                .collect(),
        }]));
        runtime.event(Event::Delays(vec![
            (names[0].into(), DelayResult::Measured(27)),
            (names[1].into(), DelayResult::TimedOut),
            (names[2].into(), DelayResult::Failed),
        ]));
        runtime.event(Event::DelayProgress(Some((1, 3))));
        assert_eq!(
            runtime.latency_status().as_deref(),
            Some("Testing latency… 1/3")
        );
        let mut hits = HitMap::default();
        terminal
            .draw(|frame| {
                draw_proxies(
                    frame,
                    frame.area(),
                    &mut runtime,
                    &mut hits,
                    KernelState::Stopped,
                );
            })
            .unwrap();
        let image: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(image.contains('★'));
        assert!(image.contains("27 ms"));
        assert!(image.contains("timeout"));
        assert!(image.contains("API error"));
        assert!(!image.contains("example.test"));
        assert!(
            hits.0
                .iter()
                .any(|(_, hit)| matches!(hit, Hit::Node { node, .. } if node == names[0]))
        );
    }
}
