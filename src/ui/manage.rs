mod settings;

pub(super) use settings::draw_settings;

use std::{borrow::Cow, path::Path};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Clear, Gauge, Paragraph, Wrap},
};

use crate::{
    core::NoticeLevel,
    management::{Command, Event, ProfileSummary, Snapshot, SubscriptionSummary},
    privacy,
};

use super::{
    actions::Id,
    app::{Action, App, Hit, HitMap, Page, display_text},
    design::{
        EmptyState, Hint, Theme, focus_panel, focus_row, home_path, middle_elide, panel, toggle,
    },
    runtime::{Cursor, bytes},
    view::{centered, column, elide},
};

#[derive(Default)]
pub(super) struct Management {
    pub snapshot: Snapshot,
    pub(super) kernel_version: Option<String>,
    pub busy: Option<&'static str>,
    pub modal: Option<Modal>,
    subscriptions: Cursor,
    profiles: Cursor,
    pub(super) rules: super::rules::Rules,
    settings: Cursor,
    pub(super) focus_profiles: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Focus {
    Text,
    Save,
    Reveal,
}

pub(super) enum Modal {
    AddSubscription(SubscriptionInput),
    Form {
        title: String,
        input: FormInput,
        kind: FormKind,
        masked: bool,
        focus: Focus,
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
    pub(super) text: String,
    cursor: usize,
}

impl FormInput {
    const LIMIT: usize = 128 * 1024;

    pub(super) fn insert(&mut self, text: &str) {
        let remaining = Self::LIMIT.saturating_sub(self.text.len());
        let end = text.floor_char_boundary(remaining.min(text.len()));
        self.text.insert_str(self.cursor, &text[..end]);
        self.cursor += end;
    }

    pub(super) fn visible_line(&self, width: u16) -> Line<'_> {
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
        .style(focus_row(true, true))
    }

    pub(super) fn private_line(&self, width: u16) -> Line<'static> {
        let width = usize::from(width.saturating_sub(1));
        let (before, after) = self.text.split_at(self.cursor);
        let before = before.chars().rev().take(width).count();
        let after = after.chars().take(width - before).count();
        Line::raw(format!("{}▏{}", "•".repeat(before), "•".repeat(after)))
            .style(focus_row(true, true))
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

    pub(super) fn key(&mut self, key: KeyEvent) {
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

    pub(super) fn selected_subscription(&self) -> Option<&SubscriptionSummary> {
        self.snapshot.subscriptions.get(self.subscriptions.index)
    }

    pub(super) fn selected_profile(&self) -> Option<&ProfileSummary> {
        self.snapshot.profiles.get(self.profiles.index)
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
                self.snapshot = *snapshot;
                self.subscriptions.clamp(self.snapshot.subscriptions.len());
                self.profiles.clamp(self.snapshot.profiles.len());
            }
            Event::SubscriptionImported { message, .. } => {
                let next = if self.snapshot.profiles.is_empty() {
                    "Create a profile in Profiles"
                } else {
                    "Select a profile in Profiles and press Enter to apply"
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
                    focus: Focus::Text,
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
            Event::EditFile(_) | Event::QuickImport(_) | Event::Failure(_) => (),
        }
        None
    }

    pub fn modal_key(&mut self, key: KeyEvent) -> Option<Action> {
        let modal = self.modal.as_mut()?;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let press = key.kind == crossterm::event::KeyEventKind::Press;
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
            Modal::Form {
                input,
                masked,
                focus,
                kind,
                ..
            } => match key.code {
                KeyCode::Tab | KeyCode::BackTab if press => {
                    let reveal = !self.snapshot.privacy_mask
                        && matches!(kind, FormKind::Local | FormKind::Subscription(_));
                    *focus = match (*focus, key.code == KeyCode::BackTab) {
                        (Focus::Text, true) | (Focus::Save, false) if reveal => Focus::Reveal,
                        (Focus::Text, _) | (Focus::Reveal, true) => Focus::Save,
                        _ => Focus::Text,
                    };
                }
                KeyCode::Enter
                    if press && *focus == Focus::Reveal && !self.snapshot.privacy_mask =>
                {
                    *masked = !*masked
                }
                code if press
                    && (code == KeyCode::Char('s') && alt && !control
                        || code == KeyCode::Enter
                            && !alt
                            && (control || *focus == Focus::Save)) =>
                {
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
                // If the terminal delivers the legacy key, focus the visible
                // Save button so its replacement is clear without submitting.
                KeyCode::Char('s') if control && press => *focus = Focus::Save,
                KeyCode::Char('u') if control && press => *input = FormInput::default(),
                _ if *focus == Focus::Text && !alt && !control => input.key(key),
                _ => (),
            },
            Modal::Diagnostic { text, .. }
                if matches!(key.code, KeyCode::Char('e' | 'E')) && !text.is_empty() =>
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

    pub(super) fn add_subscription(&mut self) -> Action {
        self.focus_profiles = false;
        self.modal = Some(Modal::AddSubscription(SubscriptionInput::default()));
        Action::Continue
    }

    pub(super) fn new_profile(&mut self) -> Action {
        self.focus_profiles = true;
        self.modal = Some(Modal::Form {
            title: "New profile".into(),
            input: FormInput::default(),
            kind: FormKind::Profile,
            focus: Focus::Text,
            masked: false,
        });
        Action::Continue
    }

    pub(super) fn import_nodes(&mut self) -> Action {
        self.focus_profiles = false;
        self.modal = Some(Modal::Form {
            title: "Import raw nodes · URI or JSON".into(),
            input: FormInput::default(),
            kind: FormKind::Local,
            focus: Focus::Text,
            masked: true,
        });
        Action::Continue
    }

    pub fn key(
        &mut self,
        page: Page,
        code: KeyCode,
        confirm: &mut Option<(Cow<'static, str>, Action)>,
        rule_count: usize,
    ) -> Action {
        match page {
            Page::Profiles => {
                match code {
                    KeyCode::Left => self.focus_profiles = false,
                    KeyCode::Right => self.focus_profiles = true,
                    _ if self.focus_profiles => {
                        self.profiles.key(code, self.snapshot.profiles.len())
                    }
                    _ => self
                        .subscriptions
                        .key(code, self.snapshot.subscriptions.len()),
                }
                Action::Continue
            }
            Page::Rules => self.rules.key(code, rule_count),
            Page::Settings => self.settings_key(code, confirm),
            _ => Action::Continue,
        }
    }

    pub(super) fn profile_action(
        &mut self,
        id: Id,
        confirm: &mut Option<(Cow<'static, str>, Action)>,
    ) -> Action {
        let subscription = self.subscriptions.index;
        let profile = self.profiles.index;
        let command = match id {
            Id::EditSubscription => Command::EditSubscription(subscription),
            Id::EditProfile => Command::EditProfile(profile),
            Id::EditNative => Command::EditRaw(profile),
            Id::RefreshSubscription => Command::RefreshSubscription(subscription),
            Id::ToggleSubscription => Command::ToggleSubscription(subscription),
            Id::ApplyProfile => Command::ActivateProfile(profile),
            Id::Preview => Command::Preview,
            Id::Rollback | Id::DeleteSubscription | Id::DeleteProfile => {
                let (message, command) = match id {
                    Id::Rollback => (
                        "Roll back to the last working configuration?",
                        Command::Rollback,
                    ),
                    Id::DeleteSubscription => (
                        "Delete this subscription and its cached nodes?",
                        Command::RemoveSubscription(subscription),
                    ),
                    Id::DeleteProfile => ("Delete this profile?", Command::RemoveProfile(profile)),
                    _ => unreachable!(),
                };
                *confirm = Some((message.into(), Action::Manage(command)));
                return Action::Continue;
            }
            _ => unreachable!("expected profile action"),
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
    let (subscriptions, profiles) = if area.width >= 57 {
        let [subscriptions, profiles] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Min(0)]).areas(area);
        (subscriptions, profiles)
    } else if view.focus_profiles {
        (Rect::default(), area)
    } else {
        (area, Rect::default())
    };
    if !subscriptions.is_empty() {
        draw_subscriptions(frame, subscriptions, view, hits);
    }
    if !profiles.is_empty() {
        draw_profile_list(frame, profiles, view, hits);
    }
}

fn draw_subscriptions(frame: &mut Frame<'_>, area: Rect, view: &mut Management, hits: &mut HitMap) {
    let focused = !view.focus_profiles;
    let pane = focus_panel(frame, area, "Subscriptions", focused);
    if view.snapshot.subscriptions.is_empty() {
        EmptyState::new(
            "No subscriptions",
            "Add a URL or import raw nodes",
            focused.then_some(("a", "Add")),
        )
        .draw(frame, pane);
        return;
    }

    let [list, quota, status] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(u16::from(pane.height >= 3)),
        Constraint::Length(u16::from(pane.height >= 5)),
    ])
    .areas(pane);
    let range = view
        .subscriptions
        .window(view.snapshot.subscriptions.len(), list.height);
    for (row, index) in range.enumerate() {
        hits.row(list, row, Hit::Subscription(index));
        let sub = &view.snapshot.subscriptions[index];
        let nodes = if sub.needs_validation {
            format!("{} pending", sub.nodes)
        } else {
            format!("{} nodes", sub.nodes)
        };
        let line = summary_row(
            visible(&sub.name, view.snapshot.privacy_mask),
            if sub.enabled { "●" } else { "○" },
            if sub.enabled { Theme::OK } else { Theme::MUTED },
            &nodes,
            list.width,
        );
        render_list_row(
            frame,
            list,
            row,
            line,
            index == view.subscriptions.index,
            focused,
        );
    }

    if let Some(sub) = view.selected_subscription() {
        draw_quota_gauge(frame, quota, sub);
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
        let mut expiration = expiry(sub.expire);
        if expiration.cell_width() + 3 + updated.cell_width() > status.width {
            expiration =
                expiry_date(sub.expire).map_or_else(|| "No expiry".into(), |date| date.to_string());
        }
        frame.render_widget(
            Line::styled(
                elide(&format!("{expiration} · {updated}"), status.width),
                Theme::LABEL,
            ),
            status,
        );
    }
}

fn draw_profile_list(frame: &mut Frame<'_>, area: Rect, view: &mut Management, hits: &mut HitMap) {
    let focused = view.focus_profiles;
    let pane = focus_panel(frame, area, "Profiles", focused);
    if view.snapshot.profiles.is_empty() {
        EmptyState::new(
            "No profiles",
            "Create a profile to get started",
            focused.then_some(("a", "Add")),
        )
        .draw(frame, pane);
        return;
    }
    let [list, overview] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(if pane.height >= 6 { 2 } else { 0 }),
    ])
    .areas(pane);
    let range = view
        .profiles
        .window(view.snapshot.profiles.len(), list.height);
    for (row, index) in range.enumerate() {
        hits.row(list, row, Hit::Profile(index));
        let profile = &view.snapshot.profiles[index];
        let state = if profile.active {
            "● Active  "
        } else {
            "○ Inactive"
        };
        let color = if profile.active {
            Theme::OK
        } else {
            Theme::MUTED
        };
        let name = visible(&profile.name, view.snapshot.privacy_mask);
        let line = summary_row(name, state, color, profile_kind(profile), list.width);
        render_list_row(
            frame,
            list,
            row,
            line,
            index == view.profiles.index,
            focused,
        );
    }

    if let Some(profile) = view.selected_profile() {
        let path = Path::new(&view.snapshot.data_dir)
            .join("profiles")
            .join(format!("{}.toml", profile.name));
        let path = visible(&home_path(&path), view.snapshot.privacy_mask);
        let lines = vec![
            Line::styled("─".repeat(usize::from(overview.width)), Theme::MUTED),
            Line::styled(middle_elide(&path, overview.width), Theme::LABEL),
        ];
        frame.render_widget(Paragraph::new(lines), overview);
    }
}

fn profile_kind(profile: &ProfileSummary) -> &'static str {
    if profile.raw { "native" } else { "managed" }
}

fn render_list_row(
    frame: &mut Frame<'_>,
    area: Rect,
    offset: usize,
    line: Line<'static>,
    selected: bool,
    focused: bool,
) {
    let row = Rect::new(area.x, area.y + offset as u16, area.width, 1);
    frame.render_widget(line.style(focus_row(selected, focused)), row);
}

fn summary_row(
    name: String,
    marker: &str,
    marker_color: ratatui::style::Color,
    detail: &str,
    width: u16,
) -> Line<'static> {
    let marker = format!("{marker}  ");
    let name_width = width.saturating_sub(marker.cell_width());
    let detail_width = detail.cell_width().saturating_add(2);
    let mut spans = vec![Span::styled(elide(&marker, width), marker_color)];
    if name_width.saturating_sub(detail_width) >= 4 {
        spans.push(Span::raw(column(&name, name_width - detail_width)));
        spans.push(Span::styled(format!("  {detail}"), Theme::LABEL));
    } else {
        spans.push(Span::raw(elide(&name, name_width)));
    }
    Line::from(spans)
}

fn quota_color(ratio: f64) -> ratatui::style::Color {
    if ratio >= 1.0 {
        Theme::ERROR
    } else if ratio >= 0.8 {
        Theme::WARN
    } else {
        Theme::OK
    }
}

fn draw_quota_gauge(frame: &mut Frame<'_>, area: Rect, sub: &SubscriptionSummary) {
    if area.is_empty() {
        return;
    }
    let label = elide(&quota_label(sub), area.width);
    if let Some(total) = sub.total.filter(|total| *total > 0) {
        let ratio = (sub.used as f64 / total as f64).min(1.0);
        let color = quota_color(ratio);
        frame.render_widget(
            Gauge::default()
                .ratio(ratio)
                .label(label)
                .gauge_style(color),
            area,
        );
    } else {
        frame.render_widget(Line::styled(label, Theme::LABEL), area);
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
    let enabled = snapshot.subscriptions.iter().filter(|sub| sub.enabled);
    let count = enabled.clone().count();
    let inner = panel(frame, area, format!(" Subscription quotas ({count}) "));
    if count == 0 {
        EmptyState::new("No enabled subscriptions", "", Some(("3", "Open Profiles")))
            .draw(frame, inner);
        return;
    }

    let rows_per_entry = if usize::from(inner.height) / 2 >= count {
        2
    } else {
        1
    };
    let visible_count = (inner.height / rows_per_entry) as usize;
    for (index, sub) in enabled.take(visible_count).enumerate() {
        let y = inner.y + index as u16 * rows_per_entry;
        let label = Rect::new(inner.x, y, inner.width, 1);
        let name = visible(&sub.name, snapshot.privacy_mask);
        if rows_per_entry == 2 {
            let date =
                expiry_date(sub.expire).map_or_else(|| "No expiry".into(), |date| date.to_string());
            let line = summary_row(name, "●", Theme::OK, &date, inner.width);
            frame.render_widget(line, label);
            draw_quota_gauge(frame, Rect::new(inner.x, y + 1, inner.width, 1), sub);
        } else {
            // Keep the expiry and remaining quota visible even with many sources.
            let remaining = sub.total.map_or_else(
                || "unknown".into(),
                |total| bytes(total.saturating_sub(sub.used)),
            );
            let date = expiry_date(sub.expire).map_or_else(|| "—".into(), |date| date.to_string());
            let detail = format!("{remaining}  {date}");
            let meter = inner.width.saturating_sub(detail.cell_width() + 10).min(9);
            let text_width = inner.width.saturating_sub(meter + 1);
            frame.render_widget(
                summary_row(name, "", Theme::LABEL, &detail, text_width),
                Rect {
                    width: text_width,
                    ..label
                },
            );
            if meter > 0
                && let Some(total) = sub.total.filter(|&n| n > 0)
            {
                let ratio = (sub.used as f64 / total as f64).min(1.0);
                frame.render_widget(
                    Gauge::default()
                        .ratio(ratio)
                        .label("")
                        .gauge_style(quota_color(ratio)),
                    Rect::new(inner.right() - meter, y, meter, 1),
                );
            }
        }
    }
}

fn visible(text: &str, privacy_mask: bool) -> String {
    display_text(&privacy::display(text, privacy_mask))
}

impl Modal {
    pub(super) fn hints(&self, privacy_mask: bool) -> &'static [Hint] {
        match self {
            Self::AddSubscription(input) if input.url.is_some() => {
                &[("Enter", "Add subscription"), ("Esc", "Back")]
            }
            Self::AddSubscription(_) => &[("Enter", "Next"), ("Esc", "Cancel")],
            Self::Form {
                focus: Focus::Reveal,
                ..
            } => &[("Enter", "Reveal/hide"), ("Tab", "Edit"), ("Esc", "Cancel")],
            Self::Form {
                focus: Focus::Save, ..
            } => &[("Enter", "Save"), ("Tab", "Edit"), ("Esc", "Cancel")],
            Self::Form {
                kind: FormKind::Subscription(_) | FormKind::Local,
                ..
            } if !privacy_mask => &[
                ("Alt+S", "Save"),
                ("Tab", "Focus Save"),
                ("Esc", "Cancel"),
                ("Tab×2", "Reveal/hide"),
            ],
            Self::Form { .. } => &[("Alt+S", "Save"), ("Tab", "Focus Save"), ("Esc", "Cancel")],
            Self::Preview { .. } => &[("↑↓", "Scroll"), ("←→", "Pan"), ("Esc", "Back")],
            Self::Diagnostic { text, .. } if !text.is_empty() => {
                &[("r", "Recheck"), ("e", "Export"), ("Esc", "Back")]
            }
            Self::Diagnostic { .. } => &[("Esc", "Back")],
        }
    }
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
            focus,
        } => {
            let inner = panel(frame, popup, visible(title, privacy_mask));
            let [body, button] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
            let mut buttons = vec![Span::styled(
                "[ Save ]",
                focus_row(*focus == Focus::Save, true),
            )];
            if !privacy_mask && matches!(kind, FormKind::Subscription(_) | FormKind::Local) {
                buttons.push(Span::styled(
                    if *masked { " [ Reveal ]" } else { " [ Hide ]" },
                    focus_row(*focus == Focus::Reveal, true),
                ));
            }
            buttons.push(Span::raw("  Tab focus · Enter choose"));
            frame.render_widget(Line::from(buttons), button);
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
                    let style = focus_row(index == row && *focus == Focus::Text, true);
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
                    } else if index == row && *focus == Focus::Text {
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
            let body = panel(frame, popup, title);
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
        }
    }
}

fn draw_subscription_input(
    frame: &mut Frame<'_>,
    area: Rect,
    input: &SubscriptionInput,
    privacy_mask: bool,
) {
    let (title, field, name) = match &input.url {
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
        ),
        None => (" Add subscription (1/2) · Name ", &input.name, None),
    };
    let pane = panel(frame, area, title);
    let [label, field_area, error_area] = Layout::vertical([
        Constraint::Length(u16::from(
            name.is_some() && pane.height >= if input.error.is_some() { 3 } else { 2 },
        )),
        Constraint::Length(1),
        Constraint::Min(0),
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
            Paragraph::new(Line::styled(error, Style::new().fg(Theme::ERROR)))
                .wrap(Wrap { trim: true }),
            error_area,
        );
    }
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
    let outbound = app.runtime.outbound_chain().map_or_else(
        || "—".into(),
        |chain| {
            let plain = display_text(&chain);
            if app.privacy_mask {
                privacy::mask(&plain)
            } else {
                plain
            }
        },
    );
    let outbound_color = if outbound
        .split(" → ")
        .any(|part| part.eq_ignore_ascii_case("auto"))
    {
        Theme::WARN
    } else {
        Theme::TEXT
    };
    let inner = panel(frame, area, " Network ");
    let label_width = (inner.width / 2).min(15);
    let (proxy_label, proxy) = if cfg!(windows) {
        ("System proxy", Line::from(toggle(data.system_proxy)))
    } else {
        let status = if app.privacy_mask {
            privacy::HIDDEN
        } else {
            app.flow.shell_env.unwrap_or("Unverified")
        };
        ("Shell Env", Line::raw(status))
    };
    let rows = [
        ("Mode", Line::raw(mode)),
        ("Outbound", Line::styled(outbound, outbound_color)),
        ("Mixed port", Line::raw(port)),
        ("LAN", Line::from(toggle(data.lan))),
        ("TUN", Line::from(toggle(data.tun))),
        (proxy_label, proxy),
    ];
    for (index, (label, mut value)) in rows.into_iter().take(inner.height.into()).enumerate() {
        value
            .spans
            .insert(0, Span::styled(column(label, label_width), Theme::LABEL));
        frame.render_widget(
            value,
            Rect::new(inner.x, inner.y + index as u16, inner.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    fn modal_frame(width: u16, height: u16, view: &Management) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let modal = view.modal.as_ref().unwrap();
                let [body, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
                    .areas(frame.area());
                draw_modal(frame, body, modal, view.snapshot.privacy_mask);
                frame.render_widget(
                    crate::ui::design::hints(modal.hints(view.snapshot.privacy_mask), footer.width),
                    footer,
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
            assert!(screen.contains("e Export"), "{screen}");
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
        assert!(matches!(view.edit_network(), Action::Continue));
        let frame = modal_frame(80, 24, &view);
        assert!(frame.contains("mixed_port = 2891"));
        assert!(!frame.contains("198.18.10.1"));
        assert!(!frame.contains("Ctrl+O"));
        let action = view.modal_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
        let Some(Action::Manage(Command::SetNetwork(text))) = action else {
            panic!("Expected typed network settings");
        };
        let actual: crate::config::NetworkSettings = toml::from_str(&text).unwrap();
        assert_eq!(actual, view.snapshot.network);
    }

    #[test]
    fn plain_enter_edits_text_and_tab_then_enter_saves() {
        let mut view = Management::default();
        view.import_nodes();
        view.paste("first");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(matches!(
            view.modal_key(key(KeyCode::Enter)),
            Some(Action::Continue)
        ));
        view.paste("second");
        view.modal_key(key(KeyCode::Tab));
        let frame = modal_frame(52, 16, &view);
        assert!(frame.contains("[ Save ]") && frame.contains("Enter Save"));
        assert!(matches!(
            view.modal_key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::NONE,
                crossterm::event::KeyEventKind::Repeat
            )),
            Some(Action::Continue)
        ));
        assert!(matches!(
            view.modal_key(key(KeyCode::Enter)),
            Some(Action::Manage(Command::ImportLocal(text))) if text == "first\nsecond"
        ));
        assert!(view.modal.is_none());
    }

    #[test]
    fn privacy_hides_pasted_subscription_urls_and_preserves_submission() {
        let mut view = Management::default();
        view.snapshot.privacy_mask = true;
        view.add_subscription();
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
    fn add_uses_the_focused_profiles_list() {
        let mut view = Management::default();
        view.add_subscription();
        assert!(matches!(view.modal, Some(Modal::AddSubscription(_))));
        assert!(!view.focus_profiles);

        view.modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        view.key(Page::Profiles, KeyCode::Right, &mut None, 0);
        view.new_profile();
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
        view.add_subscription();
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
        view.add_subscription();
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
        assert!(buffer_line(&terminal, 2).ends_with("last▏ │"));

        view.modal_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        render(&mut terminal, &view);
        assert!(buffer_line(&terminal, 2).starts_with("│ ▏https://example.test/"));
        assert!(buffer_line(&terminal, 2).ends_with('│'));
    }

    #[test]
    fn subscription_input_renders_validation_errors_in_red() {
        let mut terminal = Terminal::new(TestBackend::new(42, 8)).unwrap();
        let mut view = Management::default();
        view.add_subscription();
        view.modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        terminal
            .draw(|frame| draw_modal(frame, frame.area(), view.modal.as_ref().unwrap(), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let message = (2..40).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(message.starts_with("Subscription name is required."));
        assert_eq!(buffer[(2, 2)].fg, Theme::ERROR);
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
        view.snapshot.local_nodes = 23;
        view.key(Page::Settings, KeyCode::End, &mut None, 0);
        let mut terminal = Terminal::new(TestBackend::new(40, 4)).unwrap();
        terminal
            .draw(|frame| draw_settings(frame, frame.area(), &mut view))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let line = (2..38).map(|x| buffer[(x, 2)].symbol()).collect::<String>();
        assert!(line.contains("Local nodes"));
        assert!(line.contains("23"));
        assert_eq!(buffer[(37, 2)].bg, Theme::SELECTION);
        assert_eq!(view.settings_hint(), None);
    }

    #[test]
    fn settings_routes_switches_and_editable_rows_to_existing_management_flow() {
        let mut view = Management::default();
        let mut confirm = None;
        view.key(Page::Settings, KeyCode::Enter, &mut confirm, 0);
        assert!(matches!(
            confirm,
            Some((_, Action::Manage(Command::ToggleLan)))
        ));

        view.key(Page::Settings, KeyCode::Down, &mut None, 0);
        assert!(matches!(
            view.key(Page::Settings, KeyCode::Char(' '), &mut None, 0),
            Action::Manage(Command::ToggleTun(_))
        ));
        view.key(Page::Settings, KeyCode::Down, &mut None, 0);
        assert_eq!(view.settings_hint(), Some(("Enter", "Edit")));
        view.key(Page::Settings, KeyCode::Enter, &mut None, 0);
        assert!(matches!(
            view.modal,
            Some(Modal::Form {
                kind: FormKind::Network,
                ..
            })
        ));
        view.modal = None;

        view.key(Page::Settings, KeyCode::Down, &mut None, 0);
        view.key(Page::Settings, KeyCode::Down, &mut None, 0);
        assert!(matches!(
            view.key(Page::Settings, KeyCode::Char(' '), &mut None, 0),
            Action::Manage(Command::ToggleTunOption(
                crate::management::TunOption::AutoRoute
            ))
        ));
    }
}
