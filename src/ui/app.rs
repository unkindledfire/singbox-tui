use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::VecDeque,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use super::{
    actions::{self, Id},
    manage::Management,
    runtime::{Runtime, fuzzy_match, normalized_level},
};
use crate::core::{Command, Event, ExitMode, KernelState, LogStream, NoticeLevel};
use crate::{clash_api, management, privacy};

const LOG_CAPACITY: usize = 1_000;
const LOG_BYTE_CAPACITY: usize = 512 * 1024;
const LOG_LINE_BYTES: usize = 4 * 1024;
const LOG_INPUT_BYTES: usize = 16 * 1024;
const LOG_PAIR_CAPACITY: usize = 128;
const LOG_PAIR_WINDOW: Duration = Duration::from_millis(900);
const SEARCH_BYTES: usize = 1024;
const CLIPBOARD_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Dashboard,
    Proxies,
    Profiles,
    Rules,
    Connections,
    Logs,
    Settings,
}

impl Page {
    pub const ALL: [Self; 7] = [
        Self::Dashboard,
        Self::Proxies,
        Self::Profiles,
        Self::Rules,
        Self::Connections,
        Self::Logs,
        Self::Settings,
    ];

    fn adjacent(self, forward: bool) -> Self {
        let index = self as usize;
        let step = if forward { 1 } else { Self::ALL.len() - 1 };
        Self::ALL[(index + step) % Self::ALL.len()]
    }
}

pub(super) enum Action {
    Continue,
    Terminal(super::TerminalTask),
    Send(Command),
    Runtime(clash_api::Command),
    Confirm(String, clash_api::Command),
    CopyLogs(String, bool),
    CopyProxy(String),
    Manage(management::Command),
    KernelMaintenance,
    CheckKernel,
    UpdateKernel,
    Quit(ExitMode),
}

#[derive(Clone)]
pub(super) enum Hit {
    Page(Page),
    Rules(super::rules::Section),
    Actions,
    Help,
    Group(String),
    Node { group: String, node: String },
    Connection(String),
    Subscription(usize),
    Profile(usize),
}

#[derive(Default)]
pub(super) struct HitMap(pub Vec<(Rect, Hit)>);

impl HitMap {
    pub fn row(&mut self, area: Rect, row: usize, hit: Hit) {
        self.0.push((
            Rect {
                y: area.y + row as u16,
                height: 1,
                ..area
            },
            hit,
        ));
    }
}

pub(super) struct Toast {
    pub(super) level: NoticeLevel,
    pub(super) text: String,
    expires: Instant,
}

pub(super) struct App {
    pub(super) terminal: Option<super::TerminalTask>,
    pub(super) config_path: PathBuf,
    pub(super) state: KernelState,
    pub(super) memory: Option<u64>,
    pub(super) checking_config: bool,
    pub(super) detach_available: bool,
    pub(super) flow: super::onboarding::Flow,
    pub(super) pending_import_focus: Option<String>,
    pub(super) page: Page,
    pub(super) logs: Logs,
    pub(super) runtime: Runtime,
    pub(super) management: Management,
    pub(super) hits: HitMap,
    pub(super) confirm: Option<(Cow<'static, str>, Action)>,
    pub(super) privacy_mask: bool,
    pub(super) menu: Option<super::menu::Menu>,
    pub(super) quick_index: usize,
    pub(super) help: bool,
    pub(super) help_scroll: u16,
    pub(super) toast: Option<Toast>,
}

impl App {
    pub(super) fn new(config_path: PathBuf) -> Self {
        Self {
            terminal: None,
            config_path,
            state: KernelState::Stopped,
            memory: None,
            checking_config: false,
            detach_available: false,
            flow: Default::default(),
            pending_import_focus: None,
            page: Page::Dashboard,
            logs: Logs::default(),
            runtime: Runtime::default(),
            management: Management::default(),
            hits: HitMap::default(),
            confirm: None,
            privacy_mask: false,
            menu: None,
            quick_index: 0,
            help: false,
            help_scroll: 0,
            toast: None,
        }
    }

    pub(super) fn runtime_event(&mut self, event: clash_api::Event) {
        match &event {
            clash_api::Event::RulesUnavailable => self.management.rules.unavailable = true,
            clash_api::Event::Rules(_) | clash_api::Event::Reset { .. } => {
                self.management.rules.unavailable = false
            }
            _ => (),
        }
        if matches!(event, clash_api::Event::Reset { .. }) {
            self.logs.log_feed(false);
        }
        if matches!(event, clash_api::Event::Reset { .. })
            && matches!(
                &self.confirm,
                Some((
                    _,
                    Action::Runtime(
                        clash_api::Command::DisconnectMany(_)
                            | clash_api::Command::Disconnect(_)
                            | clash_api::Command::Delay { .. }
                    )
                ))
            )
        {
            self.confirm = None;
        }
        match event {
            clash_api::Event::Log(log) => self.logs.push_level(&log.level, &log.payload),
            clash_api::Event::LogHealth(health) => {
                self.logs.log_feed(health == clash_api::Health::Online);
            }
            event => {
                if let Some((level, text)) = self.runtime.event(event) {
                    self.notify(level, text);
                }
            }
        }
    }

    pub(super) fn set_privacy(&mut self, enabled: bool) {
        self.privacy_mask = enabled;
        self.runtime.privacy = enabled;
        self.management.snapshot.privacy_mask = enabled;
    }

    pub(super) fn management_event(&mut self, event: management::Event) {
        if let management::Event::Snapshot(snapshot) = &event {
            self.set_privacy(snapshot.privacy_mask);
        }
        if let management::Event::SubscriptionImported { name, .. } = &event
            && self.pending_import_focus.as_ref() == Some(name)
        {
            self.pending_import_focus = None;
            if self.page == Page::Profiles
                && self.management.modal.is_none()
                && self.confirm.is_none()
                && self.menu.is_none()
                && !self.help
            {
                self.management.select_subscription(name);
            }
        }
        // An asynchronous preview or edit result must not sit behind a menu
        // that can dispatch another form or destructive confirmation.
        if matches!(
            event,
            management::Event::Form { .. } | management::Event::Preview(_)
        ) && matches!(self.menu, Some(super::menu::Menu::List { .. }))
        {
            self.menu = None;
        }
        if let Some((level, text)) = self.management.event(event) {
            self.notify(level, text);
        }
    }

    pub(super) fn event(&mut self, event: Event) {
        match event {
            Event::Version(version) => {
                self.management.kernel_version = Some(display_text(&version))
            }
            Event::State(state) => {
                self.state = state;
                self.flow.set_access(None, false);
                self.flow.access_known = false;
                self.flow.running_lan = None;
                self.flow.running_port = None;
                self.management.rules.set_running(Vec::new());
                if !matches!(state, KernelState::Running { .. }) {
                    self.detach_available = false;
                }
                self.memory = None;
            }
            Event::DetachAvailable(available) => self.detach_available = available,
            Event::RunningSummary(summary) => {
                self.flow.running_lan = summary.lan;
                self.flow.running_port = summary.port;
                self.management.rules.set_running(summary.routes);
            }
            Event::Access { mixed, tun } => {
                self.flow.set_access(mixed, tun);
                self.flow.access_known = true;
            }
            Event::Failure(error) => self.report_failure(error),
            Event::Memory(bytes) => self.memory = bytes,
            Event::CheckingConfig(checking) => self.checking_config = checking,
            Event::Log(stream, text) => self.logs.push(stream, &text),
            Event::Notice(level, message) => self.notify(level, message),
        }
    }

    pub(super) fn notify(&mut self, level: NoticeLevel, text: String) {
        let duration = match level {
            NoticeLevel::Info => Duration::from_secs(4),
            NoticeLevel::Warning | NoticeLevel::Error => Duration::from_secs(8),
        };
        self.toast = Some(Toast {
            level,
            text,
            expires: Instant::now() + duration,
        });
    }

    pub(super) fn expire_notice(&mut self) -> bool {
        if self
            .toast
            .as_ref()
            .is_some_and(|notice| notice.expires <= Instant::now())
        {
            self.toast = None;
            return true;
        }
        false
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.flow_paste(text) {
            return;
        }
        if self.confirm.is_some() || self.help {
            return;
        }
        if let Some(menu) = &mut self.menu {
            menu.paste(text);
            return;
        }
        if self.page == Page::Logs && self.logs.searching {
            let remaining = SEARCH_BYTES.saturating_sub(self.logs.query.len());
            let text = display_text(&text[..text.floor_char_boundary(SEARCH_BYTES)]);
            self.logs
                .query
                .push_str(&text[..text.floor_char_boundary(remaining.min(text.len()))]);
            self.logs.apply_query();
        } else {
            self.management.paste(text);
        }
    }

    pub(super) fn detail_open(&self) -> bool {
        match self.page {
            Page::Logs => self.logs.detail.is_some(),
            Page::Connections => self.runtime.connections.detail_open(),
            _ => false,
        }
    }

    pub(super) fn searching(&self) -> bool {
        match self.page {
            Page::Logs => self.logs.searching,
            Page::Proxies => self.runtime.proxies.search.active,
            Page::Connections => self.runtime.connections.search.active,
            _ => false,
        }
    }

    pub(super) fn explicit_confirm(&self) -> bool {
        matches!(
            self.confirm.as_ref().map(|(_, action)| action),
            Some(
                Action::Terminal(_)
                    | Action::Manage(
                        management::Command::ToggleTun(_) | management::Command::SetNetwork { .. }
                    )
                    | Action::Send(Command::Stop | Command::Restart)
                    | Action::Runtime(
                        clash_api::Command::Disconnect(_)
                            | clash_api::Command::DisconnectMany(_)
                            | clash_api::Command::Delay { .. }
                    )
                    | Action::Manage(
                        management::Command::RemoveSubscription(_)
                            | management::Command::RemoveProfile(_)
                            | management::Command::Rollback
                    )
            )
        )
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::Continue;
        }
        if let Some(action) = self.flow_key(key) {
            return action;
        }
        let interrupt =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        let key = if interrupt
            && (self.confirm.is_some()
                || self.menu.is_some()
                || self.management.modal.is_some()
                || self.searching()
                || self.help)
        {
            KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, key.kind)
        } else {
            key
        };
        let press = key.kind == KeyEventKind::Press;
        let unmodified = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.confirm.is_some() {
            if !unmodified || !press {
                return Action::Continue;
            }
            let explicit = self.explicit_confirm();
            if matches!(key.code, KeyCode::Char('y' | 'Y'))
                || (!explicit && key.code == KeyCode::Enter)
            {
                return self
                    .confirm
                    .take()
                    .map_or(Action::Continue, |(_, action)| action);
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('n' | 'N'))
                || (explicit && key.code == KeyCode::Enter)
            {
                self.confirm = None;
            }
            return Action::Continue;
        }
        if self.menu.is_some() {
            return self.menu_key(key);
        }
        if let Some(action) = self.management.modal_key(key) {
            return self.guard_network(action);
        }
        if self.searching() {
            if unmodified {
                match self.page {
                    Page::Logs => self.logs.search_key(key),
                    Page::Proxies => self.runtime.proxy_search_key(key),
                    Page::Connections => self.runtime.connections.search_key(key),
                    _ => (),
                }
            }
            return Action::Continue;
        }
        if interrupt && !unmodified && press {
            return self.request_quit();
        }
        if !unmodified && self.help {
            return Action::Continue;
        }
        if self.help {
            match key.code {
                KeyCode::Char('q' | 'Q') if press => return self.request_quit(),
                KeyCode::Esc | KeyCode::Char('?') if press => self.help = false,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::PageDown => self.help_scroll = self.help_scroll.saturating_add(10),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Home | KeyCode::Char('g') => self.help_scroll = 0,
                KeyCode::End | KeyCode::Char('G') => self.help_scroll = u16::MAX,
                _ => (),
            }
            return Action::Continue;
        }
        if self.detail_open() && !matches!(key.code, KeyCode::F(8) | KeyCode::Char('q' | 'Q')) {
            if !unmodified || (!press && matches!(key.code, KeyCode::Enter | KeyCode::Esc)) {
                return Action::Continue;
            }
            return match self.page {
                Page::Logs => self.logs.detail_key(key.code),
                _ => self.runtime.connections.detail_key(key.code),
            };
        }
        if self.pending_import_focus.is_some() && self.page == Page::Profiles {
            // A new interaction takes precedence over an eventual import result.
            self.pending_import_focus = None;
        }
        if let Some(id) = actions::for_key(self, key) {
            return if press {
                id.dispatch(self)
            } else {
                Action::Continue
            };
        }
        if !unmodified {
            return Action::Continue;
        }
        match key.code {
            KeyCode::Char(ch @ '1'..='7') => self.page = Page::ALL[(ch as u8 - b'1') as usize],
            KeyCode::Char('0') if press => {
                self.notify(NoticeLevel::Info, "Settings moved to 7.".into())
            }
            KeyCode::Char('[') => self.page = self.page.adjacent(false),
            KeyCode::Char(']') => self.page = self.page.adjacent(true),
            KeyCode::Char(':') if press => self.menu = Some(super::menu::Menu::actions()),
            KeyCode::Tab => {
                self.page = self
                    .page
                    .adjacent(!key.modifiers.contains(KeyModifiers::SHIFT))
            }
            KeyCode::BackTab => self.page = self.page.adjacent(false),
            KeyCode::Char('?') if press => {
                self.help_scroll = 0;
                self.help = true;
            }
            code => {
                let code = match (self.page, code) {
                    (
                        Page::Dashboard | Page::Connections | Page::Settings,
                        KeyCode::Char('h' | 'l'),
                    ) => {
                        if press {
                            self.notify(NoticeLevel::Info, "Use [ and ] to switch pages.".into());
                        }
                        return Action::Continue;
                    }
                    (_, KeyCode::Char('h')) => KeyCode::Left,
                    (_, KeyCode::Char('l')) => KeyCode::Right,
                    _ => code,
                };
                return match self.page {
                    Page::Dashboard => {
                        if !press && code == KeyCode::Enter {
                            Action::Continue
                        } else {
                            super::dashboard::quick_key(self, code).unwrap_or(Action::Continue)
                        }
                    }
                    Page::Profiles if code == KeyCode::Enter && !self.management.focus_profiles => {
                        if self.management.selected_profile().is_some() {
                            self.management.focus_profiles = true;
                        }
                        Action::Continue
                    }
                    Page::Settings
                        if !press && matches!(code, KeyCode::Enter | KeyCode::Char(' ')) =>
                    {
                        Action::Continue
                    }
                    Page::Logs => {
                        if press || code != KeyCode::Enter {
                            self.logs.key(code);
                        }
                        Action::Continue
                    }
                    Page::Proxies => self.runtime.proxy_key(code),
                    Page::Connections if code == KeyCode::Enter && !press => Action::Continue,
                    Page::Connections => self.runtime.connections.key(code),
                    _ => self.manage_key(code),
                };
            }
        }
        Action::Continue
    }

    pub(super) fn manage_key(&mut self, code: KeyCode) -> Action {
        let action =
            self.management
                .key(self.page, code, &mut self.confirm, self.runtime.rules.len());
        self.guard_network(action)
    }

    pub(super) fn copy_logs(&mut self) -> Action {
        let (text, truncated) = self.logs.clipboard(self.privacy_mask);
        if text.is_empty() {
            self.notify(NoticeLevel::Info, "No matching logs to copy".into());
            return Action::Continue;
        }
        Action::CopyLogs(text, truncated)
    }

    pub(super) fn export_logs(&mut self) -> Action {
        Action::Manage(management::Command::ExportLogs(
            self.logs.export(self.privacy_mask),
        ))
    }

    pub(super) fn kernel_update(&mut self, download: bool) -> Action {
        if self.management.busy.is_some() {
            self.notify(
                NoticeLevel::Warning,
                "Another management operation is in progress".into(),
            );
            return Action::Continue;
        }
        if download {
            let snapshot = &self.management.snapshot;
            let command = if !snapshot.kernel_available
                && (snapshot.quick_pending
                    || !snapshot.has_config && !snapshot.quick_target.is_empty())
            {
                management::Command::QuickInstallKernel
            } else {
                management::Command::InstallUpdate
            };
            self.confirm = Some((
                "Download or update the official sing-box kernel?".into(),
                Action::Manage(command),
            ));
            Action::Continue
        } else {
            Action::Manage(management::Command::CheckUpdate)
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Action {
        if self.flow_active()
            || self.detail_open()
            || self.help
            || self.menu.is_some()
            || self.confirm.is_some()
            || self.management.modal.is_some()
            || self.searching()
        {
            return Action::Continue;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let position = Position::new(mouse.column, mouse.row);
                if let Some((_, hit)) = self.hits.0.iter().find(|(area, _)| area.contains(position))
                {
                    self.pending_import_focus = None;
                    return match hit.clone() {
                        Hit::Rules(tab) => {
                            self.management.rules.section = tab;
                            Action::Continue
                        }
                        Hit::Page(page) => {
                            self.page = page;
                            Action::Continue
                        }
                        Hit::Help => {
                            self.help_scroll = 0;
                            self.help = true;
                            Action::Continue
                        }
                        Hit::Actions => {
                            self.menu = Some(super::menu::Menu::actions());
                            Action::Continue
                        }
                        hit @ (Hit::Subscription(_) | Hit::Profile(_)) => {
                            self.management.click(hit)
                        }
                        hit => self.runtime.click(hit),
                    };
                }
            }
            MouseEventKind::ScrollDown => {
                return self.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            }
            MouseEventKind::ScrollUp => {
                return self.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
            }
            _ => (),
        }
        Action::Continue
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogSource {
    Stdout = 0,
    Stderr = 1,
    Api = 2,
}

impl LogSource {
    fn label(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Api => "API",
        }
    }
}

#[derive(Clone)]
pub(super) struct LogLine {
    pub(super) label: String,
    pub(super) level: String,
    pub(super) text: String,
    source: LogSource,
    lowercase: String,
    masked: OnceCell<String>,
    conceal: bool,
    serial: u64,
}

impl LogLine {
    pub(super) fn source(&self) -> &'static str {
        self.source.label()
    }

    pub(super) fn display(&self, privacy_mask: bool) -> &str {
        if privacy_mask {
            if self.conceal {
                privacy::HIDDEN
            } else {
                self.masked.get_or_init(|| privacy::mask(&self.text))
            }
        } else {
            &self.text
        }
    }

    fn byte_len(&self) -> usize {
        // Charge for the lazily masked display copy even before it is used.
        self.label.len()
            + self.level.len()
            + self.text.len().saturating_mul(5)
            + self.lowercase.len()
    }
}

pub(super) struct LogDetail {
    pub(super) line: LogLine,
    pub(super) scroll: u16,
}

struct PendingLog {
    fingerprint: u64,
    api: bool,
    received: Instant,
    serial: u64,
}

#[derive(Default)]
pub(super) struct Logs {
    entries: VecDeque<LogLine>,
    bytes: usize,
    offset: usize,
    pub(super) horizontal: u16,
    pub(super) searching: bool,
    pub(super) query: String,
    pub(super) pause_at: Option<u64>,
    pub(super) level: Option<&'static str>,
    pub(super) detail: Option<LogDetail>,
    filter: String,
    serial: u64,
    privacy_streams: [privacy::Continuation; 3],
    api_online: bool,
    pending: VecDeque<PendingLog>,
}

impl Logs {
    pub(super) fn show_recent(&mut self) {
        self.query.clear();
        self.apply_query();
        self.searching = false;
        self.pause_at = None;
        self.level = None;
        self.detail = None;
        self.offset = 0;
        self.horizontal = 0;
    }

    fn push(&mut self, stream: LogStream, text: &str) {
        let source = match stream {
            LogStream::Stdout => LogSource::Stdout,
            LogStream::Stderr => LogSource::Stderr,
        };
        self.push_labeled(None, text, source);
    }

    fn push_level(&mut self, level: &str, text: &str) {
        let level = display_text(&level[..level.floor_char_boundary(32)]).to_lowercase();
        self.push_labeled(Some(normalized_level(&level)), text, LogSource::Api);
    }

    fn log_feed(&mut self, online: bool) {
        self.api_online = online;
        self.pending.clear();
    }

    fn push_labeled(&mut self, level: Option<&str>, text: &str, source: LogSource) {
        let raw_end = text.floor_char_boundary(LOG_INPUT_BYTES);
        let truncated = raw_end < text.len();
        let text = display_text(&text[..raw_end]);
        let (level, body) = match level {
            Some(level) => {
                let (prefix, body) = process_log_prefix(&text);
                (level, if prefix == level { body } else { &text })
            }
            None => process_log_prefix(&text),
        };
        let label = if level.is_empty() {
            source.label()
        } else {
            level
        };
        let conceal = self.privacy_streams[source as usize].conceal(body);
        // Compare complete records. Matching truncated text could hide a different event.
        let fingerprint = (self.api_online && !truncated && matches!(level, "debug" | "info"))
            .then(|| {
                let mut state = DefaultHasher::new();
                level.hash(&mut state);
                body.hash(&mut state);
                state.finish()
            });
        let now = Instant::now();
        if let Some(fingerprint) = fingerprint
            && self.pair(fingerprint, source, conceal, now)
        {
            return;
        }
        let mut text = management::redact_log(body, "");
        if text.len() > LOG_LINE_BYTES || truncated {
            text.truncate(text.floor_char_boundary(LOG_LINE_BYTES - '…'.len_utf8()));
            text.push('…');
        }
        let lowercase = text.to_lowercase();
        if self.pause_at.is_none()
            && self.offset > 0
            && fuzzy_match(&lowercase, &self.filter)
            && self.level.is_none_or(|selected| level == selected)
        {
            self.offset += 1;
        }
        self.serial += 1;
        let line = LogLine {
            label: label.into(),
            level: level.into(),
            text,
            source,
            lowercase,
            masked: OnceCell::new(),
            conceal,
            serial: self.serial,
        };
        let bytes = line.byte_len();
        while self.entries.len() == LOG_CAPACITY || self.bytes + bytes > LOG_BYTE_CAPACITY {
            let oldest = self
                .entries
                .pop_front()
                .expect("log capacity exceeds one line");
            self.bytes -= oldest.byte_len();
        }
        self.entries.push_back(line);
        self.bytes += bytes;
        if let Some(fingerprint) = fingerprint {
            if self.pending.len() == LOG_PAIR_CAPACITY {
                self.pending.pop_front();
            }
            self.pending.push_back(PendingLog {
                fingerprint,
                api: source == LogSource::Api,
                received: now,
                serial: self.serial,
            });
        }
    }

    fn pair(&mut self, fingerprint: u64, source: LogSource, conceal: bool, now: Instant) -> bool {
        while self.pending.front().is_some_and(|entry| {
            now.duration_since(entry.received) > LOG_PAIR_WINDOW
                || self
                    .entries
                    .front()
                    .is_none_or(|line| entry.serial < line.serial)
        }) {
            self.pending.pop_front();
        }
        let api = source == LogSource::Api;
        let Some(position) = self
            .pending
            .iter()
            .position(|entry| entry.fingerprint == fingerprint && entry.api != api)
        else {
            return false;
        };
        let serial = self
            .pending
            .remove(position)
            .expect("matching entry")
            .serial;
        let Some(entry) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| entry.serial == serial)
        else {
            return false;
        };
        // Both copies have the same body and level. Keep its list position while
        // preferring the API source and the more conservative privacy decision.
        if api {
            entry.source = LogSource::Api;
        }
        entry.conceal |= conceal;
        if let Some(detail) = &mut self.detail
            && detail.line.serial == serial
        {
            detail.line.source = entry.source;
            detail.line.conceal = entry.conceal;
        }
        true
    }

    fn detail_key(&mut self, code: KeyCode) -> Action {
        let Some(detail) = &mut self.detail else {
            return Action::Continue;
        };
        match code {
            KeyCode::Esc | KeyCode::Enter => self.detail = None,
            KeyCode::Char('j') | KeyCode::Down => detail.scroll = detail.scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => detail.scroll = detail.scroll.saturating_sub(1),
            KeyCode::PageDown => detail.scroll = detail.scroll.saturating_add(10),
            KeyCode::PageUp => detail.scroll = detail.scroll.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => detail.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => detail.scroll = u16::MAX,
            _ => (),
        }
        Action::Continue
    }

    fn key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Enter => {
                let line = self
                    .entries
                    .iter()
                    .rev()
                    .filter(|entry| self.visible_match(entry))
                    .nth(self.offset);
                self.detail = line.cloned().map(|line| LogDetail { line, scroll: 0 });
            }
            KeyCode::Char('j') | KeyCode::Down => self.offset = self.offset.saturating_sub(1),
            KeyCode::Char('k') | KeyCode::Up => {
                self.offset = (self.offset + 1).min(self.max_offset());
            }
            KeyCode::Char('g') | KeyCode::Home => self.offset = self.max_offset(),
            KeyCode::Char('G') | KeyCode::End => self.offset = 0,
            KeyCode::Char(level @ ('d' | 'i' | 'w' | 'e')) => {
                let level = match level {
                    'd' => "debug",
                    'i' => "info",
                    'w' => "warning",
                    _ => "error",
                };
                self.level = (self.level != Some(level)).then_some(level);
                self.offset = 0;
            }
            KeyCode::Left => self.horizontal = self.horizontal.saturating_sub(8),
            KeyCode::Right => self.horizontal = self.horizontal.saturating_add(8),
            KeyCode::Char('/') => self.searching = true,
            KeyCode::Esc => {
                self.query.clear();
                self.apply_query();
            }
            _ => (),
        }
    }

    pub(super) fn action(&mut self, id: Id) -> Action {
        match id {
            Id::PauseLogs => {
                if self.pause_at.take().is_some() {
                    self.offset = 0;
                } else {
                    self.pause_at = Some(self.serial);
                }
            }
            Id::LogLevel => {
                self.level = match self.level {
                    None => Some("debug"),
                    Some("debug") => Some("info"),
                    Some("info") => Some("warning"),
                    Some("warning") => Some("error"),
                    _ => None,
                };
                self.offset = 0;
            }
            _ => unreachable!("expected log action"),
        }
        Action::Continue
    }

    fn search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.searching = false,
            KeyCode::Esc => {
                self.searching = false;
                self.query.clear();
            }
            KeyCode::Backspace => {
                self.query.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && self.query.len() + ch.len_utf8() <= SEARCH_BYTES =>
            {
                self.query.push(ch);
            }
            _ => return,
        }
        self.apply_query();
    }

    fn apply_query(&mut self) {
        self.filter = self.query.to_lowercase();
        self.offset = 0;
        self.horizontal = 0;
    }

    pub(super) fn has_output(&self) -> bool {
        !self.entries.is_empty()
    }

    fn max_offset(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| self.visible_match(entry))
            .count()
            .saturating_sub(1)
    }

    pub(super) fn visible(&mut self, rows: u16) -> (Vec<&LogLine>, (usize, usize)) {
        let rows = usize::from(rows);
        let visible: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| self.visible_match(entry))
            .collect();
        // A cursor can reach the first line even when the whole log fits.
        self.offset = self.offset.min(visible.len().saturating_sub(1));
        let selected = visible.len() - self.offset;
        let start = selected.saturating_sub(rows);
        let end = (start + rows).min(visible.len());
        (visible[start..end].to_vec(), (selected, visible.len()))
    }

    fn matches(&self, entry: &LogLine) -> bool {
        fuzzy_match(&entry.lowercase, &self.filter)
            && self.level.is_none_or(|level| entry.level == level)
    }

    fn visible_match(&self, entry: &LogLine) -> bool {
        self.pause_at.is_none_or(|serial| entry.serial <= serial) && self.matches(entry)
    }

    fn export(&self, privacy_mask: bool) -> String {
        use std::fmt::Write;
        let mut text = String::new();
        for entry in self
            .entries
            .iter()
            .filter(|entry| self.visible_match(entry))
        {
            let _ = writeln!(text, "{}  {}", entry.label, entry.display(privacy_mask));
        }
        text
    }

    fn clipboard(&self, privacy_mask: bool) -> (String, bool) {
        let mut lines = Vec::new();
        let mut bytes = 0;
        for entry in self
            .entries
            .iter()
            .rev()
            .filter(|entry| self.visible_match(entry))
        {
            let text = entry.display(privacy_mask);
            let next = entry.label.len() + text.len() + 3;
            if bytes + next > CLIPBOARD_BYTES {
                return (lines.into_iter().rev().collect(), true);
            }
            lines.push(format!("{}  {text}\n", entry.label));
            bytes += next;
        }
        (lines.into_iter().rev().collect(), false)
    }
}

fn process_log_prefix(text: &str) -> (&'static str, &str) {
    let mut remaining = text.trim_start();
    // sing-box prints INFO[0000] or a timestamp followed by INFO.
    for _ in 0..4 {
        let (word, next) = remaining
            .split_once(char::is_whitespace)
            .unwrap_or((remaining, ""));
        let token = word.trim_matches(['[', ']', ':']);
        let level = token.split_once('[').map_or(token, |(level, _)| level);
        let severity = match normalized_level(&level.to_ascii_lowercase()) {
            "debug" => "debug",
            "info" => "info",
            "warning" => "warning",
            "error" => "error",
            _ => "",
        };
        if !severity.is_empty() && !next.is_empty() {
            return (severity, next.trim_start());
        }
        let numeric = token.trim_start_matches(['+', '-']);
        if !numeric.starts_with(|ch: char| ch.is_ascii_digit())
            || !numeric
                .chars()
                .all(|ch| ch.is_ascii_digit() || "-/:.TtZz+".contains(ch))
            || (!numeric.contains(['-', '/', ':']) && numeric == token)
        {
            break;
        }
        remaining = next.trim_start();
    }
    ("", text)
}

pub(super) fn display_text(text: &str) -> String {
    let plain = strip_ansi_escapes::strip(text);
    String::from_utf8_lossy(&plain)
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_wizard_validates_and_keeps_the_name_when_going_back() {
        let mut app = App::new(PathBuf::new());
        app.page = Page::Profiles;
        app.management
            .snapshot
            .subscriptions
            .push(management::SubscriptionSummary {
                name: "Existing".into(),
                enabled: true,
                nodes: 0,
                used: Some(0),
                total: None,
                expire: None,
                updated_at: None,
                needs_validation: false,
                ..Default::default()
            });
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let enter = key(KeyCode::Enter);
        let escape = key(KeyCode::Esc);

        assert!(matches!(
            app.management.add_subscription(),
            Action::Continue
        ));
        assert!(app.management.modal.is_some());
        app.management.paste("   ");
        assert!(matches!(app.key(enter), Action::Continue));
        app.management.paste("Existing ");
        assert!(matches!(app.key(enter), Action::Continue));
        assert!(matches!(app.key(escape), Action::Continue));
        assert!(
            app.management.modal.is_none(),
            "invalid names must stay on step one"
        );

        assert!(matches!(
            app.management.add_subscription(),
            Action::Continue
        ));
        app.management.paste("  Team  ");
        assert!(matches!(app.key(enter), Action::Continue));
        app.management.paste("ftp://example.test/list");
        assert!(matches!(app.key(enter), Action::Continue));
        assert!(app.management.modal.is_some());
        assert!(matches!(app.key(escape), Action::Continue));
        assert!(
            app.management.modal.is_some(),
            "Esc must return to step one"
        );

        assert!(matches!(app.key(enter), Action::Continue));
        let url = format!("https://example.test/{}", "query".repeat(2_000));
        app.management.paste(&format!("  {url}  "));
        match app.key(enter) {
            Action::Manage(management::Command::ImportSubscription {
                name,
                url: imported,
            }) => {
                assert_eq!(name, "Team");
                assert_eq!(imported, url);
            }
            _ => panic!("valid subscription should be sent to the importer"),
        }
        assert!(app.management.modal.is_none());
    }

    #[test]
    fn subscription_input_takes_priority_over_global_shortcuts() {
        let mut app = App::new(PathBuf::new());
        app.page = Page::Profiles;
        let key = |code| {
            let modifiers = if code == KeyCode::Char('Q') {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            KeyEvent::new(code, modifiers)
        };
        app.management.add_subscription();
        let name = "qQ10jk?:srv";
        for ch in name.chars() {
            assert!(matches!(app.key(key(KeyCode::Char(ch))), Action::Continue));
        }
        assert!(app.page == Page::Profiles);
        assert!(!app.help);
        assert!(matches!(app.key(key(KeyCode::Enter)), Action::Continue));

        let url = "https://example.test/qQ10jk?query=srv";
        for ch in url.chars() {
            assert!(matches!(app.key(key(KeyCode::Char(ch))), Action::Continue));
        }
        assert!(app.page == Page::Profiles);
        assert!(!app.help);
        assert!(matches!(
            app.key(key(KeyCode::Enter)),
            Action::Manage(management::Command::ImportSubscription {name: submitted, url: target})
                if submitted == name && target == url
        ));
    }

    #[test]
    fn exit_keys_never_bypass_stop_confirmation() {
        for help in [false, true] {
            for key in [
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT),
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ] {
                let mut app = App::new(PathBuf::new());
                app.event(Event::State(KernelState::Running {
                    pid: 123,
                    since: Instant::now(),
                    attached: true,
                }));
                app.help = help;
                assert!(matches!(
                    app.key(KeyEvent {
                        kind: KeyEventKind::Release,
                        ..key
                    }),
                    Action::Continue
                ));
                assert!(app.menu.is_none());
                assert!(matches!(app.key(key), Action::Continue));
                if help && key.modifiers.contains(KeyModifiers::CONTROL) {
                    assert!(!app.help && app.menu.is_none());
                    assert!(matches!(app.key(key), Action::Continue));
                }
                assert!(app.menu.is_some());
                let old = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
                assert!(matches!(app.key(old), Action::Continue));
                let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
                assert!(matches!(app.key(enter), Action::Continue));
                assert!(app.menu.is_none());
                app.request_quit();
                let stop = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
                assert!(matches!(
                    app.key(KeyEvent {
                        kind: KeyEventKind::Repeat,
                        ..stop
                    }),
                    Action::Continue
                ));
                assert!(matches!(app.key(stop), Action::Quit(ExitMode::Stop)));
            }
        }
    }

    #[test]
    fn migrated_profile_and_connection_keys_require_explicit_stop_confirmation() {
        for page in [Page::Profiles, Page::Connections] {
            let mut app = App::new(PathBuf::new());
            app.page = page;
            app.event(Event::State(KernelState::Running {
                pid: 123,
                since: Instant::now(),
                attached: false,
            }));
            let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
            assert!(matches!(app.key(key(KeyCode::Char('x'))), Action::Continue));
            assert!(app.explicit_confirm());
            assert!(matches!(app.key(key(KeyCode::Enter)), Action::Continue));
            assert!(app.confirm.is_none());
            app.key(key(KeyCode::Char('x')));
            assert!(matches!(
                app.key(key(KeyCode::Char('y'))),
                Action::Send(Command::Stop)
            ));
        }
    }

    #[test]
    fn dashboard_and_settings_offer_kernel_download_without_a_cached_release() {
        for page in [Page::Dashboard, Page::Settings] {
            let mut app = App::new(PathBuf::new());
            app.page = page;
            let key = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);

            assert!(matches!(
                app.key(key('u')),
                Action::Manage(management::Command::CheckUpdate)
            ));
            assert!(matches!(app.key(key('U')), Action::Continue));
            assert!(app.confirm.is_some());
            assert!(matches!(
                app.key(key('y')),
                Action::Manage(management::Command::InstallUpdate)
            ));
        }
    }

    #[test]
    fn scrolling_keeps_position_when_new_lines_arrive() {
        let mut logs = Logs::default();
        for number in 1..=3 {
            logs.push(LogStream::Stdout, &number.to_string());
        }
        assert_eq!(logs.visible(2).0[0].text, "2");
        logs.key(KeyCode::Char('g'));
        logs.push(LogStream::Stderr, "4");
        assert_eq!(logs.visible(2).0[0].text, "1");
        assert_eq!(logs.visible(20).1, (1, 4));
        logs.key(KeyCode::Enter);
        assert_eq!(logs.detail.as_ref().unwrap().line.text, "1");
        logs.detail_key(KeyCode::Esc);
        logs.key(KeyCode::Char('G'));
        assert_eq!(logs.visible(2).0[0].text, "3");
    }

    #[test]
    fn logs_parse_process_levels_and_pair_duplicates_in_either_order() {
        let mut logs = Logs::default();
        logs.log_feed(true);
        logs.push(LogStream::Stderr, "\x1b[36mINFO[0000]\x1b[0m connected");
        logs.push(LogStream::Stderr, "INFO[0000] connected");
        logs.push_level("info", "connected");
        logs.push_level("info", "connected");
        logs.push_level("debug", "checking route");
        logs.push(
            LogStream::Stdout,
            "+0800 2027-01-02 12:34:56 DEBUG checking route",
        );
        logs.push(LogStream::Stderr, "WARN: network unavailable");
        logs.push(LogStream::Stderr, "fatal: startup failed");
        let collected = logs
            .entries
            .iter()
            .map(|entry| (entry.label.as_str(), entry.text.as_str(), entry.source))
            .collect::<Vec<_>>();
        assert_eq!(
            collected,
            [
                ("info", "connected", LogSource::Api),
                ("info", "connected", LogSource::Api),
                ("debug", "checking route", LogSource::Api),
                ("warning", "network unavailable", LogSource::Stderr),
                ("error", "startup failed", LogSource::Stderr),
            ]
        );
        logs.key(KeyCode::Char('w'));
        assert_eq!(logs.visible(20).0[0].text, "network unavailable");
    }

    #[test]
    fn logs_preserve_unmatched_and_offline_output_across_log_feed_sessions() {
        let mut logs = Logs::default();
        logs.push(LogStream::Stderr, "ERROR[0000] config check failed");
        logs.push(LogStream::Stderr, "INFO before handshake");
        logs.log_feed(true);
        logs.push_level("info", "connected");
        logs.push(LogStream::Stderr, "INFO only from stderr");
        logs.log_feed(false);
        logs.push(LogStream::Stderr, "INFO connected");
        logs.log_feed(true);
        logs.push_level("info", "only from stderr");
        assert_eq!(logs.entries.len(), 6);
        assert_eq!(logs.entries[0].text, "config check failed");
        assert_eq!(logs.entries[3].source, LogSource::Stderr);
        assert_eq!(logs.entries[4].source, LogSource::Stderr);
    }

    #[test]
    fn logs_have_bounded_history_and_case_insensitive_search() {
        let mut logs = Logs::default();
        logs.push(LogStream::Stdout, "discarded");
        for _ in 1..LOG_CAPACITY {
            logs.push(LogStream::Stdout, "regular output");
        }
        logs.push(LogStream::Stderr, "an Error");
        assert_eq!(logs.entries.len(), LOG_CAPACITY);
        assert_eq!(logs.entries[0].text, "regular output");
        logs.query = "ERROR".into();
        logs.apply_query();
        let (visible, _) = logs.visible(10);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].text, "an Error");
    }

    #[test]
    fn logs_evict_by_bytes_and_keep_multibyte_lines_valid() {
        let mut logs = Logs::default();
        let line = "测试 ĐıḞ".repeat(LOG_INPUT_BYTES);
        for _ in 0..200 {
            logs.push_level("info", &line);
        }
        assert!(!logs.entries.is_empty());
        assert!(logs.entries.len() < 200);
        assert!(logs.bytes <= LOG_BYTE_CAPACITY);
        assert_eq!(
            logs.bytes,
            logs.entries.iter().map(LogLine::byte_len).sum::<usize>()
        );
        assert!(
            logs.entries
                .iter()
                .all(|entry| { entry.text.len() <= LOG_LINE_BYTES && entry.text.ends_with('…') })
        );
    }

    #[test]
    fn child_output_cannot_emit_terminal_control_characters() {
        assert_eq!(display_text("\x1b[2J\x1b]0;hidden\x07oops"), "oops");
    }

    #[test]
    fn pause_freezes_even_with_unused_screen_rows() {
        let mut logs = Logs::default();
        logs.push_level("warning", "first");
        logs.action(Id::PauseLogs);
        logs.push_level("warn", "while paused");
        assert_eq!(logs.visible(20).0.len(), 1);
        logs.action(Id::PauseLogs);
        assert_eq!(logs.visible(20).0.len(), 2);
    }

    #[test]
    fn log_copy_and_export_use_fuzzy_filter_pause_boundary_and_privacy() {
        let mut logs = Logs::default();
        logs.push(LogStream::Stdout, "connect via route example.test");
        logs.push(LogStream::Stderr, "other status");
        logs.query = "CVR".into();
        logs.apply_query();
        logs.action(Id::PauseLogs);
        logs.push(LogStream::Stdout, "connect via redacted late.test");

        assert_eq!(logs.visible(10).0.len(), 1);
        assert!(logs.export(false).contains("example.test"));
        assert!(!logs.export(false).contains("late.test"));
        let (clipboard, truncated) = logs.clipboard(true);
        assert!(!truncated);
        assert_eq!(clipboard, "stdout  connect via route [hidden]\n");
        assert_eq!(logs.export(true), clipboard);
    }

    #[test]
    fn enabling_privacy_masks_old_multiline_logs() {
        let mut app = App::new(PathBuf::new());
        app.page = Page::Logs;
        app.event(Event::Log(LogStream::Stdout, "dial fd00::1".into()));
        app.event(Event::Log(LogStream::Stdout, "\"short_id\": [".into()));
        app.event(Event::Log(LogStream::Stderr, "unrelated".into()));
        app.event(Event::Log(LogStream::Stdout, "\"previous-id\"".into()));
        app.event(Event::Log(LogStream::Stdout, "]".into()));
        app.management_event(management::Event::Snapshot(Box::new(
            crate::management::Snapshot {
                privacy_mask: true,
                ..Default::default()
            },
        )));

        let Action::CopyLogs(text, _) =
            app.key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT))
        else {
            panic!("expected the log clipboard action");
        };
        assert!(text.contains("unrelated"));
        assert!(text.contains(privacy::HIDDEN));
        assert!(!text.contains("fd00"));
        assert!(!text.contains("previous-id"));
    }

    #[test]
    fn diagnostics_and_privacy_shortcuts_are_isolated_during_input() {
        let mut app = App::new(PathBuf::new());
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(matches!(
            app.key(key(KeyCode::F(2))),
            Action::Manage(management::Command::Diagnose)
        ));
        assert!(app.management.modal.is_some());
        app.key(key(KeyCode::Esc));
        assert!(matches!(
            app.key(key(KeyCode::F(8))),
            Action::Manage(management::Command::TogglePrivacy)
        ));
        app.page = Page::Logs;
        app.key(key(KeyCode::Char('/')));
        assert!(matches!(app.key(key(KeyCode::F(2))), Action::Continue));
        assert!(matches!(app.key(key(KeyCode::F(8))), Action::Continue));
        let left_click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.hits
            .0
            .push((Rect::new(0, 0, 1, 1), Hit::Page(Page::Dashboard)));
        assert!(matches!(app.mouse(left_click), Action::Continue));
        assert!(app.page == Page::Logs);
        assert!(app.management.modal.is_none());
    }

    #[test]
    fn log_view_masks_sensitive_urls_but_keeps_diagnostics_readable() {
        let mut logs = Logs::default();
        logs.push(LogStream::Stderr, "failed at https://example.test/path?q=private while reading https://example.test/plain");
        let text = &logs.visible(20).0[0].text;
        assert!(!text.contains("private"));
        assert!(text.starts_with("failed at "));
        assert!(text.ends_with("https://example.test/…"));
        assert!(!text.contains("/plain"));
    }
}
