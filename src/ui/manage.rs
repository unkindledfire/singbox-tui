use std::borrow::Cow;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Clear, Gauge, Paragraph, Wrap},
};

use crate::{
    clash_api::Rule,
    core::NoticeLevel,
    management::{Command, Event, Snapshot, SubscriptionSummary, Template},
    privacy,
};

use super::{
    app::{Action, App, Hit, HitMap, Page, display_text},
    runtime::{Cursor, bytes, selected},
    view::{centered, column, elide, focus_panel, focus_row, panel},
};

#[derive(Default)]
pub(super) struct Management {
    pub snapshot: Snapshot,
    pub busy: Option<&'static str>,
    pub modal: Option<Modal>,
    subscriptions: Cursor,
    profiles: Cursor,
    rules: Cursor,
    settings: Cursor,
    settings_horizontal: u16,
    pub(super) focus_profiles: bool,
}

pub(super) enum Modal {
    AddSubscription(SubscriptionInput),
    Form {
        title: String,
        input: FormInput,
        kind: FormKind,
        masked: bool,
    },
    Preview {
        text: String,
        scroll: u16,
        horizontal: u16,
    },
    Diagnostic {
        text: String,
        scroll: u16,
        horizontal: u16,
    },
}

pub(super) enum FormKind {
    Subscription(Option<usize>),
    Local,
    Profile,
    Network,
}

#[derive(Default)]
pub(super) struct SubscriptionInput {
    name: FormInput,
    url: Option<FormInput>,
    error: Option<&'static str>,
}

impl SubscriptionInput {
    fn active(&mut self) -> &mut FormInput {
        self.url.as_mut().unwrap_or(&mut self.name)
    }

    fn key(&mut self, key: KeyEvent, subscriptions: &[SubscriptionSummary]) -> Option<Command> {
        if key.code != KeyCode::Enter {
            self.error = None;
            self.active().key(key);
            return None;
        }

        let name = self.name.text.trim();
        if let Some(url) = &self.url {
            let url = url.text.trim();
            if !(url.starts_with("http://") || url.starts_with("https://"))
                || url.chars().any(|ch| ch.is_whitespace() || ch.is_control())
                || !url::Url::parse(url).is_ok_and(|parsed| parsed.has_host())
            {
                self.error = Some("Enter a valid URL starting with http:// or https://.");
                return None;
            }
            return Some(Command::ImportSubscription {
                name: name.to_owned(),
                url: url.to_owned(),
            });
        }

        self.error = if name.is_empty() {
            Some("Subscription name is required.")
        } else if subscriptions.iter().any(|sub| sub.name.trim() == name) {
            Some("A subscription already uses this name.")
        } else {
            self.url = Some(FormInput::default());
            None
        };
        None
    }

    fn paste(&mut self, pasted: &str) {
        let text: String = pasted
            .chars()
            .filter_map(|ch| match ch {
                '\r' | '\n' | '\t' => Some(' '),
                ch if ch.is_control() => None,
                ch => Some(ch),
            })
            .collect();
        let input = self.active();
        self.error = if text.len() > FormInput::LIMIT.saturating_sub(input.text.len()) {
            Some("Pasted text exceeds the input limit.")
        } else {
            input.insert(&text);
            None
        };
    }
}

#[derive(Default)]
pub(super) struct FormInput {
    text: String,
    cursor: usize,
}

impl FormInput {
    const LIMIT: usize = 128 * 1024;

    fn insert(&mut self, text: &str) {
        let remaining = Self::LIMIT.saturating_sub(self.text.len());
        let end = text.floor_char_boundary(remaining.min(text.len()));
        self.text.insert_str(self.cursor, &text[..end]);
        self.cursor += end;
    }

    fn visible_line(&self, width: u16) -> Line<'_> {
        let (before, after) = self.text.split_at(self.cursor);
        let before_span = Span::raw(before);
        let columns = || {
            before_span
                .styled_graphemes(Style::default())
                .map(|grapheme| {
                    (
                        grapheme.symbol.len(),
                        usize::from(grapheme.symbol.cell_width()),
                    )
                })
        };
        let visible_before = usize::from(width.saturating_sub(1));
        let width_before: usize = columns().map(|(_, width)| width).sum();
        let mut skip = width_before.saturating_sub(visible_before);
        let mut start = 0;
        for (bytes, width) in columns() {
            if skip == 0 {
                break;
            }
            start += bytes;
            skip = skip.saturating_sub(width);
        }
        Line::from(vec![
            Span::raw(&before[start..]),
            Span::raw("▏"),
            Span::raw(after),
        ])
        .style(selected(true))
    }

    fn private_line(&self, width: u16) -> Line<'static> {
        let width = usize::from(width.saturating_sub(1));
        let (before, after) = self.text.split_at(self.cursor);
        let before = before.chars().rev().take(width).count();
        let after = after.chars().take(width - before).count();
        Line::raw(format!("{}▏{}", "•".repeat(before), "•".repeat(after))).style(selected(true))
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |index| self.cursor + index)
    }

    fn vertical(&mut self, up: bool) {
        let start = self.line_start();
        let column = self.text[start..self.cursor].chars().count();
        let range = if up && start > 0 {
            let end = start - 1;
            let start = self.text[..end].rfind('\n').map_or(0, |index| index + 1);
            start..end
        } else if !up && self.line_end() < self.text.len() {
            let start = self.line_end() + 1;
            let end = self.text[start..]
                .find('\n')
                .map_or(self.text.len(), |index| start + index);
            start..end
        } else {
            return;
        };
        self.cursor = self.text[range.clone()]
            .char_indices()
            .nth(column)
            .map_or(range.end, |(index, _)| range.start + index);
    }

    fn key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Backspace => {
                let previous = self.previous();
                self.text.replace_range(previous..self.cursor, "");
                self.cursor = previous;
            }
            KeyCode::Delete => self.text.replace_range(self.cursor..self.next(), ""),
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Up => self.vertical(true),
            KeyCode::Down => self.vertical(false),
            KeyCode::Enter => self.insert("\n"),
            KeyCode::Char(ch)
                if !ch.is_control() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.insert(ch.encode_utf8(&mut [0; 4]))
            }
            _ => (),
        }
    }
}

impl Management {
    pub fn diagnose(&mut self) -> Action {
        self.modal = Some(Modal::Diagnostic {
            text: String::new(),
            scroll: 0,
            horizontal: 0,
        });
        Action::Manage(Command::Diagnose)
    }

    pub fn input_modal_open(&self) -> bool {
        matches!(
            self.modal,
            Some(Modal::AddSubscription(_) | Modal::Form { .. })
        )
    }

    pub fn select_subscription(&mut self, name: &str) {
        if let Some(index) = self
            .snapshot
            .subscriptions
            .iter()
            .position(|sub| sub.name == name)
        {
            self.subscriptions.index = index;
            self.focus_profiles = false;
        }
    }

    pub fn event(&mut self, event: Event) -> Option<(NoticeLevel, String)> {
        match event {
            Event::Snapshot(snapshot) => {
                self.snapshot = snapshot;
                self.subscriptions.clamp(self.snapshot.subscriptions.len());
                self.profiles.clamp(self.snapshot.profiles.len());
            }
            Event::SubscriptionImported { message, .. } => {
                let next = if self.snapshot.profiles.is_empty() {
                    "3 Profiles · A Create a profile"
                } else {
                    "3 Profiles · → then Enter to apply"
                };
                return Some((NoticeLevel::Info, format!("{message}\n{next}")));
            }
            Event::Notice(result) => {
                return Some(match result {
                    Ok(text) => (NoticeLevel::Info, text),
                    Err(text) => (NoticeLevel::Error, text),
                });
            }
            Event::Busy(busy) => self.busy = busy,
            Event::Form { .. } | Event::Preview(_)
                if self.input_modal_open()
                    || matches!(self.modal, Some(Modal::Diagnostic { .. })) => {}
            Event::Form { title, text, index } => {
                self.modal = Some(Modal::Form {
                    title,
                    input: FormInput { text, cursor: 0 },
                    kind: FormKind::Subscription(index),
                    masked: true,
                });
            }
            Event::Preview(text) => {
                self.modal = Some(Modal::Preview {
                    text,
                    scroll: 0,
                    horizontal: 0,
                })
            }
            Event::Diagnostic(report) => {
                if let Some(Modal::Diagnostic {
                    text,
                    scroll,
                    horizontal,
                }) = &mut self.modal
                {
                    *text = report;
                    *scroll = 0;
                    *horizontal = 0;
                }
            }
            Event::EditFile(_) => (),
        }
        None
    }

    pub fn modal_key(&mut self, key: KeyEvent) -> Option<Action> {
        let modal = self.modal.as_mut()?;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            if let Modal::AddSubscription(input) = modal
                && input.url.take().is_some()
            {
                input.error = None;
            } else {
                self.modal = None;
            }
            return Some(Action::Continue);
        }
        match modal {
            Modal::AddSubscription(input) => {
                if let Some(command) = input.key(key, &self.snapshot.subscriptions) {
                    self.modal = None;
                    return Some(Action::Manage(command));
                }
            }
            Modal::Form { input, masked, .. } => match key.code {
                KeyCode::Char('s') if control => {
                    if let Some(Modal::Form { input, kind, .. }) = self.modal.take() {
                        let text = input.text;
                        let command = match kind {
                            FormKind::Subscription(index) => {
                                Command::SaveSubscription { index, text }
                            }
                            FormKind::Local => Command::ImportLocal(text),
                            FormKind::Profile => Command::CreateProfile(text.trim().to_owned()),
                            FormKind::Network => Command::SetNetwork(text),
                        };
                        return Some(Action::Manage(command));
                    }
                }
                KeyCode::Char('o') if control && !self.snapshot.privacy_mask => *masked = !*masked,
                KeyCode::Char('u') if control => *input = FormInput::default(),
                _ => input.key(key),
            },
            Modal::Diagnostic { text, .. }
                if key.code == KeyCode::Char('E') && !text.is_empty() =>
            {
                return Some(Action::Manage(Command::ExportDiagnostic(text.clone())));
            }
            Modal::Diagnostic { text, .. }
                if key.code == KeyCode::Char('r') && !text.is_empty() =>
            {
                return Some(self.diagnose());
            }
            Modal::Preview {
                text,
                scroll,
                horizontal,
            }
            | Modal::Diagnostic {
                text,
                scroll,
                horizontal,
            } => match key.code {
                KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => *scroll = 0,
                KeyCode::Char('G') | KeyCode::End => {
                    *scroll = text
                        .lines()
                        .count()
                        .saturating_sub(1)
                        .min(usize::from(u16::MAX)) as u16
                }
                KeyCode::Left | KeyCode::Char('h') => *horizontal = horizontal.saturating_sub(8),
                KeyCode::Right | KeyCode::Char('l') => *horizontal = horizontal.saturating_add(8),
                _ => (),
            },
        }
        Some(Action::Continue)
    }

    pub fn paste(&mut self, pasted: &str) {
        match &mut self.modal {
            Some(Modal::AddSubscription(input)) => input.paste(pasted),
            Some(Modal::Form { input, .. }) => {
                let clean: String = pasted
                    .chars()
                    .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                    .collect();
                input.insert(&clean);
            }
            _ => (),
        }
    }

    pub fn key(
        &mut self,
        page: Page,
        code: KeyCode,
        confirm: &mut Option<(Cow<'static, str>, Action)>,
        rule_count: usize,
    ) -> Action {
        let command = match page {
            Page::Profiles => {
                let subscription = self.subscriptions.index;
                let profile = self.profiles.index;
                let has_sub = subscription < self.snapshot.subscriptions.len();
                let has_profile = profile < self.snapshot.profiles.len();
                match code {
                    KeyCode::Left => {
                        self.focus_profiles = false;
                        return Action::Continue;
                    }
                    KeyCode::Right => {
                        self.focus_profiles = true;
                        return Action::Continue;
                    }
                    KeyCode::Char('a') => {
                        self.focus_profiles = false;
                        self.modal = Some(Modal::AddSubscription(SubscriptionInput::default()));
                        return Action::Continue;
                    }
                    KeyCode::Char('A') => {
                        self.focus_profiles = true;
                        self.modal = Some(Modal::Form {
                            title: "New profile".into(),
                            input: FormInput::default(),
                            kind: FormKind::Profile,
                            masked: false,
                        });
                        return Action::Continue;
                    }
                    KeyCode::Char('i') => {
                        self.modal = Some(Modal::Form {
                            title: "Import local node · URI or JSON".into(),
                            input: FormInput::default(),
                            kind: FormKind::Local,
                            masked: true,
                        });
                        return Action::Continue;
                    }
                    KeyCode::Char('e') if !self.focus_profiles && has_sub => {
                        Command::EditSubscription(subscription)
                    }
                    KeyCode::Char('e') if self.focus_profiles && has_profile => {
                        Command::EditProfile(profile)
                    }
                    KeyCode::Char('o') if self.focus_profiles && has_profile => {
                        Command::EditRaw(profile)
                    }
                    KeyCode::Char('r') if !self.focus_profiles && has_sub => {
                        Command::RefreshSubscription(subscription)
                    }
                    KeyCode::Char(' ') if !self.focus_profiles && has_sub => {
                        Command::ToggleSubscription(subscription)
                    }
                    KeyCode::Enter if self.focus_profiles && has_profile => {
                        Command::ActivateProfile(profile)
                    }
                    KeyCode::Char('p') => Command::Preview,
                    KeyCode::Char('B') => {
                        *confirm = Some((
                            "Roll back to the last working configuration?".into(),
                            Action::Manage(Command::Rollback),
                        ));
                        return Action::Continue;
                    }
                    KeyCode::Char('x') if !self.focus_profiles && has_sub => {
                        *confirm = Some((
                            "Delete this subscription and its cached nodes?".into(),
                            Action::Manage(Command::RemoveSubscription(subscription)),
                        ));
                        return Action::Continue;
                    }
                    KeyCode::Char('x') if self.focus_profiles && has_profile => {
                        *confirm = Some((
                            "Delete this profile?".into(),
                            Action::Manage(Command::RemoveProfile(profile)),
                        ));
                        return Action::Continue;
                    }
                    code => {
                        if self.focus_profiles {
                            self.profiles.key(code, self.snapshot.profiles.len());
                        } else {
                            self.subscriptions
                                .key(code, self.snapshot.subscriptions.len());
                        }
                        return Action::Continue;
                    }
                }
            }
            Page::Rules => match code {
                KeyCode::Char('a') => Command::EditTemplate(Template::Routing),
                KeyCode::Char('d') => Command::EditTemplate(Template::Dns),
                KeyCode::Char('n') => Command::EditTemplate(Template::Inbounds),
                KeyCode::Char('R') => return Action::Runtime(crate::clash_api::Command::Refresh),
                code => {
                    self.rules.key(code, rule_count);
                    return Action::Continue;
                }
            },
            Page::Settings => match code {
                KeyCode::Char('e') => Command::EditSettings,
                KeyCode::Char('M') => Command::ToggleGithubMirror,
                KeyCode::Char('n') => {
                    match toml::to_string_pretty(&self.snapshot.network) {
                        Ok(text) => {
                            self.modal = Some(Modal::Form {
                                title: "Network settings".into(),
                                input: FormInput { text, cursor: 0 },
                                kind: FormKind::Network,
                                masked: false,
                            });
                        }
                        Err(_) => {
                            self.event(Event::Preview("Could not open network settings".into()));
                        }
                    }
                    return Action::Continue;
                }
                KeyCode::Left => {
                    self.settings_horizontal = self.settings_horizontal.saturating_sub(8);
                    return Action::Continue;
                }
                KeyCode::Right => {
                    self.settings_horizontal = self.settings_horizontal.saturating_add(8);
                    return Action::Continue;
                }
                code => {
                    self.settings
                        .key(code, settings_lines(&self.snapshot).len());
                    return Action::Continue;
                }
            },
            Page::Dashboard => match code {
                KeyCode::Char('L') => {
                    *confirm = Some((
                        "Change LAN access for the mixed listener?".into(),
                        Action::Manage(Command::ToggleLan),
                    ));
                    return Action::Continue;
                }
                KeyCode::Char('T') => Command::ToggleTun,
                KeyCode::Char('P') => Command::ToggleSystemProxy,
                _ => return Action::Continue,
            },
            _ => return Action::Continue,
        };
        Action::Manage(command)
    }

    pub fn click(&mut self, hit: Hit) -> Action {
        match hit {
            Hit::Subscription(index) => {
                self.focus_profiles = false;
                self.subscriptions.index = index;
            }
            Hit::Profile(index) => {
                self.focus_profiles = true;
                self.profiles.index = index;
            }
            _ => (),
        }
        Action::Continue
    }
}

pub(super) fn draw_profiles(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &mut Management,
    hits: &mut HitMap,
) {
    let split = area.width >= 57;
    let (subscriptions, profiles) = if split {
        let [subscriptions, profiles] =
            Layout::horizontal([Constraint::Percentage(60), Constraint::Min(0)]).areas(area);
        (subscriptions, profiles)
    } else if view.focus_profiles {
        (Rect::default(), area)
    } else {
        (area, Rect::default())
    };
    if !subscriptions.is_empty() {
        let focused = !view.focus_profiles;
        let pane = focus_panel(frame, subscriptions, "Subscriptions", focused);
        let [list, quota, status] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(u16::from(pane.height >= 3)),
            Constraint::Length(u16::from(pane.height >= 5)),
        ])
        .areas(pane);
        let range = view
            .subscriptions
            .window(view.snapshot.subscriptions.len(), list.height);
        let mut lines = Vec::new();
        for (row, index) in range.enumerate() {
            hits.row(list, row, Hit::Subscription(index));
            let sub = &view.snapshot.subscriptions[index];
            let nodes = if sub.needs_validation {
                format!("{} pending", sub.nodes)
            } else {
                format!("{} nodes", sub.nodes)
            };
            let name = format!(
                "{} {}",
                if sub.enabled { "●" } else { "○" },
                visible(&sub.name, view.snapshot.privacy_mask)
            );
            lines.push(summary_row(
                &name,
                &nodes,
                list.width,
                focus_row(index == view.subscriptions.index, focused),
            ));
        }
        if lines.is_empty() {
            lines.push(Line::raw("a Import a subscription"));
        }
        frame.render_widget(Paragraph::new(lines), list);
        if let Some(sub) = view.snapshot.subscriptions.get(view.subscriptions.index) {
            let summary = quota_label(sub);
            if let Some(total) = sub.total.filter(|total| *total > 0) {
                let ratio = (sub.used as f64 / total as f64).min(1.0);
                frame.render_widget(
                    Gauge::default()
                        .ratio(ratio)
                        .label(summary)
                        .gauge_style(Style::default().fg(Color::Cyan)),
                    quota,
                );
            } else {
                frame.render_widget(Line::raw(summary), quota);
            }
            let updated = timestamp(sub.updated_at).map_or_else(
                || "Never updated".into(),
                |time| {
                    format!(
                        "Updated {:02}-{:02} {:02}:{:02}Z",
                        time.month() as u8,
                        time.day(),
                        time.hour(),
                        time.minute()
                    )
                },
            );
            frame.render_widget(
                Line::raw(format!("{}  ·  {updated}", expiry(sub.expire)))
                    .style(Style::default().fg(Color::Gray)),
                status,
            );
        }
    }
    if !profiles.is_empty() {
        let focused = view.focus_profiles;
        let pane = focus_panel(frame, profiles, "Profiles", focused);
        let range = view
            .profiles
            .window(view.snapshot.profiles.len(), pane.height);
        let mut lines = Vec::new();
        for (row, index) in range.enumerate() {
            hits.row(pane, row, Hit::Profile(index));
            let profile = &view.snapshot.profiles[index];
            let kind = if profile.raw { "JSON" } else { "managed" };
            let name = format!(
                "{} {}",
                if profile.active { "●" } else { "○" },
                visible(&profile.name, view.snapshot.privacy_mask)
            );
            lines.push(summary_row(
                &name,
                kind,
                pane.width,
                focus_row(index == view.profiles.index, focused),
            ));
        }
        if lines.is_empty() {
            lines.push(Line::raw("A Create a profile"));
        }
        frame.render_widget(Paragraph::new(lines), pane);
    }
}

fn summary_row(name: &str, detail: &str, width: u16, style: Style) -> Line<'static> {
    let name_width = width.saturating_sub(detail.cell_width() + 2);
    if name_width >= 4 {
        Line::from(vec![
            Span::raw(format!("{}  ", column(name, name_width))),
            Span::styled(detail.to_owned(), Style::default().fg(Color::Gray)),
        ])
        .style(style)
    } else {
        Line::styled(elide(name, width), style)
    }
}

fn quota_label(sub: &SubscriptionSummary) -> String {
    let remaining = sub.total.map_or_else(
        || "unknown".into(),
        |total| bytes(total.saturating_sub(sub.used)),
    );
    format!("{} used  ·  {remaining} left", bytes(sub.used))
}

fn expiry(timestamp: Option<u64>) -> String {
    expiry_date(timestamp).map_or_else(
        || "No expiry reported".into(),
        |date| format!("Expires {date}"),
    )
}

fn expiry_date(timestamp: Option<u64>) -> Option<time::Date> {
    self::timestamp(timestamp).map(|date| date.date())
}

fn timestamp(timestamp: Option<u64>) -> Option<time::OffsetDateTime> {
    let timestamp = i64::try_from(timestamp?).ok()?;
    time::OffsetDateTime::from_unix_timestamp(timestamp).ok()
}

pub(super) fn draw_overview(frame: &mut Frame<'_>, area: Rect, snapshot: &Snapshot) {
    let inner = panel(frame, area, " Subscription quotas ");
    let capacity = usize::from(inner.height);
    let subscriptions = snapshot
        .subscriptions
        .iter()
        .filter(|sub| sub.enabled)
        .take(capacity);
    let mut spare_rows = capacity - subscriptions.clone().count();
    let mut lines = Vec::with_capacity(capacity);

    for sub in subscriptions {
        let name = visible(&sub.name, snapshot.privacy_mask);
        let remaining = sub.total.map(|total| bytes(total.saturating_sub(sub.used)));
        let date = expiry_date(sub.expire);
        let allowance = remaining.as_ref().map_or_else(
            || "Allowance unknown".into(),
            |amount| format!("{amount} remaining"),
        );
        let expiry = date.map_or_else(
            || "No expiry reported".into(),
            |date| format!("Expires {date}"),
        );
        let details = format!("{allowance}  {expiry}");
        let name_width = inner.width.saturating_sub(details.cell_width() + 2);
        if name.cell_width() <= name_width && name_width > 0 {
            lines.push(Line::raw(format!("{name}  {details}")));
            continue;
        }

        let allowance =
            remaining.map_or_else(|| "Quota unknown".into(), |amount| format!("{amount} left"));
        let date = date.map_or_else(|| "No expiry".into(), |date| date.to_string());
        let compact = format!("{allowance}  ·  {date}");
        if spare_rows > 0 {
            let details = if details.cell_width() <= inner.width {
                &details
            } else {
                &compact
            };
            lines.push(Line::raw(elide(&name, inner.width)));
            lines.push(Line::raw(elide(details, inner.width)));
            spare_rows -= 1;
        } else {
            let name_width = inner.width.saturating_sub(compact.cell_width() + 2);
            let line = if name_width >= 4 {
                format!("{}  {compact}", elide(&name, name_width))
            } else {
                elide(&compact, inner.width)
            };
            lines.push(Line::raw(line));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(super) fn draw_rules(frame: &mut Frame<'_>, area: Rect, rules: &[Rule], view: &mut Management) {
    let inner = panel(frame, area, " Active routing rules ");
    let range = view.rules.window(rules.len(), inner.height);
    let lines = range
        .map(|index| {
            let item = &rules[index];
            Line::styled(
                format!(
                    "{}  {}  →  {}",
                    visible(&item.kind, view.snapshot.privacy_mask),
                    visible(&item.payload, view.snapshot.privacy_mask),
                    visible(&item.proxy, view.snapshot.privacy_mask)
                ),
                selected(index == view.rules.index),
            )
        })
        .collect::<Vec<_>>();
    if rules.is_empty() {
        frame.render_widget(Line::raw("No rules reported by the running kernel"), inner);
    } else {
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

fn settings_lines(data: &Snapshot) -> [String; 15] {
    let network = &data.network;
    let state = |enabled| if enabled { "On" } else { "Off" };
    let port = |port: u16| {
        if port == 0 {
            "—".into()
        } else {
            port.to_string()
        }
    };
    [
        format!(
            "[M] Download mirror  {}",
            if data.github_mirror {
                "v4.gh-proxy.org"
            } else {
                "Off"
            }
        ),
        format!("[F8] Privacy mask  {}", state(data.privacy_mask)),
        format!(
            "[n]  Network settings  ·  TUN {}  ·  LAN {}",
            state(network.tun),
            state(network.allow_lan)
        ),
        format!(
            "TUN stack preference  {}",
            visible(&network.tun_stack, data.privacy_mask)
        ),
        format!(
            "TUN auto route  {}  ·  auto redirect  {}",
            state(network.tun_auto_route),
            state(network.tun_auto_redirect)
        ),
        format!(
            "Filter IPv6 when disabled  {}",
            state(network.tun_filter_ipv6)
        ),
        format!("Kernel  {}", visible(&data.kernel, data.privacy_mask)),
        format!("Runtime control port  {}", port(data.api_port)),
        format!(
            "API secret  {}",
            if data.has_api_secret {
                "configured"
            } else {
                "unset"
            }
        ),
        format!("Mixed port  {}", port(data.mixed_port)),
        format!(
            "Latency test URL  {}",
            visible(&data.delay_url, data.privacy_mask)
        ),
        format!("Refresh interval  {} s", data.refresh_seconds),
        format!(
            "Data directory  {}",
            visible(&data.data_dir, data.privacy_mask)
        ),
        format!("Local nodes  {}", data.local_nodes),
        format!(
            "Latest official release  {}",
            data.release.as_deref().unwrap_or("unchecked")
        ),
    ]
}

fn visible(text: &str, privacy_mask: bool) -> String {
    display_text(&privacy::display(text, privacy_mask))
}

pub(super) fn draw_settings(frame: &mut Frame<'_>, area: Rect, view: &mut Management) {
    let lines = settings_lines(&view.snapshot);
    let inner = panel(frame, area, " Settings ");
    let range = view.settings.window(lines.len(), inner.height);
    frame.render_widget(
        Paragraph::new(
            lines[range.clone()]
                .iter()
                .enumerate()
                .map(|(offset, line)| {
                    Line::styled(
                        line.as_str(),
                        selected(view.settings.index == range.start + offset),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .scroll((0, view.settings_horizontal)),
        inner,
    );
}

pub(super) fn draw_modal(frame: &mut Frame<'_>, area: Rect, modal: &Modal, privacy_mask: bool) {
    let height = if matches!(modal, Modal::AddSubscription(_)) {
        8
    } else {
        23
    };
    let popup = centered(area, 76, height);
    frame.render_widget(
        Clear,
        if matches!(modal, Modal::Preview { .. } | Modal::Diagnostic { .. }) {
            area
        } else {
            popup
        },
    );
    match modal {
        Modal::AddSubscription(input) => draw_subscription_input(frame, popup, input, privacy_mask),
        Modal::Form {
            title,
            input,
            masked,
            kind,
        } => {
            let pane = panel(frame, popup, visible(title, privacy_mask));
            let [body, footer] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(pane);
            let row = input.text[..input.line_start()]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let start = row.saturating_sub(usize::from(body.height.saturating_sub(1)));
            let lines = input
                .text
                .split('\n')
                .enumerate()
                .skip(start)
                .take(usize::from(body.height))
                .map(|(index, line)| {
                    let style = selected(index == row);
                    let private_network = privacy_mask && matches!(kind, FormKind::Network);
                    let contents = if private_network && !plain_network_setting(line) {
                        let key = line.split_once('=').map(|(key, _)| key.trim());
                        if key == Some("tun_addresses") {
                            "tun_addresses = ••••".into()
                        } else {
                            "•".repeat(line.chars().count().min(60))
                        }
                    } else if *masked || (privacy_mask && !private_network) {
                        let line = masked_line(line);
                        visible(&line, privacy_mask)
                    } else if index == row {
                        let column = input.cursor - input.line_start();
                        format!(
                            "{}▏{}",
                            display_text(&line[..column]),
                            display_text(&line[column..])
                        )
                    } else {
                        display_text(line)
                    };
                    Line::styled(contents, style)
                })
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(lines), body);
            frame.render_widget(
                Line::raw(if privacy_mask {
                    "Ctrl+S Save  Ctrl+U Clear  Esc Cancel"
                } else {
                    "Ctrl+S Save  Ctrl+U Clear  Ctrl+O Reveal/hide  Esc Cancel"
                }),
                footer,
            );
        }
        Modal::Preview {
            text,
            scroll,
            horizontal,
        }
        | Modal::Diagnostic {
            text,
            scroll,
            horizontal,
        } => {
            let diagnostic = matches!(modal, Modal::Diagnostic { .. });
            let title = if diagnostic {
                " Environment diagnostics "
            } else if text.starts_with("export ") || text.starts_with("unset ") {
                " Shell proxy commands "
            } else {
                " Preview "
            };
            let pane = panel(frame, popup, title);
            let [body, footer] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(pane);
            let pending = diagnostic && text.is_empty();
            let text = if pending {
                "Inspecting environment…"
            } else {
                text
            };
            let lines = text
                .lines()
                .skip(usize::from(*scroll))
                .take(usize::from(body.height))
                .map(|line| Line::raw(visible(line, privacy_mask)))
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(lines).scroll((0, *horizontal)), body);
            frame.render_widget(
                Line::raw(if pending {
                    "Esc Close"
                } else if diagnostic {
                    "↑/↓ Scroll  ←/→ Pan  r Recheck  E Export  Esc Close"
                } else {
                    "j/k Scroll  ←/→ Scroll horizontally  Esc Close"
                }),
                footer,
            );
        }
    }
}

fn draw_subscription_input(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &SubscriptionInput,
    privacy_mask: bool,
) {
    let (title, field, name, footer) = match &input.url {
        Some(url) => (
            " Add subscription (2/2) · URL ",
            url,
            Some(format!(
                "Name  {}",
                if privacy_mask {
                    "••••".into()
                } else {
                    display_text(input.name.text.trim())
                }
            )),
            "Enter Import  Esc Back",
        ),
        None => (
            " Add subscription (1/2) · Name ",
            &input.name,
            None,
            "Enter Next  Esc Cancel",
        ),
    };
    let pane = panel(frame, area, title);
    let [label, field_area, error_area, footer_area] = Layout::vertical([
        Constraint::Length(u16::from(
            name.is_some() && pane.height >= if input.error.is_some() { 3 } else { 2 },
        )),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(u16::from(pane.height >= 4)),
    ])
    .areas(pane);
    if let Some(name) = name {
        frame.render_widget(Line::raw(name), label);
    }
    frame.render_widget(
        if privacy_mask {
            field.private_line(field_area.width)
        } else {
            field.visible_line(field_area.width)
        },
        field_area,
    );
    if let Some(error) = input.error {
        frame.render_widget(
            Paragraph::new(Line::styled(error, Style::new().fg(Color::Red)))
                .wrap(Wrap { trim: true }),
            error_area,
        );
    }
    frame.render_widget(Line::raw(footer), footer_area);
}

fn plain_network_setting(line: &str) -> bool {
    if line.is_empty() {
        return true;
    }
    let Some((key, value)) = line.split_once('=') else {
        return false;
    };
    match key.trim() {
        "allow_lan" | "tun" | "tun_auto_route" | "tun_auto_redirect" | "tun_filter_ipv6" => {
            matches!(value.trim(), "true" | "false")
        }
        "mixed_port" | "api_port" => value.trim().parse::<u16>().is_ok(),
        "tun_stack" => matches!(value.trim(), "\"gvisor\"" | "\"system\"" | "\"mixed\""),
        _ => false,
    }
}

fn masked_line(line: &str) -> String {
    let Some((key, value)) = line.split_once('=') else {
        return "•".repeat(line.chars().count().min(60));
    };
    let key = key.trim();
    match key {
        "name" | "enabled" | "refresh_minutes" | "prefix" => display_text(line),
        "url" | "proxy" | "user_agent" | "include" | "exclude" => format!(
            "{key} = {}",
            "•".repeat(value.trim().chars().count().min(60))
        ),
        _ => "•".repeat(line.chars().count().min(60)),
    }
}

pub(super) fn draw_network(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let data = &app.management.snapshot;
    let mode = app
        .runtime
        .mode
        .as_ref()
        .map_or_else(|| "—".into(), ToString::to_string);
    let port = if data.mixed_port == 0 {
        "—".into()
    } else {
        data.mixed_port.to_string()
    };
    let state = |enabled| if enabled { "on" } else { "off" };
    let inner = panel(frame, area, " Network ");
    let network = format!("Mode {mode}   Mixed port {port}");
    let mut features = format!("LAN {}   TUN {}", state(data.lan), state(data.tun));
    let keys = if cfg!(windows) {
        features.push_str(&format!("   Proxy {}", state(data.system_proxy)));
        "L LAN  T TUN  P System proxy"
    } else {
        "L LAN  T TUN  P Shell proxy"
    };
    let lines =
        [network.as_str(), features.as_str(), keys].map(|line| Line::raw(elide(line, inner.width)));
    frame.render_widget(Paragraph::new(lines.to_vec()), inner);
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    fn modal_frame(width: u16, height: u16, view: &Management) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                draw_modal(
                    frame,
                    frame.area(),
                    view.modal.as_ref().unwrap(),
                    view.snapshot.privacy_mask,
                );
            })
            .unwrap();
        let mut text = String::new();
        for row in 0..height {
            for col in 0..width {
                text.push_str(terminal.backend().buffer()[(col, row)].symbol());
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn diagnostics_wait_export_recheck_and_keep_source_for_backend() {
        let mut view = Management::default();
        view.snapshot.privacy_mask = true;
        assert!(matches!(view.diagnose(), Action::Manage(Command::Diagnose)));
        let export = KeyEvent::new(KeyCode::Char('E'), KeyModifiers::NONE);
        assert!(matches!(view.modal_key(export), Some(Action::Continue)));
        assert!(modal_frame(80, 24, &view).contains("Inspecting environment"));
        let report = "Address 198.51.100.27\nURL https://private.invalid/subscription";
        view.event(Event::Diagnostic(report.into()));
        for (width, height) in [(80, 24), (120, 36)] {
            let screen = modal_frame(width, height, &view);
            assert!(screen.contains("Environment diagnostics"), "{screen}");
            assert!(screen.contains("E Export"), "{screen}");
            assert!(!screen.contains("198.51.100.27"));
            assert!(!screen.contains("private.invalid"));
        }
        assert!(matches!(
            view.modal_key(export),
            Some(Action::Manage(Command::ExportDiagnostic(value))) if value == report
        ));
        assert!(matches!(
            view.modal_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
            Some(Action::Manage(Command::Diagnose))
        ));
        view.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        view.event(Event::Diagnostic(report.into()));
        assert!(view.modal.is_none());
    }

    #[test]
    fn network_form_sends_structured_settings_without_editing_display_aliases() {
        let mut view = Management::default();
        view.snapshot.privacy_mask = true;
        view.snapshot.network.mixed_port = 2891;
        view.snapshot.network.tun_addresses = vec!["198.18.10.1/30".into()];
        assert!(matches!(
            view.key(Page::Settings, KeyCode::Char('n'), &mut None, 0),
            Action::Continue
        ));
        let frame = modal_frame(80, 24, &view);
        assert!(frame.contains("mixed_port = 2891"));
        assert!(!frame.contains("198.18.10.1"));
        assert!(!frame.contains("Ctrl+O"));
        let action = view.modal_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        let Some(Action::Manage(Command::SetNetwork(text))) = action else {
            panic!("Expected typed network settings");
        };
        let actual: crate::config::NetworkSettings = toml::from_str(&text).unwrap();
        assert_eq!(actual, view.snapshot.network);
    }

    #[test]
    fn privacy_hides_pasted_subscription_urls_and_preserves_submission() {
        let mut view = Management::default();
        view.snapshot.privacy_mask = true;
        view.key(Page::Profiles, KeyCode::Char('a'), &mut None, 0);
        view.paste("Example");
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        view.modal_key(enter);
        let url = "https://private.invalid/token";
        view.paste(url);
        let screen = modal_frame(80, 24, &view);
        assert!(screen.contains("Add subscription (2/2)"));
        assert!(!screen.contains("private.invalid"));
        assert!(!screen.contains("Example"));
        assert!(matches!(
            view.modal_key(enter),
            Some(Action::Manage(Command::ImportSubscription { url: stored, .. })) if stored == url
        ));
    }

    use super::*;

    #[test]
    fn form_cursor_edits_utf8_in_place() {
        let mut input = FormInput::default();
        input.insert("甲乙\n丙丁");
        input.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        input.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        input.insert("文");
        assert_eq!(input.text, "甲文\n丙丁");
        input.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        input.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(input.text, "文\n丙丁");
    }

    #[test]
    fn subscription_input_opens_from_either_profiles_page_list() {
        let mut view = Management::default();
        view.key(Page::Profiles, KeyCode::Right, &mut None, 0);
        assert!(view.focus_profiles);

        view.key(Page::Profiles, KeyCode::Char('a'), &mut None, 0);
        assert!(matches!(view.modal, Some(Modal::AddSubscription(_))));
        assert!(!view.focus_profiles);

        view.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        view.key(Page::Profiles, KeyCode::Char('A'), &mut None, 0);
        assert!(matches!(
            view.modal,
            Some(Modal::Form {
                kind: FormKind::Profile,
                ..
            })
        ));
        assert!(view.focus_profiles);
    }

    #[test]
    fn pending_management_events_do_not_replace_subscription_input() {
        let mut view = Management::default();
        view.key(Page::Profiles, KeyCode::Char('a'), &mut None, 0);
        view.paste("Team");
        view.event(Event::Preview("Earlier preview".into()));
        view.event(Event::Form {
            title: "Earlier form".into(),
            text: String::new(),
            index: Some(0),
        });

        let Some(Modal::AddSubscription(input)) = view.modal else {
            panic!("Expected the subscription name input to stay open");
        };
        assert_eq!(input.name.text, "Team");
    }

    #[test]
    fn subscription_input_scrolls_to_the_cursor_without_overwriting_borders() {
        let mut terminal = Terminal::new(TestBackend::new(32, 8)).unwrap();
        let mut view = Management::default();
        view.key(Page::Profiles, KeyCode::Char('a'), &mut None, 0);
        view.paste("  Team  ");
        view.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        view.paste(&format!("https://example.test/{}last", "x".repeat(70_000)));

        let render = |terminal: &mut Terminal<TestBackend>, view: &Management| {
            terminal
                .draw(|frame| draw_modal(frame, frame.area(), view.modal.as_ref().unwrap(), false))
                .unwrap();
        };
        let buffer_line = |terminal: &Terminal<TestBackend>, row| {
            (0..32)
                .map(|col| terminal.backend().buffer()[(col, row)].symbol())
                .collect::<String>()
        };

        render(&mut terminal, &view);
        assert!(buffer_line(&terminal, 0).contains("Add subscription (2/2)"));
        assert!(buffer_line(&terminal, 1).contains("Name  Team"));
        assert!(buffer_line(&terminal, 2).ends_with("last▏│"));

        view.modal_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        render(&mut terminal, &view);
        assert!(buffer_line(&terminal, 2).starts_with("│▏https://example.test/"));
        assert!(buffer_line(&terminal, 2).ends_with('│'));
    }

    #[test]
    fn subscription_input_renders_validation_errors_in_red() {
        let mut terminal = Terminal::new(TestBackend::new(42, 8)).unwrap();
        let mut view = Management::default();
        view.key(Page::Profiles, KeyCode::Char('a'), &mut None, 0);
        view.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        terminal
            .draw(|frame| draw_modal(frame, frame.area(), view.modal.as_ref().unwrap(), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let message = (1..41).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(message.starts_with("Subscription name is required."));
        assert_eq!(buffer[(1, 2)].fg, Color::Red);
    }

    #[test]
    fn subscription_fields_redact_url_and_proxy() {
        assert_eq!(masked_line(r#"name = "office""#), r#"name = "office""#);
        assert!(!masked_line(r#"url = "https://example.test/token""#).contains("token"));
        assert!(masked_line(r#"proxy = "http://user:password@host""#).starts_with("proxy = •"));
    }

    #[test]
    fn short_settings_page_can_show_last_setting() {
        let mut view = Management::default();
        view.snapshot.release = Some("v1.0.0".into());
        view.key(Page::Settings, KeyCode::End, &mut None, 0);
        let mut terminal = Terminal::new(TestBackend::new(40, 4)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                draw_settings(frame, area, &mut view);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let line = (1..39).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(line.contains("Latest official release  v1.0.0"));
    }

    #[test]
    fn settings_exposes_the_github_download_mirror() {
        let mut view = Management::default();
        assert!(matches!(
            view.key(Page::Settings, KeyCode::Char('M'), &mut None, 0),
            Action::Manage(Command::ToggleGithubMirror)
        ));
        assert_eq!(
            settings_lines(&view.snapshot)[0],
            "[M] Download mirror  Off"
        );

        view.snapshot.github_mirror = true;
        assert_eq!(
            settings_lines(&view.snapshot)[0],
            "[M] Download mirror  v4.gh-proxy.org"
        );
    }
}
