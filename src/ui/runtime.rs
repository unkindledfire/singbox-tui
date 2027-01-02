use super::actions::Id;
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    ops::Range,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Row, Sparkline, Table},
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
    design::{EmptyState, Theme, focus_row, panel, titled_panel},
    view::{centered, column, elide, wrapped_lines},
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
    pub(super) outbound_counts: Option<(usize, Vec<(String, usize)>)>,
    pub privacy: bool,
    delay_progress: Option<(usize, usize)>,
    delays: HashMap<String, DelayResult>,
}

impl Runtime {
    pub fn event(&mut self, event: Event) -> Option<(NoticeLevel, String)> {
        match event {
            Event::Reset { controller } => {
                let mut view = std::mem::take(&mut self.proxies);
                while let Some(parent) = view.parents.pop() {
                    view.search = parent.search;
                }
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
                if let Some(old_group) = old_group {
                    if let Some(index) = self.group_index(&old_group) {
                        self.proxies.group.index = index;
                    } else if self.restore_parent_group() {
                        return None;
                    }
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
                self.outbound_counts = Some(count_outbounds(&connections, &self.groups));
                self.connections.update(connections, received_at);
            }
            Event::Rules(rules) => self.rules = rules,
            Event::RulesUnavailable => self.rules.clear(),
            Event::Busy(busy) => self.busy = busy,
            Event::Notice(result) => {
                return Some(match result {
                    Ok(()) => (NoticeLevel::Info, "Runtime action completed".into()),
                    Err(error) => (NoticeLevel::Error, error),
                });
            }
            Event::Log(_) | Event::LogHealth(_) => return None,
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
            Some(Health::Connecting) => Some(("Connecting to API…", Theme::WARN)),
            Some(Health::Online) => Some(("Online", Theme::OK)),
            Some(Health::Reconnecting) => Some(("Reconnecting...", Theme::WARN)),
            Some(Health::Unauthorized) => Some(("API unauthorized", Theme::ERROR)),
        }
    }

    fn empty_data_hint(&self, state: KernelState) -> Option<&'static str> {
        match state {
            KernelState::Stopped | KernelState::Failed => None,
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

    pub(super) fn group(&self) -> Option<&Group> {
        self.groups.get(self.proxies.group.index)
    }

    fn group_index(&self, name: &str) -> Option<usize> {
        self.groups.iter().position(|group| group.name == name)
    }

    fn open_group_index(&self) -> Option<usize> {
        let node = self.node()?;
        if self.group()?.name == node.name
            || self
                .proxies
                .parents
                .iter()
                .any(|parent| parent.name == node.name)
        {
            return None;
        }
        self.group_index(&node.name)
    }

    pub(super) fn can_open_group(&self) -> bool {
        self.proxies.focus_nodes && self.open_group_index().is_some()
    }

    pub(super) fn in_nested_group(&self) -> bool {
        !self.proxies.parents.is_empty()
    }

    fn restore_parent_group(&mut self) -> bool {
        while let Some(parent) = self.proxies.parents.pop() {
            self.proxies.search = parent.search;
            if let Some(index) = self.group_index(&parent.name) {
                self.proxies.group.index = index;
                self.proxies.node = parent.cursor;
                self.restore_node(Some(parent.selected_node));
                return true;
            }
        }
        false
    }

    pub(super) fn outbound_chain(&self) -> Option<String> {
        let mut chain = Vec::new();
        let mut current = "proxy".to_owned();
        for _ in 0..self.groups.len().saturating_add(1) {
            chain.push(current.clone());
            let Some(group) = self
                .groups
                .iter()
                .find(|group| group.name.eq_ignore_ascii_case(&current))
            else {
                break;
            };
            if group.current.is_empty()
                || chain
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&group.current))
            {
                break;
            }
            current = group.current.clone();
        }
        (!chain.is_empty()
            && self
                .groups
                .iter()
                .any(|group| group.name.eq_ignore_ascii_case("proxy")))
        .then(|| chain.join(" → "))
    }

    pub(super) fn node(&self) -> Option<&Node> {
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
            KeyCode::Left if self.restore_parent_group() => (),
            KeyCode::Left => self.proxies.focus_nodes = false,
            KeyCode::Right if !self.proxies.focus_nodes => self.proxies.focus_nodes = true,
            KeyCode::Right => {
                if let Some(index) = self.open_group_index() {
                    let parent = ParentGroup {
                        name: self.group().expect("group is selected").name.clone(),
                        selected_node: self.groups[index].name.clone(),
                        cursor: std::mem::take(&mut self.proxies.node),
                        search: std::mem::take(&mut self.proxies.search),
                    };
                    self.proxies.parents.push(parent);
                    self.proxies.group.index = index;
                    self.restore_node(None);
                }
            }
            KeyCode::Char('/') => self.proxies.search.active = true,
            KeyCode::Esc => {
                self.proxies.search.clear();
                self.proxies.node = Cursor::default();
                self.restore_node(None);
            }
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

    pub(super) fn proxy_action(&mut self, id: Id) -> Action {
        match id {
            Id::SortNodes => {
                let old = self.node().map(|node| node.name.clone());
                self.proxies.sort = self.proxies.sort.next();
                self.restore_node(old);
            }
            Id::SelectNode if !self.proxies.focus_nodes => self.proxies.focus_nodes = true,
            Id::SelectNode => return self.select(),
            Id::TestNode => {
                if let Some(node) = self.node() {
                    return Action::Runtime(Command::Delay {
                        nodes: vec![node.name.clone()],
                    });
                }
            }
            Id::TestGroup => {
                if let Some(group) = self.group() {
                    return Action::Confirm(
                        format!(
                            "Test group {} ({} nodes)?",
                            display_label(&group.name, self.privacy),
                            group.nodes.len()
                        ),
                        Command::Delay {
                            nodes: group.nodes.iter().map(|node| node.name.clone()).collect(),
                        },
                    );
                }
            }
            _ => unreachable!("expected proxy action"),
        }
        Action::Continue
    }

    pub fn click(&mut self, hit: Hit) -> Action {
        match hit {
            Hit::Group(name) => {
                let Some(index) = self.group_index(&name) else {
                    return Action::Continue;
                };
                while let Some(parent) = self.proxies.parents.pop() {
                    self.proxies.search = parent.search;
                }
                if self.proxies.group.index != index {
                    self.proxies.group.index = index;
                    self.proxies.node = Cursor::default();
                }
                self.restore_node(None);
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
    parents: Vec<ParentGroup>,
}

struct ParentGroup {
    name: String,
    selected_node: String,
    cursor: Cursor,
    search: Search,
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
            Self::Default => "Kernel",
            Self::Delay => "Delay",
            Self::Name => "Name",
        }
    }
}

#[derive(Clone, Default)]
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
    detail: Option<ConnectionDetail>,
}

struct ConnectionDetail {
    connection: Connection,
    scroll: usize,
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
            Self::Default => "Default",
            Self::Traffic => "Traffic",
            Self::Duration => "Age",
            Self::Rate => "Rate",
            Self::Rule => "Rule",
            Self::Target => "Destination",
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

    pub(super) fn selected(&self) -> Option<&Connection> {
        let index = *self.order.get(self.cursor.index)?;
        self.shown.snapshot.connections.get(index)
    }

    pub(super) fn is_active(&self, id: &str) -> bool {
        self.pending
            .as_ref()
            .unwrap_or(&self.shown)
            .snapshot
            .connections
            .iter()
            .any(|c| c.id == id)
    }

    pub(super) fn retain_active(&self, ids: &mut Vec<String>) {
        let current = self.pending.as_ref().unwrap_or(&self.shown);
        let active: std::collections::HashSet<_> =
            current.snapshot.connections.iter().map(|c| &c.id).collect();
        ids.retain(|id| active.contains(id));
    }

    pub(super) fn active(&self) -> usize {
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

    pub(super) fn has_connections(&self) -> bool {
        self.active() > 0
    }

    pub(super) fn can_disconnect_filtered(&self) -> bool {
        self.order
            .iter()
            .any(|&index| !self.shown.snapshot.connections[index].id.is_empty())
    }

    pub fn key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Enter => {
                self.detail = self.selected().cloned().map(|connection| ConnectionDetail {
                    connection,
                    scroll: 0,
                });
            }
            KeyCode::Char('/') => self.search.active = true,
            KeyCode::Esc => {
                self.search.clear();
                self.cursor = Cursor::default();
                self.rebuild_order(None);
            }
            code => self.cursor.key(code, self.order.len()),
        }
        Action::Continue
    }

    pub(super) fn detail_open(&self) -> bool {
        self.detail.is_some()
    }

    pub(super) fn detail_key(&mut self, code: KeyCode) -> Action {
        if matches!(code, KeyCode::Esc | KeyCode::Enter) {
            self.detail = None;
        } else if let Some(detail) = &mut self.detail {
            match code {
                KeyCode::Down | KeyCode::Char('j') => {
                    detail.scroll = detail.scroll.saturating_add(1)
                }
                KeyCode::Up | KeyCode::Char('k') => detail.scroll = detail.scroll.saturating_sub(1),
                KeyCode::PageDown => detail.scroll = detail.scroll.saturating_add(10),
                KeyCode::PageUp => detail.scroll = detail.scroll.saturating_sub(10),
                KeyCode::Home | KeyCode::Char('g') => detail.scroll = 0,
                KeyCode::End | KeyCode::Char('G') => detail.scroll = usize::MAX,
                _ => (),
            }
        }
        Action::Continue
    }

    pub(super) fn action(&mut self, id: Id, private: bool) -> Action {
        match id {
            Id::SortConnections => {
                let before = self.selected().map(|connection| connection.id.clone());
                self.sort = self.sort.next();
                self.rebuild_order(before);
            }
            Id::PauseConnections => {
                self.paused = !self.paused;
                if !self.paused
                    && let Some(pending) = self.pending.take()
                {
                    self.replace_shown(pending);
                }
            }
            Id::Disconnect => {
                if let Some(connection) = self.selected().filter(|c| !c.id.is_empty()) {
                    return Action::Confirm(
                        format!(
                            "Disconnect {}?",
                            elide(&display_target(connection, private), 48)
                        ),
                        Command::Disconnect(Some(connection.id.clone())),
                    );
                }
            }
            Id::DisconnectAll | Id::DisconnectFiltered => {
                let all = id == Id::DisconnectAll || self.search.query.trim().is_empty();
                let mut seen = std::collections::HashSet::new();
                let connections = &self.shown.snapshot.connections;
                let unique = |index: usize| {
                    let id = &connections[index].id;
                    (!id.is_empty() && seen.insert(id)).then(|| id.clone())
                };
                let ids: Vec<_> = if all {
                    (0..connections.len()).filter_map(unique).collect()
                } else {
                    self.order.iter().copied().filter_map(unique).collect()
                };
                if ids.is_empty() {
                    return Action::Continue;
                }
                let label = if ids.len() == 1 {
                    "connection"
                } else {
                    "connections"
                };
                return Action::Confirm(
                    format!(
                        "Disconnect {} {} {label}?",
                        if all { "ALL" } else { "matching" },
                        ids.len()
                    ),
                    Command::DisconnectMany(ids),
                );
            }

            _ => unreachable!("expected connection action"),
        }
        Action::Continue
    }
}

fn target(connection: &Connection) -> String {
    let metadata = &connection.metadata;
    let host = [metadata.host.trim(), metadata.sniff_host.trim()]
        .into_iter()
        .find(|host| !host.is_empty() && host.trim_matches(['[', ']']).parse::<IpAddr>().is_err())
        .or_else(|| {
            [metadata.host.trim(), metadata.destination_ip.trim()]
                .into_iter()
                .find(|host| !host.is_empty())
        })
        .unwrap_or_default();
    endpoint(host, &metadata.destination_port)
}

fn endpoint(host: &str, port: &str) -> String {
    if host.is_empty() || port.is_empty() {
        host.to_owned()
    } else if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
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

fn show_sensitive(value: &str, private: bool) -> String {
    if value.is_empty() {
        "—".into()
    } else if private {
        crate::privacy::HIDDEN.into()
    } else {
        display_text(value)
    }
}

fn connection_age(started: Option<time::OffsetDateTime>, now: time::OffsetDateTime) -> String {
    let Some(started) = started else {
        return "—".into();
    };
    let secs = (now - started).whole_seconds().max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m{:02}s", secs / 60, secs % 60),
        3600..86400 => format!("{}h{:02}m", secs / 3600, secs / 60 % 60),
        _ => format!("{}d{}h", secs / 86400, secs / 3600 % 24),
    }
}

fn draw_connection_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    detail: &mut ConnectionDetail,
    private: bool,
) {
    let rect = centered(
        area,
        area.width.saturating_sub(2).min(94),
        area.height.saturating_sub(2).min(22),
    );
    if rect.width < 12 || rect.height < 4 {
        return;
    }
    frame.render_widget(Clear, rect);
    let inner = titled_panel(
        frame,
        rect,
        " Connection details ",
        true,
        Line::styled(" ↑↓ Scroll · Esc Close ", Theme::MUTED),
    );
    let connection = &detail.connection;
    let meta = &connection.metadata;
    let time = connection
        .started
        .and_then(|time| {
            time.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "—".into());
    let rule = if connection.rule.is_empty() {
        "—".into()
    } else if connection.rule_payload.is_empty() {
        display_text(&connection.rule)
    } else {
        format!(
            "{} · {}",
            display_text(&connection.rule),
            show_sensitive(&connection.rule_payload, private)
        )
    };
    let fields = [
        ("Destination", show_sensitive(&target(connection), private)),
        (
            "IP",
            show_sensitive(
                &endpoint(&meta.destination_ip, &meta.destination_port),
                private,
            ),
        ),
        (
            "Source",
            show_sensitive(&endpoint(&meta.source_ip, &meta.source_port), private),
        ),
        ("Network", show_sensitive(&meta.network, false)),
        ("Process", show_sensitive(&meta.process, private)),
        ("Process path", show_sensitive(&meta.process_path, private)),
        ("Rule", rule),
        (
            "Full chain",
            show_sensitive(&connection.chains.join(" → "), private),
        ),
        ("Start time", time),
        (
            "Age",
            connection_age(connection.started, time::OffsetDateTime::now_utc()),
        ),
    ];
    let indent = 14u16.min(inner.width / 2);
    let text_width = inner.width.saturating_sub(indent).max(1);
    let mut lines = Vec::new();
    for (label, value) in fields {
        for (row, line) in wrapped_lines(&value, text_width, usize::MAX)
            .into_iter()
            .enumerate()
        {
            lines.push(Line::from(vec![
                Span::styled(
                    column(if row == 0 { label } else { "" }, indent),
                    Theme::LABEL,
                ),
                Span::raw(line),
            ]));
        }
    }
    detail.scroll = detail
        .scroll
        .min(lines.len().saturating_sub(usize::from(inner.height)));
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(detail.scroll)
                .take(usize::from(inner.height))
                .collect::<Vec<_>>(),
        ),
        inner,
    );
}

pub(super) fn draw_proxies(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
) -> bool {
    if matches!(state, KernelState::Stopped | KernelState::Failed) {
        let inner = panel(frame, area, " Proxies ");
        EmptyState::stopped("Start sing-box to view strategy groups and nodes.").draw(frame, inner);
        return false;
    }

    let group_hint = runtime
        .empty_data_hint(state)
        .unwrap_or(if runtime.groups_loaded {
            "No strategy groups were reported."
        } else {
            "Waiting for strategy groups…"
        });
    let (groups, nodes) = if area.width >= 52 {
        let [groups, nodes] =
            Layout::horizontal([Constraint::Percentage(34), Constraint::Min(0)]).areas(area);
        (groups, nodes)
    } else if runtime.proxies.focus_nodes {
        (Rect::default(), area)
    } else {
        (area, Rect::default())
    };
    if !groups.is_empty() {
        draw_groups(frame, groups, runtime, hits, group_hint);
    }
    if nodes.is_empty() {
        return !runtime.proxies.order.is_empty();
    }
    draw_nodes(frame, nodes, runtime, hits, group_hint)
}

fn draw_groups(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    hint: &str,
) {
    let focused = !runtime.proxies.focus_nodes && !runtime.groups.is_empty();
    let title = if runtime.stale() && area.width >= 22 {
        " Groups · stale "
    } else {
        " Groups "
    };
    let right = Line::styled(
        list_position(runtime.proxies.group.index, runtime.groups.len()),
        Theme::MUTED,
    );
    let inner = titled_panel(frame, area, title, focused, right);
    if runtime.groups.is_empty() {
        EmptyState::new("No groups", hint, None).draw(frame, inner);
        return;
    }

    let rows_per_group = if inner.height >= 2 { 2 } else { 1 };
    let range = runtime
        .proxies
        .group
        .window(runtime.groups.len(), inner.height / rows_per_group);
    for (row, index) in range.enumerate() {
        let group = &runtime.groups[index];
        let active = index == runtime.proxies.group.index;
        let row = row * usize::from(rows_per_group);
        let rect = Rect::new(inner.x, inner.y + row as u16, inner.width, rows_per_group);
        hits.0.push((rect, Hit::Group(group.name.clone())));
        let marker = if active { "▎ " } else { "  " };
        let style = focus_row(active, focused);
        let width = inner.width.saturating_sub(2);
        let name = display_label(&group.name, runtime.privacy);
        frame.render_widget(
            Line::from(vec![
                Span::styled(marker, Theme::ACCENT),
                Span::raw(column(&name, width)),
            ])
            .style(style),
            Rect { height: 1, ..rect },
        );
        if rows_per_group == 2 {
            let current = if group.current.is_empty() {
                "—".into()
            } else {
                display_label(&group.current, runtime.privacy)
            };
            frame.render_widget(
                Line::from(vec![
                    Span::styled(marker, Theme::ACCENT),
                    Span::styled(column(&current, width), Theme::MUTED),
                ])
                .style(style),
                Rect {
                    y: rect.y + 1,
                    height: 1,
                    ..rect
                },
            );
        }
    }
}

fn draw_nodes(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    hint: &str,
) -> bool {
    let focused = runtime.proxies.focus_nodes && !runtime.groups.is_empty();
    let count = runtime.proxies.order.len();
    let (nodes, groups) = (0..count).filter_map(|index| runtime.node_at(index)).fold(
        (0, 0),
        |(nodes, groups), node| {
            if node.is_group() {
                (nodes, groups + 1)
            } else if node.is_builtin() || node.kind.is_empty() {
                (nodes, groups)
            } else {
                (nodes + 1, groups)
            }
        },
    );
    let position = list_position(runtime.proxies.node.index, count);
    let plain_title = if count == nodes {
        format!(" Nodes ({nodes}) ")
    } else {
        format!(" Nodes {nodes} · Groups {groups} ")
    };
    let mut title = if runtime.stale() {
        format!("{} · stale ", plain_title.trim_end())
    } else {
        plain_title.clone()
    };
    let available = area.width.saturating_sub(if focused { 5 } else { 3 });
    if title.cell_width() + position.cell_width() > available {
        title = plain_title;
    }
    if title.cell_width() + position.cell_width() > available {
        title = " Nodes ".into();
    }
    let sort = format!(" Sort: {} ·{position}", runtime.proxies.sort.label());
    let right = Line::styled(
        if title.cell_width() + sort.cell_width() <= available {
            sort
        } else {
            position
        },
        Theme::MUTED,
    );
    let inner = titled_panel(frame, area, title, focused, right);
    if count == 0 {
        let (title, reason) = match runtime.group() {
            Some(group) if !group.nodes.is_empty() => {
                ("No matching nodes", "Try a different search.")
            }
            Some(_) => ("No nodes in group", "Choose another strategy group."),
            None => ("No nodes", hint),
        };
        EmptyState::new(title, reason, None).draw(frame, inner);
        return false;
    }

    let header_height = u16::from(inner.height >= 2);
    let mut cursor = std::mem::take(&mut runtime.proxies.node);
    let range = cursor.window(count, inner.height.saturating_sub(header_height));
    let protocol_width = if inner.width >= 30 { 13 } else { 0 };
    let delay_width = if inner.width >= 15 { 10 } else { 0 };
    let name_width = inner.width.saturating_sub(protocol_width + delay_width);
    if header_height > 0 {
        let mut header = column("      Member", name_width);
        if protocol_width > 0 {
            header.push_str(&column("Protocol", protocol_width));
        }
        if delay_width > 0 {
            header.push_str(&column("Delay", delay_width));
        }
        frame.render_widget(
            Line::styled(header, Theme::MUTED),
            Rect { height: 1, ..inner },
        );
    }
    let group = runtime.group();
    for (row, index) in range.enumerate() {
        let (Some(group), Some(node)) = (group, runtime.node_at(index)) else {
            continue;
        };
        let row = row + usize::from(header_height);
        hits.row(
            inner,
            row,
            Hit::Node {
                group: group.name.clone(),
                node: node.name.clone(),
            },
        );

        let current = group.current == node.name;
        let fastest = runtime.proxies.fastest == runtime.proxies.order.get(index).copied();
        let name = display_label(&node.name, runtime.privacy);
        let (role, role_color) = if node.is_group() {
            ("▸", Theme::ACCENT)
        } else if node.is_builtin() {
            ("–", Theme::MUTED)
        } else if node.kind.is_empty() {
            ("?", Theme::WARN)
        } else {
            ("·", Theme::LABEL)
        };
        let mut spans = vec![
            Span::styled(if current { "●" } else { " " }, Theme::OK),
            Span::styled(if fastest { "★" } else { " " }, Theme::WARN),
            Span::raw(" "),
            Span::styled(role, role_color),
            Span::raw(" "),
            Span::raw(column(&name, name_width.saturating_sub(6))),
            Span::raw(" "),
        ];
        if protocol_width > 0 {
            let protocol = display_label(&node.kind, runtime.privacy);
            spans.push(Span::styled(column(&protocol, protocol_width), role_color));
        }
        if delay_width > 0 {
            let (badge, color) = match runtime.delay(node) {
                Some(DelayResult::Measured(delay)) => {
                    let color = match delay {
                        0..200 => Theme::OK,
                        200..500 => Theme::WARN,
                        _ => Theme::ERROR,
                    };
                    let value = if delay >= 1_000_000 {
                        "≥1000 s".into()
                    } else {
                        format!("{delay} ms")
                    };
                    (value, color)
                }
                Some(DelayResult::TimedOut) => ("timeout".into(), Theme::ERROR),
                Some(DelayResult::Failed) => ("API error".into(), Theme::ERROR),
                None => ("—".into(), Theme::MUTED),
            };
            spans.push(Span::styled(column(&badge, delay_width), color));
        }
        let rect = Rect::new(inner.x, inner.y + row as u16, inner.width, 1);
        frame
            .buffer_mut()
            .set_style(rect, focus_row(index == cursor.index, focused));
        frame.render_widget(Line::from(spans), rect);
    }
    runtime.proxies.node = cursor;
    true
}

fn list_position(index: usize, len: usize) -> String {
    let selected = index.saturating_add(1).min(len);
    format!(" {selected}/{len} ")
}

pub(super) fn draw_connections(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
    lan: bool,
) -> bool {
    if matches!(state, KernelState::Stopped | KernelState::Failed) {
        runtime.connections.detail = None;
        let inner = panel(frame, area, " Connections ");
        EmptyState::stopped("Start sing-box to view live connections.").draw(frame, inner);
        return false;
    }
    let empty_data = runtime.empty_data_hint(state);
    let live =
        matches!(state, KernelState::Running { .. }) && runtime.health == Some(Health::Online);
    let view = &mut runtime.connections;
    let snapshot = &view.shown.snapshot;
    let latest = &view.pending.as_ref().unwrap_or(&view.shown).snapshot;
    let total = bytes(latest.upload_total.saturating_add(latest.download_total));
    let (status, status_color) = if view.paused {
        ("PAUSED", Theme::WARN)
    } else if live {
        ("LIVE", Theme::OK)
    } else if view.received {
        ("STALE", Theme::WARN)
    } else {
        ("WAITING", Theme::MUTED)
    };
    let count = latest.connections.len();
    let summary = format!(" {count} open · {total} total · ");
    let right = Line::from(vec![
        Span::styled(summary, Theme::LABEL),
        Span::styled(format!("{status} "), status_color),
    ]);
    let title = if area.width >= 66 {
        format!(" Connections · Sort: {} ", view.sort.label())
    } else {
        " Connections ".into()
    };
    let inner = titled_panel(frame, area, title, !view.order.is_empty(), right);
    let mut cursor = std::mem::take(&mut view.cursor);
    let range = cursor.window(view.order.len(), inner.height.saturating_sub(1));
    let has_connections = !view.order.is_empty();
    if !has_connections {
        let (title, reason) = if !snapshot.connections.is_empty() {
            ("No matching connections", "Try a different search.")
        } else if view.paused {
            ("Updates paused", "Resume to see the latest connections.")
        } else if let Some(hint) = empty_data {
            ("Connections unavailable", hint)
        } else if view.received {
            ("No active connections", "New connections will appear here.")
        } else {
            (
                "Waiting for connections",
                "Listening for a snapshot from sing-box.",
            )
        };
        EmptyState::new(title, reason, view.paused.then_some(("Space", "Resume")))
            .draw(frame, inner);
    } else {
        let columns = connection_columns(inner.width, lan);
        let show_rate = view.sort == ConnectionSort::Rate;
        let now = time::OffsetDateTime::now_utc();
        let values: Vec<Vec<_>> = range
            .clone()
            .enumerate()
            .map(|(row, index)| {
                let source = view.order[index];
                let item = &view.shown.snapshot.connections[source];
                if view.detail.is_none() {
                    hits.row(inner, row + 1, Hit::Connection(item.id.clone()));
                }
                columns
                    .iter()
                    .map(|column| {
                        column.value(
                            item,
                            show_rate,
                            view.shown.rates[source],
                            now,
                            runtime.privacy,
                        )
                    })
                    .collect()
            })
            .collect();
        let widths = connection_widths(inner.width, &columns, &values, show_rate);
        let table_rows = range
            .zip(values)
            .map(|(index, values)| {
                let chain = &view.shown.snapshot.connections[view.order[index]].chains;
                Row::new(values.into_iter().zip(&widths).zip(&columns).map(
                    |((value, &width), column)| {
                        if *column == ConnectionColumn::Chain {
                            elide_chain(&value, width, chain, &runtime.groups)
                        } else {
                            elide(&value, width)
                        }
                    },
                ))
                .style(focus_row(index == cursor.index, true))
            })
            .collect::<Vec<_>>();
        let header = columns
            .iter()
            .zip(&widths)
            .map(|(column, &width)| elide(column.title(show_rate), width));
        frame.render_widget(
            Table::new(table_rows, widths.iter().copied().map(Constraint::Length))
                .column_spacing(1)
                .header(Row::new(header).style(Style::default().fg(Theme::MUTED))),
            inner,
        );
    }
    view.cursor = cursor;
    if let Some(detail) = &mut view.detail {
        draw_connection_detail(frame, area, detail, runtime.privacy);
    }
    has_connections
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ConnectionColumn {
    Destination,
    Source,
    Network,
    Rule,
    Chain,
    Up,
    Down,
    Age,
}

impl ConnectionColumn {
    fn title(self, rate: bool) -> &'static str {
        match self {
            Self::Destination => "Destination",
            Self::Source => "Source",
            Self::Network => "Net",
            Self::Rule => "Rule",
            Self::Chain => "Chain",
            Self::Up if rate => "Up/s",
            Self::Down if rate => "Down/s",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Age => "Age",
        }
    }

    fn value(
        self,
        item: &Connection,
        show_rate: bool,
        rate: Option<Rate>,
        now: time::OffsetDateTime,
        private: bool,
    ) -> String {
        match self {
            Self::Destination => display_target(item, private),
            Self::Source => show_sensitive(&item.metadata.source_ip, private),
            Self::Network => display_label(&item.metadata.network, private),
            Self::Rule => display_label(&format!("{} {}", item.rule, item.rule_payload), private),
            Self::Chain => display_label(&item.chains.join(" → "), private),
            Self::Up | Self::Down => {
                let up = self == Self::Up;
                if show_rate {
                    rate.map_or_else(
                        || "—".into(),
                        |rate| bytes(if up { rate.up } else { rate.down }),
                    )
                } else {
                    bytes(if up { item.upload } else { item.download })
                }
            }
            Self::Age => connection_age(item.started, now),
        }
    }

    fn min_width(self, rate: bool) -> u16 {
        let title = self.title(rate).cell_width();
        title.max(match self {
            Self::Destination => 12,
            Self::Chain => 10,
            Self::Up | Self::Down => 7,
            Self::Age => 6,
            _ => title,
        })
    }
}

fn connection_columns(width: u16, lan: bool) -> Vec<ConnectionColumn> {
    use ConnectionColumn::*;
    let mut columns = vec![Destination];
    if width >= 130 || (lan && width >= 70) {
        columns.push(Source);
    }
    if width >= 90 {
        columns.extend([Network, Rule]);
    }
    if width >= 27 {
        columns.push(Chain);
    }
    if width >= 48 {
        columns.extend([Up, Down]);
    }
    if width >= 70 {
        columns.push(Age);
    }
    columns
}

fn connection_widths(
    width: u16,
    columns: &[ConnectionColumn],
    rows: &[Vec<String>],
    rates: bool,
) -> Vec<u16> {
    use ConnectionColumn::*;
    let capacity = width.saturating_sub(columns.len().saturating_sub(1) as u16);
    let mut widths: Vec<_> = columns
        .iter()
        .map(|column| column.min_width(rates))
        .collect();
    if widths.len() == 1 {
        return vec![width];
    }
    let mut available = capacity.saturating_sub(widths.iter().sum());
    let desired: Vec<_> = columns
        .iter()
        .enumerate()
        .map(|(i, _)| {
            rows.iter()
                .map(|row| row[i].cell_width())
                .max()
                .unwrap_or(0)
        })
        .collect();
    // Fit counters and age, then give text columns room to display useful values.
    for (column, limit) in [
        (Up, 11),
        (Down, 11),
        (Age, 9),
        (Network, 5),
        (Destination, 25),
        (Source, 16),
        (Rule, 12),
        (Chain, u16::MAX),
        (Destination, u16::MAX),
        (Source, u16::MAX),
        (Rule, u16::MAX),
    ] {
        if let Some(index) = columns.iter().position(|item| *item == column) {
            let extra = desired[index]
                .min(limit)
                .saturating_sub(widths[index])
                .min(available);
            widths[index] += extra;
            available -= extra;
        }
    }
    widths
}

// Keep the dashboard independent of the Connections page filter and pause.
fn count_outbounds(frame: &Connections, groups: &[Group]) -> (usize, Vec<(String, usize)>) {
    let groups = groups
        .iter()
        .map(|g| g.name.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut counts = HashMap::new();
    for connection in &frame.connections {
        let chain = &connection.chains;
        let Some(first) = chain.first() else { continue };
        let leaf = chain
            .last()
            .filter(|last| groups.contains(first.as_str()) && !groups.contains(last.as_str()))
            .unwrap_or(first);
        *counts.entry(leaf).or_insert(0usize) += 1;
    }
    let mut rows: Vec<_> = counts
        .into_iter()
        .map(|(tag, count)| (display_text(tag), count))
        .collect();
    rows.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    (frame.connections.len(), rows)
}

fn elide_chain(value: &str, width: u16, chain: &[String], groups: &[Group]) -> String {
    if value.cell_width() <= width || width < 4 {
        return elide(value, width);
    }
    let is_group = |name: &String| groups.iter().any(|group| &group.name == name);
    // Sing-box reports the leaf first. Other controllers can put the outer group first.
    if chain.first().is_some_and(is_group) && !chain.last().is_some_and(is_group) {
        if let Some((_, last)) = value.rsplit_once(" → ") {
            return format!("… {}", elide(last, width - 2));
        }
    } else if let Some((first, _)) = value.split_once(" → ") {
        return format!("{} …", elide(first, width - 2));
    }
    elide(value, width)
}

pub(super) fn draw_traffic(frame: &mut Frame<'_>, area: Rect, runtime: &Runtime) {
    let title = if runtime.stale() {
        " Traffic · stale "
    } else {
        " Traffic "
    };
    let total = bytes(runtime.total_up.saturating_add(runtime.total_down));
    let inner = titled_panel(
        frame,
        area,
        title,
        false,
        Line::styled(format!(" Total {total} "), Theme::MUTED),
    );
    if inner.is_empty() {
        return;
    }
    let legend_height = u16::from(inner.height >= 2);
    let [up_label, upload, down_label, download] = Layout::vertical([
        Constraint::Length(legend_height),
        Constraint::Fill(1),
        Constraint::Length(legend_height),
        Constraint::Fill(1),
    ])
    .areas(inner);
    draw_rate_samples(frame, up_label, upload, "↑ Upload", Theme::OK, &runtime.up);
    draw_rate_samples(
        frame,
        down_label,
        download,
        "↓ Download",
        Theme::ACCENT,
        &runtime.down,
    );
}

fn draw_rate_samples(
    frame: &mut Frame<'_>,
    label: Rect,
    graph: Rect,
    title: &str,
    color: Color,
    values: &VecDeque<u64>,
) {
    let samples = newest_samples(values, graph.width);
    let peak = samples.iter().copied().max();
    if !label.is_empty() {
        let peak = peak.map_or_else(|| "—".to_owned(), |rate| format!("{}/s", bytes(rate)));
        frame.render_widget(
            Line::styled(elide(&format!("{title} · peak {peak}"), label.width), color),
            label,
        );
    }
    if graph.is_empty() || samples.is_empty() {
        return;
    }
    let len = samples.len() as u16;
    let rect = Rect {
        x: graph.right() - len,
        width: len,
        ..graph
    };
    let scale = peak.unwrap_or_default().max(64 * 1024);
    frame.render_widget(
        Sparkline::default()
            .style(Style::default().fg(color))
            .max(scale)
            .data(&samples),
        rect,
    );
}

fn newest_samples(samples: &VecDeque<u64>, width: u16) -> Vec<u64> {
    let first = samples.len().saturating_sub(usize::from(width));
    samples.iter().skip(first).copied().collect()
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
        "debug" | "trace" => Theme::MUTED,
        "info" => Theme::ACCENT,
        "warning" | "warn" => Theme::WARN,
        "error" | "fatal" | "panic" => Theme::ERROR,
        _ => Theme::TEXT,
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
    fn sparse_low_rates_render_against_the_right_edge_with_a_scale_floor() {
        use ratatui::symbols::bar;

        let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
        terminal
            .draw(|frame| {
                let values = VecDeque::from([4 * 1024, 16 * 1024]);
                draw_rate_samples(
                    frame,
                    Rect::new(0, 0, 40, 1),
                    Rect::new(0, 1, 40, 5),
                    "↑ Upload",
                    Theme::OK,
                    &values,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 5)].symbol(), " ");
        assert_eq!(buffer[(38, 5)].symbol(), bar::NINE_LEVELS.one_quarter);
        assert_eq!(buffer[(39, 5)].symbol(), bar::NINE_LEVELS.full);
        assert_eq!(buffer[(39, 1)].symbol(), " ");
    }

    #[test]
    fn nested_groups_keep_selection_and_restore_search_across_refresh() {
        let node = |name: &str, kind: &str| Node {
            name: name.into(),
            kind: kind.into(),
            delay: None,
        };
        let main = Group {
            name: "main".into(),
            current: "leaf".into(),
            kind: "Selector".into(),
            nodes: vec![node("leaf", "VLESS"), node("nested", "URLTest")],
        };
        let nested = Group {
            name: "nested".into(),
            current: "other".into(),
            kind: "URLTest".into(),
            nodes: vec![node("main", "Selector"), node("other", "Trojan")],
        };
        let mut runtime = Runtime::default();
        runtime.event(Event::Groups(vec![main.clone(), nested.clone()]));
        runtime.proxy_key(KeyCode::Right);
        runtime.proxy_search_key(KeyEvent::new(
            KeyCode::Char('n'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(matches!(
            runtime.proxy_action(Id::SelectNode),
            Action::Runtime(Command::Select { group, node }) if group == "main" && node == "nested"
        ));
        assert!(runtime.can_open_group());
        runtime.proxy_key(KeyCode::Right);
        assert!(runtime.in_nested_group());
        assert_eq!(runtime.group().unwrap().name, "nested");
        assert!(
            !runtime.can_open_group(),
            "parent must not create a browse cycle"
        );
        assert!(runtime.proxies.search.query.is_empty());
        runtime.event(Event::Groups(vec![nested, main.clone()]));
        assert_eq!(runtime.group().unwrap().name, "nested");
        runtime.proxy_key(KeyCode::Left);
        assert_eq!(runtime.group().unwrap().name, "main");
        assert_eq!(runtime.node().unwrap().name, "nested");
        assert_eq!(runtime.proxies.search.query, "n");
        runtime.proxy_key(KeyCode::Right);
        runtime.event(Event::Groups(vec![main]));
        assert!(!runtime.in_nested_group());
        assert_eq!(runtime.group().unwrap().name, "main");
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
    fn connection_prefers_domain_and_compact_age_spans() {
        let mut item = connection("first", "192.0.2.1", 0);
        item.metadata.sniff_host = "sniff.example.test".into();
        item.metadata.destination_port = "443".into();
        assert_eq!(target(&item), "sniff.example.test:443");
        item.metadata.host = "host.example.test".into();
        assert_eq!(target(&item), "host.example.test:443");
        item.metadata.host.clear();
        item.metadata.sniff_host.clear();
        item.metadata.destination_ip = "2001:db8::1".into();
        assert_eq!(target(&item), "[2001:db8::1]:443");
        let now = time::OffsetDateTime::UNIX_EPOCH;
        for (span, age) in [
            (45, "45s"),
            (2251, "37m31s"),
            (8100, "2h15m"),
            (93600, "1d2h"),
        ] {
            assert_eq!(
                connection_age(Some(now - time::Duration::seconds(span)), now),
                age
            );
        }
    }

    #[test]
    fn connection_detail_keeps_its_snapshot_and_masks_sensitive_data() {
        let mut view = ConnectionView::default();
        let mut first = connection("first", "destination.example.test", 0);
        first.metadata.source_ip = "192.0.2.42".into();
        first.metadata.process = "PrivateProcess".into();
        first.metadata.process_path = "/home/private/bin/PrivateProcess".into();
        first.chains = vec!["PrivateNode".into()];
        view.update(snapshot(vec![first]), Instant::now());
        view.key(KeyCode::Enter);
        view.update(
            snapshot(vec![connection("first", "replacement.example.test", 0)]),
            Instant::now(),
        );
        let detail = view.detail.as_mut().unwrap();
        assert_eq!(detail.connection.metadata.host, "destination.example.test");
        for (width, height) in [(80, 24), (120, 32), (160, 45)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for private in [false, true] {
                terminal
                    .draw(|frame| {
                        draw_connection_detail(frame, frame.area(), detail, private);
                    })
                    .unwrap();
                let image: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                for term in [
                    "destination.example.test",
                    "192.0.2.42",
                    "PrivateProcess",
                    "PrivateNode",
                ] {
                    assert_eq!(image.contains(term), !private, "{term} at {width}x{height}");
                }
            }
        }
        view.detail_key(KeyCode::Esc);
        assert!(!view.detail_open());
    }

    #[test]
    fn connection_columns_prioritize_chain_in_small_windows() {
        use ConnectionColumn::*;

        for (width, lan) in [(76, false), (76, true), (116, false), (156, false)] {
            let columns = connection_columns(width, lan);
            let rows = vec![
                columns
                    .iter()
                    .map(|column| match column {
                        Destination => "example.test".into(),
                        Chain => "proxy → auto → a-long-node-name".into(),
                        _ => String::new(),
                    })
                    .collect(),
            ];
            let widths = connection_widths(width, &columns, &rows, false);
            assert_eq!(columns.contains(&Source), lan || width >= 130);
            assert!(widths.iter().sum::<u16>() + widths.len() as u16 - 1 <= width);
            assert_eq!(widths[0], 12);
            let chain = columns.iter().position(|column| *column == Chain).unwrap();
            assert!(widths[chain] >= 20);
        }
        let group = Group {
            name: "proxy".into(),
            kind: "Selector".into(),
            nodes: Vec::new(),
            current: "auto".into(),
        };
        let known_groups = [group];
        let chain = ["proxy", "auto", "HK-01"].map(str::to_owned);
        assert_eq!(
            elide_chain("proxy → auto → HK-01", 8, &chain, &known_groups),
            "… HK-01"
        );
        let reverse_chain = ["HK-01", "auto", "proxy"].map(str::to_owned);
        assert_eq!(
            elide_chain("HK-01 → auto → proxy", 8, &reverse_chain, &known_groups),
            "HK-01 …"
        );
    }

    #[test]
    fn outbound_chain_follows_top_level_proxy_to_selected_node() {
        let mut runtime = Runtime::default();
        runtime.event(Event::Groups(vec![
            Group {
                name: "subscription".into(),
                kind: "Selector".into(),
                current: "node".into(),
                nodes: Vec::new(),
            },
            Group {
                name: "proxy".into(),
                kind: "Selector".into(),
                current: "auto".into(),
                nodes: Vec::new(),
            },
            Group {
                name: "auto".into(),
                kind: "URLTest".into(),
                current: "node".into(),
                nodes: Vec::new(),
            },
        ]));

        assert_eq!(
            runtime.outbound_chain().as_deref(),
            Some("proxy → auto → node")
        );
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
        view.action(Id::SortConnections, false); // total
        assert_eq!(view.order, [1, 0]);
        assert_eq!(view.selected().unwrap().id, "z");
        for _ in 0..3 {
            view.action(Id::SortConnections, false); // age, rate, rule
        }
        assert!(view.sort == ConnectionSort::Rule);
        assert_eq!(view.order, [0, 1]);
        view.action(Id::SortConnections, false);
        assert!(view.sort == ConnectionSort::Target);
        assert_eq!(view.order, [1, 0]);
        assert_eq!(view.selected().unwrap().id, "z");
    }

    #[test]
    fn disconnect_confirmation_freezes_all_or_matching_ids() {
        let mut view = ConnectionView::default();
        let time = Instant::now();
        view.update(
            snapshot(vec![
                connection("first", "a.example.test", 0),
                connection("second", "b.example.test", 0),
            ]),
            time,
        );
        assert!(view.can_disconnect_filtered());
        assert!(
            matches!(view.action(Id::DisconnectFiltered, false), Action::Confirm(_, Command::DisconnectMany(ids)) if ids == ["first", "second"])
        );
        for ch in "z".chars() {
            view.search_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(matches!(
            view.action(Id::DisconnectFiltered, false),
            Action::Continue
        ));
        view.key(KeyCode::Esc);
        for ch in "a.ex".chars() {
            view.search_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let confirm = view.action(Id::DisconnectFiltered, false);
        view.update(
            snapshot(vec![connection("new", "a.example.test", 0)]),
            time + Duration::from_secs(1),
        );
        assert!(matches!(
            confirm,
            Action::Confirm(message, Command::DisconnectMany(ids))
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
                    kind: if *name == names[0] {
                        "Shadowsocks"
                    } else {
                        "Hysteria2"
                    }
                    .into(),
                    delay: None,
                })
                .collect(),
        }]));
        runtime.proxies.focus_nodes = true;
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
                    KernelState::Running {
                        pid: 42,
                        since: Instant::now(),
                        attached: false,
                    },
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
        assert!(image.contains("Sort: Kernel"));
        assert!(image.contains("Protocol"));
        assert!(image.contains("Shadowsocks"));
        assert!(image.contains("Hysteria2"));
        assert!(image.contains('★'));
        assert!(image.contains("27 ms"));
        assert!(image.contains("timeout"));
        assert!(image.contains("API error"));
        assert!(!image.contains("example.test"));
        let (row, _) = hits
            .0
            .iter()
            .find(|(_, hit)| matches!(hit, Hit::Node { node, .. } if node == names[0]))
            .expect("visible node is clickable");
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(row.x, row.y)].symbol(), "●");
        assert_eq!(buffer[(row.x, row.y)].fg, Theme::OK);
        assert_eq!(buffer[(row.right() - 1, row.y)].bg, Theme::SELECTION);
    }
    #[test]
    fn stopped_connections_hide_cached_rows_and_hit_targets() {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut runtime = Runtime {
            health: Some(Health::Online),
            ..Runtime::default()
        };
        runtime.connections.update(
            Connections {
                upload_total: 1024,
                download_total: 2048,
                connections: vec![connection("first", "first.example.test", 10)],
            },
            Instant::now(),
        );
        let mut hits = HitMap::default();
        let running = KernelState::Running {
            pid: 42,
            since: Instant::now(),
            attached: false,
        };
        terminal
            .draw(|frame| {
                assert!(draw_connections(
                    frame,
                    frame.area(),
                    &mut runtime,
                    &mut hits,
                    running,
                    false,
                ));
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let image: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(image.contains("1 open · 3.0 KiB total · LIVE"));
        let (row, _) = hits
            .0
            .iter()
            .find(|(_, hit)| matches!(hit, Hit::Connection(id) if id == "first"))
            .expect("connection row is clickable");
        assert_eq!(buffer[(row.right() - 1, row.y)].bg, Theme::SELECTION);

        hits.0.clear();
        terminal
            .draw(|frame| {
                assert!(!draw_connections(
                    frame,
                    frame.area(),
                    &mut runtime,
                    &mut hits,
                    KernelState::Stopped,
                    false,
                ));
            })
            .unwrap();
        let image: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(image.contains("Kernel stopped"));
        assert!(!image.contains("first.example.test"));
        assert!(hits.0.is_empty());
    }
}
