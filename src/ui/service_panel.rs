use super::{
    TerminalTask,
    app::{Action, App},
    menu::Menu,
};
use crate::{
    core::{
        NoticeLevel,
        ownership::{EXTERNAL_UNIT, RuntimeOwnership as Owner},
    },
    privacy,
    service::Operation,
};
use std::{collections::VecDeque, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::mpsc,
};

pub(super) struct Journal {
    pub lines: VecDeque<String>,
    task: tokio::task::JoinHandle<()>,
    rx: mpsc::Receiver<String>,
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Journal {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel(64);
        let task = tokio::spawn(async move {
            if follow(&tx).await.is_err() {
                let _ = tx
                    .send("Journal unavailable · check journalctl permissions".into())
                    .await;
            }
        });
        Self {
            lines: VecDeque::new(),
            task,
            rx,
        }
    }
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(line) = self.rx.try_recv() {
            if self.lines.len() >= 100 {
                self.lines.pop_front();
            }
            self.lines.push_back(line);
            changed = true;
        }
        changed
    }
}

async fn follow(tx: &mpsc::Sender<String>) -> anyhow::Result<()> {
    let mut child = tokio::process::Command::new("journalctl")
        .args([
            "--system",
            "--no-pager",
            "--lines=40",
            "--follow",
            "--unit",
            EXTERNAL_UNIT,
            "--output=short-iso",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut reader = BufReader::new(child.stdout.take().expect("piped journal")).lines();
    let mut continuation = privacy::Continuation::default();
    while let Some(line) = reader.next_line().await? {
        let safe = if continuation.conceal(&line) {
            privacy::HIDDEN.to_owned()
        } else {
            privacy::mask(&line)
        };
        let text = super::app::display_text(&safe);
        if tx.send(text.chars().take(512).collect()).await.is_err() {
            return Ok(());
        }
    }
    child.wait().await?;
    anyhow::bail!("journal ended")
}

impl App {
    pub(super) fn open_service(&mut self) -> Action {
        self.menu = Some(Menu::Service(None));
        Action::Continue
    }
    pub(super) fn service_action(&mut self, op: Operation) -> Action {
        if !self.flow.service_installed {
            self.notify(
                NoticeLevel::Warning,
                "Unit not installed · F2 Doctor".into(),
            );
            return Action::Continue;
        }
        let owner = self.flow.owner;
        match (owner, op) {
            (
                Owner::ExternalService { main_pid: Some(_) },
                Operation::Stop | Operation::Restart,
            )
            | (Owner::Stopped, Operation::Start)
                if !matches!(self.state, crate::core::KernelState::Starting) =>
            {
                let message = format!(
                    "systemctl {} {EXTERNAL_UNIT}? This can interrupt traffic. [y] Confirm · Enter cancels",
                    op.verb()
                );
                self.confirm = Some((
                    message.into(),
                    Action::Terminal(TerminalTask::Service(op, owner)),
                ));
            }
            _ => self.notify(
                NoticeLevel::Warning,
                "Check unit state and ownership · F2 Doctor".into(),
            ),
        }
        Action::Continue
    }

    pub(super) fn request_tun(&mut self) -> Action {
        self.guard_network(Action::Manage(crate::management::Command::ToggleTun(
            Box::new(self.management.snapshot.network.clone()),
        )))
    }

    // Settings switches, the network form and global T share the same gate.
    // The manager checks the expected configuration again after confirmation.
    pub(super) fn guard_network(&mut self, action: Action) -> Action {
        use crate::management::Command;
        let (before, next) = match &action {
            Action::Manage(Command::ToggleTun(expected)) => {
                let mut next = expected.as_ref().clone();
                next.tun = !next.tun;
                (expected.as_ref(), next)
            }
            Action::Manage(Command::SetNetwork { expected, next }) => {
                if !expected.tun_changed(next) {
                    if expected.allow_lan != next.allow_lan {
                        self.confirm =
                            Some(("Change LAN access for the mixed listener?".into(), action));
                        return Action::Continue;
                    }
                    return action;
                }
                (expected.as_ref(), next.as_ref().clone())
            }
            _ => return action,
        };
        if self.management.busy.is_some()
            || matches!(self.state, crate::core::KernelState::Starting)
        {
            self.notify(
                NoticeLevel::Warning,
                "Update in progress · retry TUN when ready".into(),
            );
            return Action::Continue;
        }
        let remote = crate::platform::remote_session();
        let permission = (next.tun && !before.tun)
            .then(crate::platform::check_tun)
            .and_then(Result::err);
        if self.read_only() {
            self.notify(
                NoticeLevel::Warning,
                "TUN is managed externally · F4 Service".into(),
            );
        } else if remote {
            self.menu = Some(Menu::Tun(
                "SSH · route changes can disconnect this session.".into(),
            ));
        } else if let Some(error) = permission {
            self.menu = Some(Menu::Tun(error.to_string()));
        } else {
            let operation = match (before.tun, next.tun) {
                (true, false) => "Disable",
                (false, true) => "Enable",
                _ => "Change",
            };
            let state = |on| if on { "ON" } else { "OFF" };
            let lan = if before.allow_lan != next.allow_lan {
                format!(" · LAN {}", state(next.allow_lan))
            } else {
                String::new()
            };
            let message = format!(
                "{operation} TUN settings?{lan}\nAuto route {} · Redirect {} · Filter IPv6 {}\nConnections may drop.\n[y] Confirm · Enter cancels",
                state(next.tun_auto_route),
                state(next.tun_auto_redirect),
                state(next.tun_filter_ipv6)
            );
            self.confirm = Some((message.into(), action));
        }
        Action::Continue
    }
}
