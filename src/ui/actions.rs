//! Command definitions shared by keyboard dispatch, Actions, Help and the footer.
use crate::{
    clash_api::{Command as RuntimeCommand, Health},
    core::{Command, KernelState, NoticeLevel},
    management::Command as Manage,
};
use crossterm::event::KeyCode::{self, Char, Enter, F};

use super::{
    app::{Action, App, Page},
    design::Hint,
};

#[derive(Clone, Copy)]
enum Scope {
    Global,
    Page(Page),
    DashboardOrSettings,
    ProfileList,
    SubscriptionList,
}

use Page::{Connections, Dashboard, Logs, Profiles, Proxies, Rules, Settings};
use Scope::{DashboardOrSettings, Global, Page as On, ProfileList, SubscriptionList};

struct Binding {
    id: Id,
    key: Option<KeyCode>,
    hint: Hint,
    aliases: &'static str,
    scope: Scope,
}

macro_rules! actions {
    ($($id:ident => $key:expr, $label:literal, $hint:expr, $aliases:literal, $scope:expr;)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Id { $($id,)+ }
        const BINDINGS: &[Binding] = &[$(
            Binding {
                id: Id::$id,
                key: $key,
                hint: ($label, $hint),
                aliases: $aliases,
                scope: $scope,
            },
        )+];
    }
}

const SHELL_PROXY: &str = if cfg!(windows) {
    "Toggle System Proxy"
} else {
    "Show Shell Proxy"
};

actions! {
    KernelMaintenance => None, "", "Check / update kernel", "download install sing-box", Global;
    Doctor => Some(F(2)), "F2", "Run Doctor", "environment diagnose", Global;
    Privacy => Some(F(8)), "F8", "Toggle Privacy Mask", "redact hide", Global;
    Check => Some(Char('v')), "v", "Validate Config", "verify check", Global;
    ShellProxy => Some(Char('P')), "P", SHELL_PROXY, "shell export environment unset", On(Dashboard);
    Start => Some(Char('s')), "s", "Start", "run core kernel", Global;
    Stop => Some(Char('x')), "x", "Stop", "terminate core kernel", Global;
    Restart => Some(Char('r')), "r", "Restart", "reload core kernel", Global;
    Quit => Some(Char('q')), "q", "Quit", "exit detach leave background", Global;
    QuickImport => Some(Char('i')), "i", "Quick Import", "subscription onboarding setup", On(Dashboard);
    CopyProxy => Some(Char('c')), "c", "Copy proxy", "shell export clipboard", On(Dashboard);
    Tun => Some(Char('T')), "T", "Toggle TUN", "transparent inbound", On(Dashboard);
    Lan => Some(Char('L')), "L", "Toggle LAN", "mixed listen local network", On(Dashboard);
    Mode => Some(Char('m')), "m", "Mode", "rule global direct", On(Dashboard);
    CheckUpdate => Some(Char('u')), "u", "Check kernel updates", "version release", DashboardOrSettings;
    InstallUpdate => Some(Char('U')), "U", "Install kernel", "update download sing-box", DashboardOrSettings;
    SelectNode => Some(Enter), "Enter", "Select node / open group", "choose proxy", On(Proxies);
    TestNode => Some(Char('t')), "t", "Test node", "node latency", On(Proxies);
    TestGroup => Some(Char('T')), "T", "Test group", "entire group latency", On(Proxies);
    SortNodes => Some(Char('o')), "o", "Sort nodes", "order fastest", On(Proxies);
    RefreshProxies => Some(Char('R')), "R", "Refresh proxies", "update reload", On(Proxies);
    AddSubscription => Some(Char('a')), "a", "Add subscription", "quick import URL", SubscriptionList;
    ManualSubscription => None, "", "Add subscription manually", "advanced name URL", On(Profiles);
    ImportNodes => Some(Char('i')), "i", "Import raw nodes", "URI JSON local paste", On(Profiles);
    NewProfile => Some(Char('a')), "a", "New profile", "add native managed config", ProfileList;
    ApplyProfile => Some(Enter), "Enter", "Apply profile", "select activate profile", ProfileList;
    EditSubscription => Some(Char('e')), "e", "Edit subscription", "rename subscription URL", SubscriptionList;
    EditProfile => Some(Char('e')), "e", "Edit profile", "profile JSON", ProfileList;
    EditNative => Some(Char('o')), "o", "Edit native JSON", "raw config", ProfileList;
    RefreshSubscription => Some(Char('R')), "R", "Refresh subscription", "update subscription", SubscriptionList;
    ToggleSubscription => Some(Char(' ')), "Space", "Toggle subscription", "enable disable subscription", SubscriptionList;
    DeleteSubscription => Some(Char('d')), "d", "Delete subscription", "remove subscription", SubscriptionList;
    DeleteProfile => Some(Char('d')), "d", "Delete profile", "remove profile", ProfileList;
    Preview => Some(Char('p')), "p", "Preview active configuration", "inspect JSON", On(Profiles);
    Rollback => Some(Char('B')), "B", "Roll back configuration", "restore configuration", On(Profiles);
    RefreshRules => Some(Char('R')), "R", "Refresh rules", "rules update", On(Rules);
    EditTemplate => Some(Enter), "Enter", "Edit current template", "current local template", On(Rules);
    EditRoute => Some(Char('a')), "a", "Edit route template", "rules routing", On(Rules);
    EditDns => Some(Char('d')), "d", "Edit DNS template", "resolver", On(Rules);
    EditInbound => Some(Char('n')), "n", "Edit inbound template", "mixed listeners", On(Rules);
    PauseConnections => Some(Char(' ')), "Space", "Pause / resume connections", "snapshot freeze", On(Connections);
    SortConnections => Some(Char('o')), "o", "Sort connections", "connections order", On(Connections);
    Disconnect => Some(Char('d')), "d", "Disconnect selected connection", "close connection", On(Connections);
    DisconnectFiltered => Some(Char('D')), "D", "Close filtered connections", "disconnect matching", On(Connections);
    DisconnectAll => Some(Char('X')), "X", "Close all connections", "disconnect all", On(Connections);
    LogLevel => Some(Char('f')), "f", "Cycle log level", "filter debug info warn error", On(Logs);
    PauseLogs => Some(Char(' ')), "Space", "Pause / resume logs", "freeze output", On(Logs);
    CopyLogs => Some(Char('C')), "C", "Copy matching logs", "clipboard", On(Logs);
    ExportLogs => Some(Char('E')), "E", "Export matching logs", "save file", On(Logs);
    Network => Some(Char('n')), "n", "Edit network settings", "ports LAN TUN", On(Settings);
    EditSettings => Some(Char('e')), "e", "Edit settings file", "config", On(Settings);
    Mirror => Some(Char('M')), "M", "Change download mirror", "github", On(Settings);
}

impl Id {
    fn binding(self) -> &'static Binding {
        BINDINGS
            .iter()
            .find(|binding| binding.id == self)
            .expect("registered action")
    }

    pub(super) fn hint(self) -> Hint {
        self.binding().hint
    }

    pub(super) fn keywords(self) -> &'static str {
        self.binding().aliases
    }

    pub(super) fn unavailable(self, app: &App) -> Option<&'static str> {
        use Id::*;
        let manager = &app.management;
        let online = matches!(app.state, KernelState::Running { .. })
            && app.runtime.health == Some(Health::Online);
        if app.read_only()
            && !matches!(
                self,
                Doctor
                    | Privacy
                    | Quit
                    | SortNodes
                    | SortConnections
                    | PauseConnections
                    | LogLevel
                    | PauseLogs
                    | CopyLogs
                    | ExportLogs
                    | Preview
            )
        {
            return Some("External service or unknown ownership");
        }

        match self {
            Start if !matches!(app.state, KernelState::Stopped | KernelState::Failed) => {
                Some("Kernel is already active")
            }
            Stop | Restart
                if !matches!(
                    app.state,
                    KernelState::Running { .. } | KernelState::Starting
                ) =>
            {
                Some("Kernel is stopped")
            }

            CopyProxy if app.privacy_mask => Some("Proxy address hidden by Privacy Mask"),
            CopyProxy
                if app.flow.mixed.is_none()
                    || app.read_only()
                    || !matches!(app.state, KernelState::Running { .. }) =>
            {
                Some("No verified Mixed listener")
            }
            SelectNode | TestNode | TestGroup | RefreshProxies | RefreshRules | Mode if !online => {
                Some("Controller is offline")
            }
            SelectNode if !app.runtime.proxies.focus_nodes && app.runtime.groups.is_empty() => {
                Some("No groups")
            }
            SelectNode if app.runtime.proxies.focus_nodes && app.runtime.node().is_none() => {
                Some("No node selected")
            }
            TestNode if app.runtime.node().is_none() => Some("No node selected"),
            TestGroup if !app.runtime.has_proxy_group_nodes() => Some("Group has no nodes"),
            SortNodes if app.runtime.node().is_none() => Some("No nodes"),
            EditSubscription | ToggleSubscription | DeleteSubscription
                if manager.selected_subscription().is_none() =>
            {
                Some("No subscription selected")
            }
            RefreshSubscription
                if !manager
                    .selected_subscription()
                    .is_some_and(|sub| sub.enabled) =>
            {
                Some("Select an enabled subscription")
            }
            ApplyProfile | EditProfile if manager.selected_profile().is_none() => {
                Some("No profile selected")
            }
            EditNative
                if !manager
                    .selected_profile()
                    .is_some_and(|profile| profile.raw) =>
            {
                Some("Select a native profile")
            }
            DeleteProfile
                if !manager
                    .selected_profile()
                    .is_some_and(|profile| !profile.active) =>
            {
                Some("Select an inactive profile")
            }
            Preview | Rollback if !manager.snapshot.has_config => Some("No active configuration"),
            Disconnect | DisconnectFiltered | DisconnectAll if !online => {
                Some("Controller is offline")
            }
            Disconnect if app.runtime.connections.selected().is_none() => {
                Some("No connection selected")
            }
            DisconnectFiltered if !app.runtime.connections.can_disconnect_filtered() => {
                Some("No matching connections")
            }
            DisconnectAll | SortConnections | PauseConnections
                if !app.runtime.connections.has_connections() =>
            {
                Some("No connections")
            }
            CopyLogs | ExportLogs | PauseLogs if !app.logs.has_output() => Some("No matching logs"),
            _ => None,
        }
    }

    pub(super) fn dispatch(self, app: &mut App) -> Action {
        use Id::*;
        if let Some(reason) = self.unavailable(app) {
            let changed_sort = self == Start && matches!(app.page, Proxies | Connections);
            let migrated = match (self, app.page) {
                (Stop, Profiles) => Some("Delete moved to d. The kernel is already stopped."),
                (Stop, Connections) => {
                    Some("Disconnect moved to d. The kernel is already stopped.")
                }
                (Restart, Profiles) => Some("Refresh subscription moved to R."),
                _ => None,
            };
            let message = if changed_sort {
                "Sort moved to o."
            } else {
                migrated.unwrap_or(reason)
            };
            app.notify(NoticeLevel::Info, message.into());
            return Action::Continue;
        }

        match self {
            KernelMaintenance => Action::KernelMaintenance,
            Doctor => app.management.diagnose(),
            Privacy => Action::Manage(Manage::TogglePrivacy),
            Check => Action::Send(Command::Check),
            ShellProxy => Action::Manage(Manage::ToggleSystemProxy),
            Start => Action::Send(Command::Start),
            Stop => {
                let message = match app.page {
                    Profiles => {
                        "Stop the kernel? Delete moved to d. Press y to stop or Esc to cancel."
                    }
                    Connections => {
                        "Stop the kernel? Disconnect moved to d. Press y to stop or Esc to cancel."
                    }
                    _ => "Stop the kernel? Press y to stop or Esc to cancel.",
                };
                app.confirm = Some((message.into(), Action::Send(Command::Stop)));
                Action::Continue
            }
            Restart => {
                let message = if app.page == Profiles {
                    "Restart the kernel? Refresh subscription moved to R. Press y to restart or Esc to cancel."
                } else {
                    "Restart the kernel? Press y to restart or Esc to cancel."
                };
                app.confirm = Some((message.into(), Action::Send(Command::Restart)));
                Action::Continue
            }
            Quit => app.request_quit(),
            QuickImport | AddSubscription => app.quick_import(),
            CopyProxy => app.copy_proxy(),
            Tun => Action::Manage(Manage::ToggleTun),
            Lan => {
                app.confirm = Some((
                    "Change LAN access for the mixed listener?".into(),
                    Action::Manage(Manage::ToggleLan),
                ));
                Action::Continue
            }
            Mode => app.runtime.next_mode(),
            CheckUpdate => app.kernel_update(false),
            InstallUpdate => app.kernel_update(true),
            SelectNode | TestNode | TestGroup | SortNodes => app.runtime.proxy_action(self),
            RefreshProxies | RefreshRules => Action::Runtime(RuntimeCommand::Refresh),
            ManualSubscription => app.management.add_subscription(),
            ImportNodes => app.management.import_nodes(),
            NewProfile => app.management.new_profile(),
            ApplyProfile | EditSubscription | EditProfile | EditNative | RefreshSubscription
            | ToggleSubscription | DeleteSubscription | DeleteProfile | Preview | Rollback => {
                app.management.profile_action(self, &mut app.confirm)
            }
            EditTemplate | EditRoute | EditDns | EditInbound => app.management.rules.edit(self),
            PauseConnections | SortConnections | Disconnect | DisconnectFiltered
            | DisconnectAll => app.runtime.connections.action(self),
            LogLevel | PauseLogs => app.logs.action(self),
            CopyLogs => app.copy_logs(),
            ExportLogs => app.export_logs(),
            Network => app.management.edit_network(),
            EditSettings => Action::Manage(Manage::EditSettings),
            Mirror => Action::Manage(Manage::ToggleGithubMirror),
        }
    }
}

fn in_context(app: &App, scope: Scope) -> bool {
    match scope {
        Global => true,
        On(page) => app.page == page,
        DashboardOrSettings => matches!(app.page, Dashboard | Settings),
        ProfileList => app.page == Profiles && app.management.focus_profiles,
        SubscriptionList => app.page == Profiles && !app.management.focus_profiles,
    }
}

pub(super) fn for_key(app: &App, code: KeyCode) -> Option<Id> {
    match code {
        Char('Q') => Some(Id::Quit),
        Char('A') if app.page == Profiles => Some(Id::NewProfile),
        KeyCode::Delete if app.page == Profiles => Some(if app.management.focus_profiles {
            Id::DeleteProfile
        } else {
            Id::DeleteSubscription
        }),
        KeyCode::Delete if app.page == Connections => Some(Id::Disconnect),
        _ => BINDINGS
            .iter()
            .find(|binding| binding.key == Some(code) && in_context(app, binding.scope))
            .map(|binding| binding.id),
    }
}

pub(super) fn for_context(app: &App) -> impl Iterator<Item = Id> + '_ {
    BINDINGS
        .iter()
        .filter(|binding| !matches!(binding.scope, Global) && in_context(app, binding.scope))
        .chain(
            BINDINGS
                .iter()
                .filter(|binding| matches!(binding.scope, Global)),
        )
        .map(|binding| binding.id)
}

pub(super) fn all() -> impl Iterator<Item = Id> {
    BINDINGS.iter().map(|binding| binding.id)
}

pub(super) fn select_context(id: Id, app: &mut App) {
    match id.binding().scope {
        On(page) => app.page = page,
        ProfileList | SubscriptionList => {
            app.page = Profiles;
            app.management.focus_profiles = matches!(id.binding().scope, ProfileList);
        }
        Global | DashboardOrSettings => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_command_keys_are_unique_within_each_focus() {
        let mut app = App::new("config.json".into());
        for page in Page::ALL {
            app.page = page;
            for focus in [false, true] {
                app.management.focus_profiles = focus;
                let mut seen = std::collections::HashSet::new();
                for binding in BINDINGS
                    .iter()
                    .filter(|binding| in_context(&app, binding.scope))
                {
                    if let Some(key) = binding.key {
                        assert!(
                            seen.insert(key),
                            "conflicting key {key:?} for {:?}",
                            binding.id
                        );
                        assert_eq!(for_key(&app, key), Some(binding.id));
                    }
                }
            }
        }
    }
}
