use std::{borrow::Cow, path::Path};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::Rect,
    text::{Line, Span},
    widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState},
};

use crate::management::{Command, Event, Snapshot};

use super::{Action, FormInput, FormKind, Management, Modal, visible};
use crate::ui::{
    dashboard::available_release,
    design::{Hint, Theme, focus_panel, focus_row, home_path, toggle},
    view::{column, elide},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Setting {
    Section(&'static str),
    Gap,
    Lan,
    Tun,
    MixedPort,
    Stack,
    AutoRoute,
    AutoRedirect,
    FilterIpv6,
    Kernel,
    Mirror,
    KernelUpdates,
    Doctor,
    ApiPort,
    ApiSecret,
    DelayUrl,
    Refresh,
    Privacy,
    Data,
    Nodes,
}

const SETTINGS: &[Setting] = &[
    Setting::Section("Network & TUN"),
    Setting::Lan,
    Setting::Tun,
    Setting::MixedPort,
    Setting::Stack,
    Setting::AutoRoute,
    Setting::AutoRedirect,
    Setting::FilterIpv6,
    Setting::Gap,
    Setting::Section("Kernel & Updates"),
    Setting::Kernel,
    Setting::Mirror,
    Setting::KernelUpdates,
    Setting::Doctor,
    Setting::Gap,
    Setting::Section("Control & API"),
    Setting::ApiPort,
    Setting::ApiSecret,
    Setting::DelayUrl,
    Setting::Refresh,
    Setting::Gap,
    Setting::Section("General"),
    Setting::Privacy,
    Setting::Data,
    Setting::Nodes,
];

#[derive(Clone, Copy)]
enum Access<'a> {
    Switch(bool),
    Network,
    Preferences,
    Mirror,
    KernelUpdate(Option<&'a str>),
    Run,
    ReadOnly,
}

impl Access<'_> {
    fn hint(self) -> Option<Hint> {
        match self {
            Self::Switch(_) => Some(("Space", "Toggle")),
            Self::Network | Self::Preferences | Self::Mirror => Some(("Enter", "Edit")),
            Self::KernelUpdate(None) => Some(("Enter", "Check")),
            Self::KernelUpdate(Some(_)) => Some(("Enter", "Update")),
            Self::Run => Some(("Enter", "Run")),
            Self::ReadOnly => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Switch(_) => "",
            Self::Network | Self::Preferences | Self::Mirror => "↵ Edit",
            Self::KernelUpdate(None) => "↵ Check",
            Self::KernelUpdate(Some(_)) => "↵ Update",
            Self::Run => "↵ Run",
            Self::ReadOnly => "",
        }
    }
}

impl Setting {
    fn selectable(self) -> bool {
        !matches!(self, Self::Section(_) | Self::Gap)
    }

    fn access(self, view: &Management) -> Access<'_> {
        let data = &view.snapshot;
        match self {
            Self::Lan => Access::Switch(data.network.allow_lan),
            Self::Tun => Access::Switch(data.network.tun),
            Self::AutoRoute => Access::Switch(data.network.tun_auto_route),
            Self::AutoRedirect => Access::Switch(data.network.tun_auto_redirect),
            Self::FilterIpv6 => Access::Switch(data.network.tun_filter_ipv6),
            Self::Privacy => Access::Switch(data.privacy_mask),
            Self::MixedPort | Self::Stack | Self::ApiPort => Access::Network,
            Self::ApiSecret | Self::DelayUrl | Self::Refresh => Access::Preferences,
            Self::Mirror => Access::Mirror,
            Self::KernelUpdates => Access::KernelUpdate(available_release(
                view.kernel_version.as_deref(),
                data.release.as_deref(),
            )),
            Self::Doctor => Access::Run,
            _ => Access::ReadOnly,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Section(label) => label,
            Self::Gap => "",
            Self::Lan => "LAN",
            Self::Tun => "TUN",
            Self::MixedPort => "Mixed port",
            Self::Stack => "TUN stack",
            Self::AutoRoute => "TUN auto route",
            Self::AutoRedirect => "TUN auto redirect",
            Self::FilterIpv6 => "Filter IPv6",
            Self::Kernel => "Kernel",
            Self::Mirror => "Download mirror",
            Self::KernelUpdates => "Kernel updates",
            Self::Doctor => "Run diagnostics (Doctor)",
            Self::ApiPort => "Control API",
            Self::ApiSecret => "API secret",
            Self::DelayUrl => "Latency test URL",
            Self::Refresh => "Refresh interval",
            Self::Privacy => "Privacy mask",
            Self::Data => "Data directory",
            Self::Nodes => "Local nodes",
        }
    }

    fn value(self, data: &Snapshot) -> String {
        match self {
            Self::MixedPort => port(data.network.mixed_port),
            Self::Stack => visible(&data.network.tun_stack, data.privacy_mask),
            Self::Kernel => visible(&home_path(Path::new(&data.kernel)), data.privacy_mask),
            Self::Mirror if data.github_mirror => "v4.gh-proxy.org".into(),
            Self::Mirror => "Off".into(),
            Self::KernelUpdates => visible(
                data.release.as_deref().unwrap_or("Unchecked"),
                data.privacy_mask,
            ),
            Self::ApiPort => data.controller.as_ref().map_or_else(
                || "Not configured / unknown".into(),
                |api| visible(&api.address, data.privacy_mask),
            ),
            Self::ApiSecret => match &data.controller {
                Some(api) if api.authenticated => "Configured",
                Some(api) if api.loopback => "Unset · Loopback only",
                Some(_) => "Warning · No auth on non-loopback",
                None => "—",
            }
            .into(),
            Self::DelayUrl => visible(&data.delay_url, data.privacy_mask),
            Self::Refresh => format!("{} s", data.refresh_seconds),
            Self::Data => visible(&home_path(Path::new(&data.data_dir)), data.privacy_mask),
            Self::Nodes => data.local_nodes.to_string(),
            _ => String::new(),
        }
    }
}

fn port(value: u16) -> String {
    if value == 0 {
        "—".into()
    } else {
        value.to_string()
    }
}

impl Management {
    pub(in crate::ui) fn settings_hint(&self) -> Option<Hint> {
        SETTINGS[self.settings.index.max(1)].access(self).hint()
    }

    fn open_network_form(&mut self, setting: Option<Setting>) {
        match toml::to_string_pretty(&self.snapshot.network) {
            Ok(text) => {
                let key = match setting {
                    Some(Setting::MixedPort) => "mixed_port",
                    Some(Setting::ApiPort) => "api_port",
                    Some(Setting::Stack) => "tun_stack",
                    _ => "",
                };
                let cursor = text.find(key).unwrap_or_default().saturating_add(key.len());
                self.modal = Some(Modal::Form {
                    title: "Network settings".into(),
                    input: FormInput { text, cursor },
                    kind: FormKind::Network(Box::new(self.snapshot.network.clone())),
                    focus: super::Focus::Text,
                    masked: false,
                });
            }
            Err(_) => {
                self.event(Event::Preview("Could not open network settings".into()));
            }
        }
    }

    pub(in crate::ui) fn edit_network(&mut self) -> Action {
        self.open_network_form(None);
        Action::Continue
    }

    pub(super) fn settings_key(
        &mut self,
        code: KeyCode,
        confirm: &mut Option<(Cow<'static, str>, Action)>,
    ) -> Action {
        self.settings.index = self.settings.index.max(1);
        let setting = SETTINGS[self.settings.index];
        let command = match code {
            KeyCode::Enter | KeyCode::Char(' ') => {
                if code != KeyCode::Enter && !matches!(setting.access(self), Access::Switch(_)) {
                    return Action::Continue;
                }
                match setting {
                    Setting::Lan => {
                        *confirm = Some((
                            "Change LAN access for the mixed listener?".into(),
                            Action::Manage(Command::ToggleLan),
                        ));
                        return Action::Continue;
                    }
                    Setting::Tun => Command::ToggleTun(Box::new(self.snapshot.network.clone())),
                    Setting::AutoRoute | Setting::AutoRedirect | Setting::FilterIpv6 => {
                        let mut next = self.snapshot.network.clone();
                        match setting {
                            Setting::AutoRoute => next.tun_auto_route = !next.tun_auto_route,
                            Setting::AutoRedirect => {
                                next.tun_auto_redirect = !next.tun_auto_redirect
                            }
                            _ => next.tun_filter_ipv6 = !next.tun_filter_ipv6,
                        }
                        Command::SetNetwork {
                            expected: Box::new(self.snapshot.network.clone()),
                            next: Box::new(next),
                        }
                    }
                    Setting::Privacy => Command::TogglePrivacy,
                    Setting::Doctor => return self.diagnose(),
                    _ => match setting.access(self) {
                        Access::KernelUpdate(Some(_)) => return Action::UpdateKernel,
                        Access::KernelUpdate(None) => return Action::CheckKernel,
                        Access::Network => {
                            self.open_network_form(Some(setting));
                            return Action::Continue;
                        }
                        Access::Preferences => Command::EditSettings,
                        Access::Mirror => {
                            let message = if self.snapshot.github_mirror {
                                "Disable the GitHub download mirror?"
                            } else {
                                "Use the GitHub download mirror for kernel updates?"
                            };
                            *confirm =
                                Some((message.into(), Action::Manage(Command::ToggleGithubMirror)));
                            return Action::Continue;
                        }
                        _ => return Action::Continue,
                    },
                }
            }
            code => {
                let previous = self.settings.index;
                self.settings.key(code, SETTINGS.len());
                let index = self.settings.index;
                self.settings.index = if index < previous && index != 0 {
                    (0..=index).rev().find(|&i| SETTINGS[i].selectable())
                } else {
                    (index..SETTINGS.len()).find(|&i| SETTINGS[i].selectable())
                }
                .unwrap_or(previous);
                if self.settings.index == 1 {
                    self.settings = Default::default();
                    self.settings.index = 1;
                }
                return Action::Continue;
            }
        };
        Action::Manage(command)
    }
}

pub(in crate::ui) fn draw_settings(frame: &mut Frame<'_>, area: Rect, view: &mut Management) {
    let pane = focus_panel(frame, area, "Settings", true);
    if pane.is_empty() {
        return;
    }
    view.settings.index = view.settings.index.max(1);
    let range = view.settings.window(SETTINGS.len(), pane.height);
    let scrollbar_visible =
        SETTINGS.len() > usize::from(pane.height) && pane.right() < area.right();
    if scrollbar_visible {
        let scrollable = SETTINGS.len() - usize::from(pane.height);
        let mut state = ScrollbarState::new(scrollable + 1)
            .position(range.start)
            .viewport_content_length(usize::from(pane.height));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("┊"))
            .track_style(Theme::MUTED)
            .thumb_symbol("▐")
            .thumb_style(Theme::MUTED);
        let gutter = Rect::new(pane.right(), pane.y, 1, pane.height);
        frame.render_stateful_widget(scrollbar, gutter, &mut state);
    }
    let label_width = (pane.width / 2).min(26);
    for (offset, index) in range.enumerate() {
        let row = Rect::new(pane.x, pane.y + offset as u16, pane.width, 1);
        let setting = SETTINGS[index];
        if setting == Setting::Gap {
            continue;
        }
        if let Setting::Section(title) = setting {
            frame.render_widget(Line::styled(elide(title, pane.width), Theme::key()), row);
            continue;
        }
        let access = setting.access(view);
        let selected = index == view.settings.index;
        let secondary = if selected { Theme::LABEL } else { Theme::MUTED };
        let hint = access.label();
        let hint_width = if pane.width >= 48 {
            hint.cell_width()
        } else {
            0
        };
        let value_width = pane
            .width
            .saturating_sub(label_width + hint_width + u16::from(scrollbar_visible));
        let value = if let Access::Switch(on) = access {
            if on {
                toggle(true)
            } else {
                toggle(false).style(secondary)
            }
        } else if let Access::KernelUpdate(Some(version)) = access {
            Span::styled(format!("{version} available"), Theme::WARN)
        } else {
            Span::styled(
                setting.value(&view.snapshot),
                if setting == Setting::ApiSecret
                    && view
                        .snapshot
                        .controller
                        .as_ref()
                        .is_some_and(|api| !api.authenticated && !api.loopback)
                {
                    Theme::WARN
                } else if matches!(access, Access::ReadOnly) {
                    Theme::LABEL
                } else {
                    Theme::TEXT
                },
            )
        };
        let line = Line::from(vec![
            Span::styled(
                column(setting.label(), label_width.saturating_sub(2)),
                if matches!(access, Access::ReadOnly) {
                    secondary
                } else if selected {
                    Theme::TEXT
                } else {
                    Theme::LABEL
                },
            ),
            Span::raw(" ".repeat(usize::from(label_width.min(2)))),
            Span::styled(column(value.content.as_ref(), value_width), value.style),
            Span::styled(if hint_width > 0 { hint } else { "" }, secondary),
        ])
        .style(focus_row(selected, true));
        frame.render_widget(line, row);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn settings_skips_group_separators_and_runs_maintenance_rows() {
        let mut view = Management::default();
        for _ in 0..7 {
            view.settings_key(KeyCode::Down, &mut None);
        }
        assert!(SETTINGS[view.settings.index] == Setting::Kernel);
        view.settings_key(KeyCode::Up, &mut None);
        assert!(SETTINGS[view.settings.index] == Setting::FilterIpv6);
        for _ in 0..3 {
            view.settings_key(KeyCode::Down, &mut None);
        }
        assert_eq!(view.settings_hint(), Some(("Enter", "Check")));
        assert!(matches!(
            view.settings_key(KeyCode::Enter, &mut None),
            Action::CheckKernel
        ));
        view.kernel_version = Some("1.14.12".into());
        view.snapshot.release = Some("1.14.13".into());
        assert_eq!(view.settings_hint(), Some(("Enter", "Update")));
        assert!(matches!(
            view.settings_key(KeyCode::Enter, &mut None),
            Action::UpdateKernel
        ));
        view.settings_key(KeyCode::Down, &mut None);
        assert_eq!(view.settings_hint(), Some(("Enter", "Run")));
        assert!(matches!(
            view.settings_key(KeyCode::Enter, &mut None),
            Action::Manage(Command::Diagnose)
        ));
        assert!(matches!(view.modal, Some(Modal::Diagnostic { .. })));
    }

    #[test]
    fn settings_keeps_every_row_reachable_and_shows_overflow() {
        for (width, height, overflows) in [(80, 24, true), (120, 36, false)] {
            let mut view = Management {
                kernel_version: Some("1.14.12".into()),
                snapshot: Snapshot {
                    release: Some("1.14.13".into()),
                    ..Snapshot::default()
                },
                ..Management::default()
            };
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let area = Rect::new(0, 2, width, height - 3);
            let gutter = width - 2;
            let top = area.y + 1;
            let bottom = area.bottom() - 2;
            terminal
                .draw(|frame| draw_settings(frame, area, &mut view))
                .unwrap();
            assert_eq!(
                terminal.backend().buffer()[(gutter, top)].symbol() == "▐",
                overflows
            );

            for setting in SETTINGS
                .iter()
                .copied()
                .filter(|setting| setting.selectable())
            {
                assert!(setting == SETTINGS[view.settings.index]);
                terminal
                    .draw(|frame| draw_settings(frame, area, &mut view))
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let selected = (top..=bottom)
                    .find(|&y| buffer[(2, y)].bg == Theme::SELECTION)
                    .unwrap();
                let label = (2..28)
                    .map(|x| buffer[(x, selected)].symbol())
                    .collect::<String>();
                assert_eq!(label.trim_end(), setting.label());
                if setting == Setting::KernelUpdates {
                    let value_and_hint = (28..gutter)
                        .map(|x| buffer[(x, selected)].symbol())
                        .collect::<String>();
                    assert!(value_and_hint.contains("1.14.13 available"));
                    assert!(value_and_hint.trim_end().ends_with("↵ Update"));
                    assert_eq!(value_and_hint.ends_with(' '), overflows);
                    assert_eq!(buffer[(28, selected)].fg, Theme::WARN);
                }
                view.settings_key(KeyCode::Down, &mut None);
            }
            assert!(SETTINGS[view.settings.index] == Setting::Nodes);
            assert_eq!(view.settings_hint(), None);
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(gutter, bottom)].symbol() == "▐", overflows);

            view.settings_key(KeyCode::Home, &mut None);
            terminal
                .draw(|frame| draw_settings(frame, area, &mut view))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(2, top)].symbol(), "N");
            assert_eq!(buffer[(gutter, top)].symbol() == "▐", overflows);
        }
    }

    #[test]
    fn settings_separates_groups_and_lightens_the_selected_off_value() {
        let mut view = Management::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 36)).unwrap();
        terminal
            .draw(|frame| draw_settings(frame, frame.area(), &mut view))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = buffer
            .content()
            .as_chunks::<80>()
            .0
            .iter()
            .map(|row| row[2..78].iter().map(|cell| cell.symbol()).collect())
            .collect();
        for title in ["Kernel & Updates", "Control & API", "General"] {
            let index = rows.iter().position(|row| row.starts_with(title)).unwrap();
            assert!(rows[index - 1].trim().is_empty());
        }
        assert_eq!(buffer[(28, 2)].symbol(), "○");
        assert_eq!(buffer[(28, 2)].fg, Theme::LABEL);
        assert_eq!(buffer[(28, 2)].bg, Theme::SELECTION);
        assert_eq!(buffer[(28, 3)].symbol(), "○");
        assert_eq!(buffer[(28, 3)].fg, Theme::MUTED);
    }
}
