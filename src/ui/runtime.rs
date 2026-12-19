use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Row, Sparkline, Table},
};

use crate::{
    clash_api::{Command, Connection, Connections, Event, Group, Mode, Node, Rule, Traffic},
    core::NoticeLevel,
};

use super::{
    app::{Action, Hit, HitMap, display_text},
    view::panel,
};

const TRAFFIC_SAMPLES: usize = 90;

#[derive(Default)]
pub(super) struct Runtime {
    pub groups: Vec<Group>,
    pub proxies: Proxies,
    pub connections: ConnectionView,
    pub rules: Vec<Rule>,
    pub mode: Option<Mode>,
    pub busy: bool,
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
            Event::Reset => {
                let view = std::mem::take(&mut self.proxies);
                *self = Self::default();
                self.proxies = view;
            }
            Event::Groups(groups) => {
                let old_group = self.group().map(|group| group.name.clone());
                let old_node = self.node().map(|node| node.name.clone());
                self.groups = groups;
                if let Some(old_group) = old_group
                    && let Some(index) =
                        self.groups.iter().position(|group| group.name == old_group)
                {
                    self.proxies.group.index = index;
                }
                self.restore_node(old_node);
            }
            Event::Delays(delays) => {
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
    focus_nodes: bool,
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
    pub cursor: Cursor,
    pub search: Search,
    paused: bool,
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
) {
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
        let title = if runtime.proxies.focus_nodes {
            " Groups "
        } else {
            " Groups · focus "
        };
        let inner = panel(frame, groups, title);
        let range = runtime
            .proxies
            .group
            .window(runtime.groups.len(), inner.height);
        let mut lines = Vec::new();
        for (row, index) in range.enumerate() {
            let group = &runtime.groups[index];
            hits.row(inner, row, Hit::Group(group.name.clone()));
            let label = if both {
                format!(
                    "{}  {}",
                    display_text(&group.name),
                    display_text(&group.kind)
                )
            } else {
                display_text(&group.name)
            };
            lines.push(Line::styled(
                label,
                selected(index == runtime.proxies.group.index),
            ));
        }
        if lines.is_empty() {
            lines.push(Line::raw("No strategy groups"));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
    if nodes.is_empty() {
        return;
    }
    let title = if runtime.proxies.focus_nodes {
        " Nodes · focus "
    } else {
        " Nodes "
    };
    let inner = panel(frame, nodes, title);
    let footer = u16::from(inner.height > 1);
    let mut cursor = std::mem::take(&mut runtime.proxies.node);
    let nodes = runtime.nodes();
    let group = runtime.group();
    let current = group.map(|group| group.current.as_str());
    let range = cursor.window(nodes.len(), inner.height - footer);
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
            Some(delay) if delay < 200 => (format!("{delay} ms"), Color::Green),
            Some(delay) if delay < 500 => (format!("{delay} ms"), Color::Yellow),
            Some(delay) => (format!("{delay} ms"), Color::Red),
            None if runtime.missed.get(&node.name) == Some(&true) => ("timeout".into(), Color::Red),
            None => ("unmeasured".into(), Color::DarkGray),
        };
        let current_marker = if current == Some(node.name.as_str()) {
            "● "
        } else {
            "  "
        };
        lines.push(
            Line::from(vec![
                Span::raw(format!("{current_marker}{}  ", display_text(&node.name))),
                Span::styled(display_text(&node.kind), Style::default().fg(Color::Cyan)),
                Span::styled(format!("  {badge}"), Style::default().fg(color)),
            ])
            .style(selected(index == cursor.index)),
        );
    }
    if lines.is_empty() {
        lines.push(Line::raw("No matching nodes"));
    }
    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            height: inner.height - footer,
            ..inner
        },
    );
    if footer > 0 {
        let state = if runtime.busy {
            "Working…"
        } else {
            runtime.proxies.sort.label()
        };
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
}

pub(super) fn draw_connections(
    frame: &mut Frame<'_>,
    area: Rect,
    runtime: &mut Runtime,
    hits: &mut HitMap,
) {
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
    if rows.is_empty() {
        frame.render_widget(Line::raw("No matching connections"), inner);
    } else {
        let table_rows = range
            .enumerate()
            .map(|(row, index)| {
                let item = rows[index];
                hits.row(inner, row + 1, Hit::Connection(item.id.clone()));
                let duration = item.started.map(|start| {
                    (time::OffsetDateTime::now_utc() - start)
                        .whole_seconds()
                        .max(0)
                });
                let values = [
                    display_text(&target(item)),
                    display_text(&item.metadata.network),
                    display_text(&format!("{} {}", item.rule, item.rule_payload)),
                    display_text(&item.chains.join(" → ")),
                    bytes(item.upload),
                    bytes(item.download),
                    duration.map_or_else(|| "—".into(), |duration| format!("{duration}s")),
                ];
                let values: Vec<_> = if inner.width < 50 {
                    values.into_iter().take(2).collect()
                } else {
                    values.into_iter().collect()
                };
                Row::new(values).style(selected(index == cursor.index))
            })
            .collect::<Vec<_>>();
        let (header, widths): (&[_], &[_]) = if inner.width < 50 {
            (
                &["Destination", "Net"],
                &[Constraint::Min(8), Constraint::Length(5)],
            )
        } else {
            (
                &["Destination", "Net", "Rule", "Chain", "Up", "Down", "Age"],
                &[
                    Constraint::Fill(3),
                    Constraint::Length(4),
                    Constraint::Fill(2),
                    Constraint::Fill(2),
                    Constraint::Length(8),
                    Constraint::Length(8),
                    Constraint::Length(6),
                ],
            )
        };
        frame.render_widget(
            Table::new(table_rows, widths)
                .header(Row::new(header.iter().copied()).style(Style::default().fg(Color::Cyan))),
            inner,
        );
    }
    view.cursor = cursor;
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
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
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
