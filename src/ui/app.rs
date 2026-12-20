use std::{
    collections::VecDeque,
    path::PathBuf,
    time::{Duration, Instant},
};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use super::{
    manage::Management,
    runtime::{Runtime, normalized_level},
};
use crate::core::{Command, Event, ExitMode, KernelState, LogStream, NoticeLevel};
use crate::{clash_api, management};

const LOG_CAPACITY: usize = 1_000;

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
    Send(Command),
    Runtime(clash_api::Command),
    Confirm(&'static str, clash_api::Command),
    Manage(management::Command),
    Quit(ExitMode),
}

#[derive(Clone)]
pub(super) enum Hit {
    Page(Page),
    CheckKernelRelease,
    DownloadKernel,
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
    pub(super) config_path: PathBuf,
    pub(super) state: KernelState,
    pub(super) version: Option<String>,
    pub(super) memory: Option<u64>,
    pub(super) checking_config: bool,
    pub(super) pending_import_focus: Option<String>,
    pub(super) page: Page,
    pub(super) logs: Logs,
    pub(super) runtime: Runtime,
    pub(super) management: Management,
    pub(super) hits: HitMap,
    pub(super) confirm: Option<(&'static str, Action)>,
    pub(super) help: bool,
    pub(super) toast: Option<Toast>,
}

impl App {
    pub(super) fn new(config_path: PathBuf) -> Self {
        Self {
            config_path,
            state: KernelState::Stopped,
            version: None,
            memory: None,
            checking_config: false,
            pending_import_focus: None,
            page: Page::Dashboard,
            logs: Logs::default(),
            runtime: Runtime::default(),
            management: Management::default(),
            hits: HitMap::default(),
            confirm: None,
            help: false,
            toast: None,
        }
    }

    pub(super) fn runtime_event(&mut self, event: clash_api::Event) {
        if let clash_api::Event::Log(log) = event {
            self.logs.push_level(&log.level, &log.payload);
        } else if let Some((level, text)) = self.runtime.event(event) {
            self.notify(level, text);
        }
    }

    pub(super) fn management_event(&mut self, event: management::Event) {
        if let management::Event::SubscriptionImported { name, .. } = &event
            && self.pending_import_focus.as_ref() == Some(name)
        {
            self.pending_import_focus = None;
            if self.page == Page::Profiles
                && self.management.modal.is_none()
                && self.confirm.is_none()
                && !self.help
            {
                self.management.select_subscription(name);
            }
        }
        if let Some((level, text)) = self.management.event(event) {
            self.notify(level, text);
        }
    }

    pub(super) fn event(&mut self, event: Event) {
        match event {
            Event::Version(version) => self.version = Some(display_text(&version)),
            Event::State(state) => {
                self.state = state;
                self.memory = None;
            }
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

    pub(super) fn expire_notice(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|notice| notice.expires <= Instant::now())
        {
            self.toast = None;
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::Continue;
        }
        if self.pending_import_focus.is_some()
            && self.page == Page::Profiles
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            // A new interaction takes precedence over an eventual import result.
            self.pending_import_focus = None;
        }
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !self.management.input_modal_open()
        {
            return Action::Quit(ExitMode::Stop);
        }
        if let Some(action) = self.management.modal_key(key) {
            return action;
        }
        if let Some((_, action)) = self.confirm.take() {
            return if matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter) {
                action
            } else {
                Action::Continue
            };
        }
        if self.help {
            match key.code {
                KeyCode::Char('q') => return Action::Quit(ExitMode::Detach),
                KeyCode::Char('Q') => return Action::Quit(ExitMode::Stop),
                KeyCode::Esc | KeyCode::Char('?') => self.help = false,
                _ => (),
            }
            return Action::Continue;
        }
        if self.page == Page::Logs && self.logs.searching {
            self.logs.search_key(key);
            return Action::Continue;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Action::Continue;
        }
        if self.page == Page::Proxies && self.runtime.proxies.search.active {
            self.runtime.proxies.search.key(key);
            self.runtime.proxies.node = Default::default();
            return Action::Continue;
        }
        if self.page == Page::Connections && self.runtime.connections.search.active {
            self.runtime.connections.search.key(key);
            self.runtime.connections.cursor = Default::default();
            return Action::Continue;
        }
        match key.code {
            KeyCode::Char('q') => return Action::Quit(ExitMode::Detach),
            KeyCode::Char('Q') => return Action::Quit(ExitMode::Stop),
            KeyCode::Char('s') if !matches!(self.page, Page::Proxies | Page::Connections) => {
                return Action::Send(Command::Start);
            }
            KeyCode::Char('x') if !matches!(self.page, Page::Connections | Page::Profiles) => {
                return Action::Send(Command::Stop);
            }
            KeyCode::Char('r') if self.page != Page::Profiles => {
                return Action::Send(Command::Restart);
            }
            KeyCode::Char('v') => return Action::Send(Command::Check),
            KeyCode::Char('u' | 'U') if matches!(self.page, Page::Dashboard | Page::Settings) => {
                return self.kernel_update(key.code == KeyCode::Char('U'));
            }
            KeyCode::Char('m') if self.page == Page::Dashboard => return self.runtime.next_mode(),
            KeyCode::Char('1'..='6') => {
                if let KeyCode::Char(ch) = key.code {
                    self.page = Page::ALL[ch as usize - '1' as usize];
                }
            }
            KeyCode::Char('0') => self.page = Page::Settings,
            KeyCode::Tab | KeyCode::Char('l') => self.page = self.page.adjacent(true),
            KeyCode::BackTab | KeyCode::Char('h') => self.page = self.page.adjacent(false),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('E') if self.page == Page::Logs => {
                return Action::Manage(management::Command::ExportLogs(self.logs.export()));
            }
            code if self.page == Page::Logs => self.logs.key(code),
            code if self.page == Page::Proxies => return self.runtime.proxy_key(code),
            code if self.page == Page::Connections => return self.runtime.connections.key(code),
            code => {
                return self.management.key(
                    self.page,
                    code,
                    &mut self.confirm,
                    self.runtime.rules.len(),
                );
            }
        }
        Action::Continue
    }

    fn kernel_update(&mut self, download: bool) -> Action {
        if self.management.busy.is_some() {
            self.notify(
                NoticeLevel::Warning,
                "Another management operation is in progress".into(),
            );
            return Action::Continue;
        }
        if download {
            self.confirm = Some((
                "Download or update the official sing-box kernel?",
                Action::Manage(management::Command::InstallUpdate),
            ));
            Action::Continue
        } else {
            Action::Manage(management::Command::CheckUpdate)
        }
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Action {
        if self.help || self.confirm.is_some() || self.management.modal.is_some() {
            return Action::Continue;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let position = Position::new(mouse.column, mouse.row);
                if let Some((_, hit)) = self.hits.0.iter().find(|(area, _)| area.contains(position))
                {
                    self.pending_import_focus = None;
                    return match hit.clone() {
                        Hit::Page(page) => {
                            self.page = page;
                            Action::Continue
                        }
                        Hit::CheckKernelRelease => self.kernel_update(false),
                        Hit::DownloadKernel => self.kernel_update(true),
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

pub(super) struct LogLine {
    pub(super) label: String,
    pub(super) level: String,
    pub(super) text: String,
    lowercase: String,
    serial: u64,
}

#[derive(Default)]
pub(super) struct Logs {
    entries: VecDeque<LogLine>,
    offset: usize,
    rows: usize,
    pub(super) horizontal: u16,
    pub(super) searching: bool,
    pub(super) query: String,
    pub(super) pause_at: Option<u64>,
    pub(super) level: Option<&'static str>,
    filter: String,
    serial: u64,
}

impl Logs {
    fn push(&mut self, stream: LogStream, text: &str) {
        let label = match stream {
            LogStream::Stdout => "stdout",
            LogStream::Stderr => "stderr",
        };
        self.push_labeled(label, "", text);
    }

    fn push_level(&mut self, level: &str, text: &str) {
        let level = display_text(level).to_lowercase();
        let level = normalized_level(&level);
        self.push_labeled(level, level, text);
    }

    fn push_labeled(&mut self, label: &str, level: &str, text: &str) {
        let text = management::redact_log(&display_text(text), "");
        let lowercase = text.to_lowercase();
        if self.pause_at.is_none()
            && self.offset > 0
            && lowercase.contains(&self.filter)
            && self.level.is_none_or(|selected| level == selected)
        {
            self.offset += 1;
        }
        if self.entries.len() == LOG_CAPACITY {
            self.entries.pop_front();
        }
        self.serial += 1;
        self.entries.push_back(LogLine {
            label: label.into(),
            level: level.into(),
            text,
            lowercase,
            serial: self.serial,
        });
    }

    fn key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('j') | KeyCode::Down => self.offset = self.offset.saturating_sub(1),
            KeyCode::Char('k') | KeyCode::Up => {
                self.offset = (self.offset + 1).min(self.max_offset());
            }
            KeyCode::Char('g') | KeyCode::Home => self.offset = self.max_offset(),
            KeyCode::Char('G') | KeyCode::End => self.offset = 0,
            KeyCode::Char(' ') => {
                if self.pause_at.take().is_some() {
                    self.offset = 0;
                } else {
                    self.pause_at = Some(self.serial);
                }
            }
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
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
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

    fn max_offset(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| self.visible_match(entry))
            .count()
            .saturating_sub(self.rows.max(1))
    }

    pub(super) fn visible(&mut self, rows: u16) -> Vec<&LogLine> {
        self.rows = usize::from(rows);
        let visible: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| self.visible_match(entry))
            .collect();
        self.offset = self
            .offset
            .min(visible.len().saturating_sub(self.rows.max(1)));
        let end = visible.len() - self.offset;
        visible[end.saturating_sub(self.rows)..end].to_vec()
    }

    pub(super) fn following(&self) -> bool {
        self.offset == 0
    }

    fn matches(&self, entry: &LogLine) -> bool {
        entry.lowercase.contains(&self.filter)
            && self.level.is_none_or(|level| entry.level == level)
    }

    fn visible_match(&self, entry: &LogLine) -> bool {
        self.pause_at.is_none_or(|serial| entry.serial <= serial) && self.matches(entry)
    }

    fn export(&self) -> String {
        use std::fmt::Write;
        let mut text = String::new();
        for entry in self.entries.iter().filter(|entry| self.matches(entry)) {
            let _ = writeln!(text, "{}  {}", entry.label, entry.text);
        }
        text
    }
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
                used: 0,
                total: None,
                expire: None,
            });
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let enter = key(KeyCode::Enter);
        let escape = key(KeyCode::Esc);

        app.key(key(KeyCode::Right));
        assert!(matches!(app.key(key(KeyCode::Char('a'))), Action::Continue));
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

        assert!(matches!(app.key(key(KeyCode::Char('a'))), Action::Continue));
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
        app.key(key(KeyCode::Char('a')));
        let name = "qQ10jk?srv";
        for ch in name.chars() {
            assert!(matches!(app.key(key(KeyCode::Char(ch))), Action::Continue));
        }
        assert!(matches!(
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Continue
        ));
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
    fn exit_keys_choose_detach_or_stop_on_a_page_and_in_help() {
        for help in [false, true] {
            let mut app = App::new(PathBuf::new());
            app.help = help;
            let detach = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
            let stop = KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::SHIFT);
            let interrupt = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

            assert!(matches!(app.key(detach), Action::Quit(ExitMode::Detach)));
            assert!(matches!(app.key(stop), Action::Quit(ExitMode::Stop)));
            assert!(matches!(app.key(interrupt), Action::Quit(ExitMode::Stop)));
            assert!(matches!(
                app.key(KeyEvent {
                    kind: KeyEventKind::Release,
                    ..stop
                }),
                Action::Continue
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
        assert_eq!(logs.visible(2)[0].text, "2");
        logs.key(KeyCode::Char('g'));
        logs.push(LogStream::Stderr, "4");
        assert_eq!(logs.visible(2)[0].text, "1");
        logs.key(KeyCode::Char('G'));
        assert_eq!(logs.visible(2)[0].text, "3");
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
        let visible = logs.visible(10);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].text, "an Error");
    }

    #[test]
    fn child_output_cannot_emit_terminal_control_characters() {
        assert_eq!(display_text("\x1b[2J\x1b]0;hidden\x07oops"), "oops");
    }

    #[test]
    fn pause_freezes_even_with_unused_screen_rows() {
        let mut logs = Logs::default();
        logs.push_level("warning", "first");
        logs.key(KeyCode::Char(' '));
        logs.push_level("warn", "while paused");
        assert_eq!(logs.visible(20).len(), 1);
        logs.key(KeyCode::Char(' '));
        assert_eq!(logs.visible(20).len(), 2);
    }

    #[test]
    fn log_view_masks_sensitive_urls_but_keeps_diagnostics_readable() {
        let mut logs = Logs::default();
        logs.push(LogStream::Stderr, "failed at https://example.test/path?q=private while reading https://example.test/plain");
        let text = &logs.visible(20)[0].text;
        assert!(!text.contains("private"));
        assert!(text.starts_with("failed at "));
        assert!(text.ends_with("https://example.test/plain"));
    }
}
