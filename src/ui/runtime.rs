use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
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
    clash_api::{Command, Connection, Connections, Event, Group, Mode, Node, Rule, Traffic},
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
    controller: bool,
    groups_loaded: bool,
    pub memory: Option<u64>,
    pub traffic: Traffic,
    pub up: VecDeque<u64>,
    pub down: VecDeque<u64>,
    pub total_up: u64,
    pub total_down: u64,
    missed: HashMap<String, bool>,
}

impl Runtime {
    pub fn event(&mut self, event: Event) -> Option<(NoticeLevel, String)> {
        match event {
            Event::Reset { controller } => {
                let view = std::mem::take(&mut self.proxies);
                *self = Self {
                    controller,
                    ..Self::default()
                };
                self.proxies = view;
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
                let timed_out = delays.iter().filter(|(_, delay)| delay.is_none()).count();
                let old_node = self.node().map(|node| node.name.clone());
                for (name, delay) in delays {
                    self.missed.insert(name.clone(), delay.is_none());
                    for node in self.groups.iter_mut().flat_map(|group| &mut group.nodes) {
                        if node.name == name {
                            node.delay = delay;
                        }
                    }
                }
                self.restore_node(old_node);
                return Some((
                    NoticeLevel::Info,
                    format!("Latency test complete · {tested} tested · {timed_out} timed out"),
                ));
            }
            Event::Mode(mode) => self.mode = Some(mode),
            Event::Traffic(traffic) => {
                sample(&mut self.up, traffic.up);
                sample(&mut self.down, traffic.down);
                self.traffic = traffic;
            }
            Event::Memory(bytes) => self.memory = Some(bytes),
            Event::Connections(connections) => {
                self.total_up = connections.upload_total;
                self.total_down = connections.download_total;
                self.connections.update(connections);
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

    fn empty_data_hint(&self, state: KernelState) -> Option<&'static str> {
        match state {
            KernelState::Stopped | KernelState::Failed => Some("1 Dashboard · s Start"),
            KernelState::Starting => Some("Waiting for sing-box…"),
            KernelState::Running { .. } if !self.controller => Some("Clash API is unavailable"),
            KernelState::Running { .. } => None,
        }
    }

    fn group(&self) -> Option<&Group> {
        self.groups.get(self.proxies.group.index)
    }

    fn node(&self) -> Option<&Node> {
        self.nodes().get(self.proxies.node.index).copied()
    }

    fn nodes(&self) -> Vec<&Node> {
        let Some(group) = self.group() else {
            return Vec::new();
        };
        let mut nodes = group
            .nodes
            .iter()
            .filter(|node| self.proxies.search.matches(&node.name))
            .collect::<Vec<_>>();
        match self.proxies.sort {
            Sort::Default => (),
            Sort::Delay => nodes.sort_by_key(|node| node.delay.unwrap_or(u64::MAX)),
            Sort::Name => nodes.sort_by_cached_key(|node| node.name.to_lowercase()),
        }
        nodes
    }

    fn restore_node(&mut self, old: Option<String>) {
        self.proxies.group.clamp(self.groups.len());
        let nodes = self.nodes();
        let index = old.and_then(|name| nodes.iter().position(|node| node.name == name));
        let len = nodes.len();
        if let Some(index) = index {
            self.proxies.node.index = index;
        }
        self.proxies.node.clamp(len);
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
                    let len = self.nodes().len();
                    self.proxies.node.key(code, len);
                } else {
                    let before = self.proxies.group.index;
                    self.proxies.group.key(code, self.groups.len());
                    if before != self.proxies.group.index {
                        self.proxies.node = Cursor::default();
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
                self.proxies.group.index = group_index;
                let Some(index) = self
                    .nodes()
                    .iter()
                    .position(|candidate| candidate.name == node)
                else {
                    return Action::Continue;
                };
                self.proxies.node.index = index;
                self.proxies.focus_nodes = true;
                return self.select();
            }
            Hit::Connection(id) => {
                if let Some(index) = self.connections.rows().iter().position(|row| row.id == id) {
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

fn fuzzy_match(text: &str, needle: &str) -> bool {
    let mut text = text.chars();
    needle
        .chars()
        .all(|ch| text.any(|candidate| candidate == ch))
}

#[derive(Default)]
pub(super) struct ConnectionView {
    latest: Connections,
    shown: Connections,
    received: bool,
    pub cursor: Cursor,
    pub search: Search,
    pub(super) paused: bool,
    sort: ConnectionSort,
}

#[derive(Clone, Copy, Default)]
enum ConnectionSort {
    #[default]
    Default,
    Traffic,
    Duration,
}

impl ConnectionView {
    fn update(&mut self, connections: Connections) {
        self.received = true;
        if self.paused {
            self.latest = connections;
            return;
        }
        let before = self.selected().map(|connection| connection.id.clone());
        self.shown = connections;
        self.restore(before);
    }

    fn restore(&mut self, before: Option<String>) {
        let rows = self.rows();
        let len = rows.len();
        if let Some(index) = before.and_then(|id| rows.iter().position(|row| row.id == id)) {
            self.cursor.index = index;
        }
        self.cursor.clamp(len);
    }

    fn selected(&self) -> Option<&Connection> {
        self.rows().get(self.cursor.index).copied()
    }

    pub fn active(&self) -> usize {
        if self.paused {
            self.latest.connections.len()
        } else {
            self.shown.connections.len()
        }
    }

    fn rows(&self) -> Vec<&Connection> {
        let mut rows = self
            .shown
            .connections
            .iter()
            .filter(|connection| {
                self.search.matches(&target(connection))
                    || self.search.matches(&connection.rule)
                    || self.search.matches(&connection.chains.join(" "))
            })
            .collect::<Vec<_>>();
        match self.sort {
            ConnectionSort::Default => (),
            ConnectionSort::Traffic => {
                rows.sort_by_key(|row| std::cmp::Reverse(row.upload.saturating_add(row.download)))
            }
            ConnectionSort::Duration => {
                rows.sort_by_key(|row| (row.started.is_none(), row.started))
            }
        }
        rows
    }

    pub fn key(&mut self, code: KeyCode) -> Action {
        match code {
            KeyCode::Char('/') => self.search.active = true,
            KeyCode::Esc => {
                self.search.clear();
                self.cursor = Cursor::default();
            }
            KeyCode::Char('s') => {
                let before = self.selected().map(|connection| connection.id.clone());
                self.sort = match self.sort {
                    ConnectionSort::Default => ConnectionSort::Traffic,
                    ConnectionSort::Traffic => ConnectionSort::Duration,
                    ConnectionSort::Duration => ConnectionSort::Default,
                };
                self.restore(before);
            }
            KeyCode::Char(' ') => {
                if self.paused {
                    let latest = std::mem::take(&mut self.latest);
                    self.paused = false;
                    self.update(latest);
                } else {
                    self.latest = self.shown.clone();
                    self.paused = true;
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
            code => {
                let len = self.rows().len();
                self.cursor.key(code, len);
            }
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

pub(super) fn draw_proxies(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
) -> bool {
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
        let inner = focus_panel(frame, groups, "Groups", focused);
        let range = runtime
            .proxies
            .group
            .window(runtime.groups.len(), inner.height);
        let mut lines = Vec::new();
        for (row, index) in range.enumerate() {
            let group = &runtime.groups[index];
            hits.row(inner, row, Hit::Group(group.name.clone()));
            let name = display_text(&group.name);
            let label = if inner.width >= 24 {
                let kind = display_text(&group.kind);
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
    let inner = focus_panel(frame, nodes, "Nodes", focused);
    let footer = u16::from(inner.height > 1);
    let mut cursor = std::mem::take(&mut runtime.proxies.node);
    let nodes = runtime.nodes();
    let group = runtime.group();
    let current = group.map(|group| group.current.as_str());
    let range = cursor.window(nodes.len(), inner.height - footer);
    let protocol_width = if inner.width >= 30 { 12 } else { 0 };
    let delay_width = inner.width.min(10);
    let name_width = inner.width.saturating_sub(delay_width + protocol_width + 2);
    let mut lines = Vec::new();
    for (row, index) in range.enumerate() {
        let node = nodes[index];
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
        let (badge, color) = match node.delay {
            Some(delay) => {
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
            None if runtime.missed.get(&node.name) == Some(&true) => ("timeout".into(), Color::Red),
            None => ("unmeasured".into(), Color::Gray),
        };
        let current_marker = if current == Some(node.name.as_str()) {
            "● "
        } else {
            "  "
        };
        let name = format!("{current_marker}{}", display_text(&node.name));
        let mut spans = Vec::new();
        if name_width > 0 {
            spans.push(Span::raw(format!("{}  ", column(&name, name_width))));
        }
        if protocol_width > 0 {
            let protocol = display_text(&node.kind);
            spans.push(Span::styled(
                format!("{}  ", column(&protocol, protocol_width - 2)),
                Style::default().fg(Color::Gray),
            ));
        }
        spans.push(Span::styled(
            elide(&badge, delay_width),
            Style::default().fg(color),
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
    let paragraph = if nodes.is_empty() {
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
    if footer > 0 && !nodes.is_empty() {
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
    let has_nodes = !nodes.is_empty();
    runtime.proxies.node = cursor;
    has_nodes
}

pub(super) fn draw_connections(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
    state: KernelState,
) -> bool {
    let empty_data = runtime.empty_data_hint(state);
    let view = &mut runtime.connections;
    let title = if view.paused {
        " Connections · paused "
    } else {
        " Connections "
    };
    let inner = panel(frame, area, title);
    let mut cursor = std::mem::take(&mut view.cursor);
    let rows = view.rows();
    let range = cursor.window(rows.len(), inner.height.saturating_sub(1));
    let has_connections = !rows.is_empty();
    if !has_connections {
        let hint = if !view.shown.connections.is_empty() {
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
        let (header, widths): (&[_], &[_]) = match inner.width {
            0..=44 => (
                &["Destination", "Net"],
                &[Constraint::Min(8), Constraint::Length(4)],
            ),
            45..=93 => (
                &["Destination", "Net", "Up", "Down"],
                &[
                    Constraint::Min(12),
                    Constraint::Length(4),
                    Constraint::Length(10),
                    Constraint::Length(10),
                ],
            ),
            _ => (
                &["Destination", "Net", "Rule", "Chain", "Up", "Down", "Age"],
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
                let item = rows[index];
                hits.row(inner, row + 1, Hit::Connection(item.id.clone()));
                let mut values = vec![
                    display_text(&target(item)),
                    display_text(&item.metadata.network),
                ];
                if columns.len() == 7 {
                    values.push(display_text(&format!(
                        "{} {}",
                        item.rule, item.rule_payload
                    )));
                    values.push(display_text(&item.chains.join(" → ")));
                }
                if columns.len() >= 4 {
                    values.extend([bytes(item.upload), bytes(item.download)]);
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
    let inner = panel(frame, area, " Traffic ");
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
}
