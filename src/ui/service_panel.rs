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
        if self.management.busy.is_some()
            || matches!(self.state, crate::core::KernelState::Starting)
        {
            self.notify(
                NoticeLevel::Warning,
                "Update in progress · retry TUN when ready".into(),
            );
            return Action::Continue;
        }
        let data = &self.management.snapshot;
        let remote = crate::platform::remote_session();
        let permission = (!data.tun)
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
            let operation = if data.tun { "Disable" } else { "Enable" };
            let message = format!(
                "{operation} TUN in the active configuration? Auto route: {} · Redirect: {}. Connections may drop. [y] Confirm · Enter cancels",
                data.network.tun_auto_route, data.network.tun_auto_redirect
            );
            self.confirm = Some((
                message.into(),
                Action::Manage(crate::management::Command::ToggleTun(Box::new(
                    data.network.clone(),
                ))),
            ));
        }
        Action::Continue
    }
}
