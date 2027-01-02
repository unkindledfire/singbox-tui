use std::net::SocketAddr;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Clear, Paragraph, Wrap},
};

use crate::{
    core::{KernelState, NoticeLevel, ownership::RuntimeOwnership},
    diagnostic::Diagnostic,
    management::{Command, QuickImportState},
    privacy,
};

use super::{
    app::{Action, App, Page},
    design::{Theme, panel},
    diagnostic::Report,
    manage::FormInput,
    view::centered,
};

#[derive(Default)]
struct Import {
    url: FormInput,
    name: FormInput,
    naming: bool,
    error: Option<&'static str>,
}

impl Import {
    fn input(&mut self) -> &mut FormInput {
        if self.naming {
            &mut self.name
        } else {
            &mut self.url
        }
    }
}

enum Dialog {
    Form,
    Resume,
    Update(String),
    Install,
    Progress(&'static str, bool),
    Shell(String),
    Failure(Report),
}

#[derive(Default)]
pub(super) struct Flow {
    pub(super) owner: RuntimeOwnership,
    pub(super) service_installed: bool,
    pub(super) shell_env: Option<&'static str>,
    pub(super) mixed: Option<(SocketAddr, SocketAddr)>,
    pub(super) tun: bool,
    pub(super) access_known: bool,
    pub(super) running_lan: Option<bool>,
    pub(super) running_port: Option<u16>,
    form: Import,
    dialog: Option<Dialog>,
    deferred: Option<Report>,
}

impl Flow {
    pub(super) fn hide_shell(&mut self) {
        if matches!(self.dialog, Some(Dialog::Shell(_))) {
            self.dialog = None;
        }
    }

    pub(super) fn set_access(&mut self, mixed: Option<(SocketAddr, SocketAddr)>, tun: bool) {
        self.shell_env = mixed.map(|(_, host)| crate::proxy_shell::inherited(host));
        self.mixed = mixed;
        self.tun = tun;
    }
}

impl App {
    pub(super) fn read_only(&self) -> bool {
        self.flow.owner.blocks_mutation()
    }

    pub(super) fn quick_import(&mut self) -> Action {
        if self.read_only() {
            self.notify(
                NoticeLevel::Warning,
                "Read-only · F2 for service details".into(),
            );
        } else {
            self.flow.dialog = Some(if self.management.snapshot.quick_pending {
                Dialog::Resume
            } else {
                Dialog::Form
            });
        }
        Action::Continue
    }

    pub(super) fn copy_proxy(&mut self) -> Action {
        if self.privacy_mask {
            self.notify(
                NoticeLevel::Info,
                "Proxy address hidden · F8 to change privacy".into(),
            );
            return Action::Continue;
        }
        let Some((_, host)) = self
            .flow
            .mixed
            .filter(|_| !self.read_only() && matches!(self.state, KernelState::Running { .. }))
        else {
            self.notify(
                NoticeLevel::Warning,
                "No verified local Mixed listener · F2 Doctor".into(),
            );
            return Action::Continue;
        };
        let command = crate::proxy_shell::exports(host);
        self.flow.dialog = Some(Dialog::Shell(command.clone()));
        Action::CopyProxy(command)
    }

    pub(super) fn flow_active(&self) -> bool {
        self.flow.dialog.is_some()
    }

    pub(super) fn flow_paste(&mut self, text: &str) -> bool {
        if matches!(self.flow.dialog, Some(Dialog::Form)) {
            let text = text.trim();
            let input = self.flow.form.input();
            if text.chars().any(char::is_control) || input.text.len() + text.len() > 128 * 1024 {
                self.flow.form.error = Some("Paste one line, at most 128 KiB");
            } else {
                input.insert(text);
                self.flow.form.error = None;
            }
        }
        self.flow_active()
    }

    pub(super) fn quick_event(&mut self, event: QuickImportState) {
        use QuickImportState::*;
        self.flow.dialog = match event {
            Idle => {
                self.flow.form = Import::default();
                None
            }
            Fetching => Some(Dialog::Progress("Fetching and parsing subscription…", true)),
            ConfirmUpdate { name } => Some(Dialog::Update(name)),
            AwaitingKernel => Some(Dialog::Install),
            InstallingKernel => Some(Dialog::Progress(
                "Downloading and verifying stable sing-box…",
                false,
            )),
            Validating => Some(Dialog::Progress("Validating nodes…", false)),
            Compiling => Some(Dialog::Progress(
                "Preparing profile and checking configuration…",
                false,
            )),
            Applying => Some(Dialog::Progress(
                "Applying configuration and checking listeners…",
                false,
            )),
            Ready { profile, nodes } => {
                self.flow.form = Import::default();
                self.page = Page::Dashboard;
                self.notify(
                    NoticeLevel::Info,
                    format!("Ready · {profile} · {nodes} nodes"),
                );
                None
            }
            Failed { stage, message } => {
                let diagnostic = Diagnostic::new("Quick Import", stage, &message);
                Some(Dialog::Failure(Report::new(diagnostic, true)))
            }
        };
    }

    pub(super) fn report_failure(&mut self, diagnostic: Diagnostic) {
        let report = Report::new(diagnostic, false);
        self.flow.deferred = Some(report);
        self.open_deferred();
    }

    pub(super) fn open_deferred(&mut self) {
        if !self.flow_active()
            && self.management.modal.is_none()
            && self.confirm.is_none()
            && self.menu.is_none()
            && !self.searching()
            && !self.help
            && let Some(report) = self.flow.deferred.take()
        {
            self.flow.dialog = Some(Dialog::Failure(report));
        }
    }

    pub(super) fn flow_key(&mut self, key: KeyEvent) -> Option<Action> {
        let dialog = self.flow.dialog.take()?;
        let press = key.kind == KeyEventKind::Press;
        let escape = key.code == KeyCode::Esc
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL));
        let mut action = Action::Continue;
        let mut next = None;
        match dialog {
            Dialog::Form if escape => self.flow.form = Import::default(),
            Dialog::Form => {
                let form = &mut self.flow.form;
                form.error = None;
                next = Some(Dialog::Form);
                match key.code {
                    KeyCode::Enter if press => {
                        let url = form.url.text.trim();
                        let name = form.name.text.trim();
                        if !(url.starts_with("https://") || url.starts_with("http://"))
                            || url.contains(char::is_whitespace)
                        {
                            form.error = Some("Enter a single HTTP or HTTPS subscription URL");
                        } else {
                            action = Action::Manage(Command::QuickImport {
                                url: url.into(),
                                name: (!name.is_empty()).then(|| name.into()),
                            });
                            next = Some(Dialog::Progress("Starting import…", true));
                        }
                    }
                    KeyCode::Tab | KeyCode::BackTab => form.naming = !form.naming,
                    KeyCode::Enter => {}
                    _ => form.input().key(key),
                }
            }
            Dialog::Shell(_) if escape || key.code == KeyCode::Enter => {}
            Dialog::Shell(_) if press && key.code == KeyCode::Char('u') => {
                let unset = "unset http_proxy https_proxy all_proxy".to_owned();
                next = Some(Dialog::Shell(unset.clone()));
                action = Action::CopyProxy(unset);
            }
            Dialog::Failure(mut report) => {
                if !escape {
                    if let Some(result) = report.key(self, key) {
                        action = result;
                        if matches!(action, Action::Manage(Command::QuickResume)) {
                            next = Some(Dialog::Progress("Resuming import…", false));
                        }
                    } else if report.quick && press && key.code == KeyCode::Char('r') {
                        next = Some(Dialog::Form);
                    } else {
                        next = Some(Dialog::Failure(report));
                    }
                }
            }
            Dialog::Resume if escape => {}
            Dialog::Resume | Dialog::Update(_) | Dialog::Install
                if press && key.code == KeyCode::Char('d') =>
            {
                action = Action::Manage(Command::QuickCancel);
            }
            Dialog::Progress(_, true) | Dialog::Update(_) if escape => {
                action = Action::Manage(Command::QuickCancel);
            }
            Dialog::Install if escape => {}
            Dialog::Install if press && matches!(key.code, KeyCode::Enter | KeyCode::Char('U')) => {
                next = Some(Dialog::Progress("Starting download…", false));
                action = Action::Manage(Command::QuickInstallKernel);
            }
            Dialog::Resume if press && key.code == KeyCode::Enter => {
                next = Some(Dialog::Progress("Resuming import…", false));
                action = Action::Manage(Command::QuickResume);
            }
            Dialog::Update(_) if press && key.code == KeyCode::Char('y') => {
                next = Some(Dialog::Progress("Updating subscription…", false));
                action = Action::Manage(Command::QuickResume);
            }
            other => next = Some(other),
        }
        self.flow.dialog = next;
        Some(action)
    }

    pub(super) fn abort_progress(&mut self) {
        if matches!(self.flow.dialog, Some(Dialog::Progress(..))) {
            self.flow.dialog = None;
        }
    }
}

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, app: &App) -> bool {
    let Some(dialog) = &app.flow.dialog else {
        return false;
    };
    if let Dialog::Failure(report) = dialog {
        report.draw(frame, area, app);
        return true;
    }
    let shell = matches!(dialog, Dialog::Shell(_));
    let popup = centered(area, 76, if shell { 12 } else { 10 });
    frame.render_widget(Clear, popup);
    let inner = panel(
        frame,
        popup,
        if shell {
            " Shell proxy "
        } else {
            " Quick Import "
        },
    );
    if inner.is_empty() {
        return true;
    }
    let data = &app.management.snapshot;
    let hint = |s| Line::styled(s, Theme::key());
    let lines = match dialog {
        Dialog::Form => {
            let form = &app.flow.form;
            let mut url = Line::raw(if form.naming {
                "  URL   "
            } else {
                "› URL   "
            });
            url.spans
                .extend(form.url.private_line(inner.width.saturating_sub(9)).spans);
            let mut name = Line::raw(if form.naming {
                "› Name  "
            } else {
                "  Name  "
            });
            if app.privacy_mask {
                name.spans
                    .extend(form.name.private_line(inner.width.saturating_sub(9)).spans);
            } else if form.name.text.is_empty() && !form.naming {
                name.push_span("Automatic");
            } else if form.naming {
                name.spans
                    .extend(form.name.visible_line(inner.width.saturating_sub(9)).spans);
            } else {
                name.push_span(form.name.text.as_str());
            }
            let target = privacy::display(&data.quick_target, app.privacy_mask);
            vec![
                url,
                name,
                Line::raw(format!("  Profile  {target}")),
                Line::raw(if data.kernel_available {
                    "  Validate nodes → Check config → Apply"
                } else {
                    "  Install stable sing-box when prompted, then resume"
                }),
                Line::styled(form.error.unwrap_or(""), Theme::ERROR),
                hint("Enter Import & start   Tab Optional name   Esc Cancel"),
            ]
        }
        Dialog::Resume => vec![
            Line::raw("An import is waiting for validation."),
            hint("Enter Resume   d Discard   Esc Later"),
        ],
        Dialog::Install => vec![
            Line::raw("sing-box is missing. Install the latest stable release?"),
            Line::raw("After installation, validation and application resume automatically."),
            hint("Enter Install & resume   Esc Later   d Discard"),
        ],
        Dialog::Update(name) => vec![
            Line::raw(format!(
                "Update existing subscription {}?",
                privacy::display(name, app.privacy_mask)
            )),
            hint("y Update & apply   Esc Cancel"),
        ],
        Dialog::Progress(text, cancel) => vec![
            Line::styled(*text, Theme::ACCENT),
            hint(if *cancel {
                "Esc Cancel"
            } else {
                "Please wait for the transaction to finish"
            }),
        ],
        Dialog::Shell(command) => {
            let mut lines = vec![
                Line::raw("Copy requested. Paste into the shell that needs the proxy."),
                Line::raw("If clipboard access is blocked, copy the following text manually."),
                Line::raw(""),
            ];
            lines.extend(command.lines().map(|line| Line::styled(line, Theme::OK)));
            lines.extend([Line::raw(""), hint("u Copy unset command   Esc Close")]);
            lines
        }
        Dialog::Failure(_) => unreachable!(),
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Event;
    use crate::management::Template;
    use crate::ui::view;
    use ratatui::{Terminal, backend::TestBackend};

    fn press(app: &mut App, code: KeyCode) -> Action {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn text(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(92, 24)).unwrap();
        terminal.draw(|frame| view::draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn wizard_isolates_paste_and_requests_kernel_only_after_confirmation() {
        let mut app = App::new("config.json".into());
        press(&mut app, KeyCode::Char('i'));
        app.paste("https://example.test/sub?private-key");
        assert!(!text(&mut app).contains("private-key"));
        press(&mut app, KeyCode::Tab);
        app.paste("Daily");
        assert!(
            matches!(press(&mut app,KeyCode::Enter),Action::Manage(Command::QuickImport{url,name:Some(name)}) if name=="Daily" && url.ends_with("private-key"))
        );
        app.quick_event(QuickImportState::ConfirmUpdate {
            name: "Daily".into(),
        });
        assert!(matches!(press(&mut app, KeyCode::Enter), Action::Continue));
        assert!(matches!(
            press(&mut app, KeyCode::Char('y')),
            Action::Manage(Command::QuickResume)
        ));
        app.quick_event(QuickImportState::AwaitingKernel);
        assert!(text(&mut app).contains("Install & resume"));
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Action::Manage(Command::QuickInstallKernel)
        ));
        app.quick_event(QuickImportState::Applying);
        assert!(matches!(
            press(&mut app, KeyCode::Char('x')),
            Action::Continue
        ));
        app.quick_event(QuickImportState::Ready {
            profile: "Default".into(),
            nodes: 2,
        });
        assert!(!app.flow_active() && app.flow.form.url.text.is_empty());
    }

    #[test]
    fn proxy_copy_uses_verified_client_endpoint_and_obeys_privacy() {
        let mut app = crate::ui::snapshots::seeded_app();
        app.event(Event::Access {
            mixed: Some((
                "0.0.0.0:3210".parse().unwrap(),
                "127.0.0.1:3210".parse().unwrap(),
            )),
            tun: true,
        });
        let rendered = text(&mut app);
        assert!(rendered.contains("Mixed :3210"));
        assert!(rendered.contains("LAN ON") && rendered.contains("TUN ON"));
        assert!(!rendered.contains("0.0.0.0:3210"));
        assert!(
            matches!(press(&mut app,KeyCode::Char('c')),Action::CopyProxy(text) if text.contains("socks5h://127.0.0.1:3210") && !text.contains("0.0.0.0"))
        );
        assert!(text(&mut app).contains("export all_proxy="));
        press(&mut app, KeyCode::Esc);
        app.set_privacy(true);
        let rendered = text(&mut app);
        assert!(rendered.contains("LAN ON") && rendered.contains("TUN ON"));
        assert!(!rendered.contains("127.0.0.1:3210"));
        assert!(matches!(
            press(&mut app, KeyCode::Char('c')),
            Action::Continue
        ));
        assert!(!app.flow_active());
    }

    #[test]
    fn diagnostics_wait_for_input_and_open_only_a_known_template() {
        let mut app = crate::ui::snapshots::seeded_app();
        app.quick_import();
        app.event(Event::Failure(Diagnostic::new(
            "Start",
            "Check",
            "FATAL route.rules[1] password=secret",
        )));
        assert!(matches!(app.flow.dialog, Some(Dialog::Form)));
        press(&mut app, KeyCode::Esc);
        app.open_deferred();
        let rendered = text(&mut app);
        assert!(rendered.contains("route.json") && !rendered.contains("secret"));
        assert!(matches!(
            press(&mut app, KeyCode::Char('e')),
            Action::Manage(Command::EditTemplate(Template::Routing))
        ));
        app.report_failure(Diagnostic::new(
            "Start",
            "Check",
            "untrusted path /tmp/example.toml",
        ));
        assert!(matches!(
            press(&mut app, KeyCode::Char('e')),
            Action::Continue
        ));
        press(&mut app, KeyCode::Char('6'));
        assert!(app.page == Page::Logs);
    }

    #[test]
    fn failed_apply_retries_candidate_not_active_profile() {
        let mut app = crate::ui::snapshots::seeded_app();
        let mut error = Diagnostic::new("Apply profile", "Apply", "invalid config");
        error.profile = Some(app.management.snapshot.profiles[1].name.clone());
        app.report_failure(error);
        assert!(matches!(
            press(&mut app, KeyCode::Char('v')),
            Action::Manage(Command::ActivateProfile(1))
        ));
    }

    #[test]
    fn long_fatal_output_wraps_past_snapshot_path() {
        let mut app = crate::ui::snapshots::seeded_app();
        let details = format!(
            "FATAL decode config at /{}/candidate.json: unknown inbound type",
            "directory/".repeat(12)
        );
        app.report_failure(Diagnostic::new("Start kernel", "sing-box check", &details));
        assert!(text(&mut app).contains("unknown inbound type"));
    }

    #[test]
    fn external_service_never_offers_destructive_exit() {
        let mut app = App::new("config.json".into());
        app.flow.owner = RuntimeOwnership::ExternalService {
            main_pid: Some(4321),
        };
        let screen = text(&mut app);
        assert!(
            screen.contains("Read-only") && screen.contains("systemctl status boxtui-core.service")
        );
        for key in ['s', 'x', 'r', 'T', 'i'] {
            assert!(matches!(
                press(&mut app, KeyCode::Char(key)),
                Action::Continue
            ));
            assert!(app.confirm.is_none() && !app.flow_active());
        }
        assert!(matches!(
            press(&mut app, KeyCode::Char('q')),
            Action::Quit(crate::core::ExitMode::Detach)
        ));
    }
}
