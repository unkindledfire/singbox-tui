use crate::core::ownership::{self, EXTERNAL_UNIT, ExternalService, RuntimeOwnership as Owner};
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use tokio::{process::Command, time::timeout};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Start,
    Stop,
    Restart,
}

impl Operation {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

pub async fn control(operation: Operation, expected: Owner) -> Result<()> {
    use Operation::*;
    let snapshot = ownership::service_snapshot().await;
    ensure!(
        snapshot.installed,
        "Unit unavailable · systemctl status {EXTERNAL_UNIT}"
    );
    let current = snapshot.state;
    let allowed = match (expected, current) {
        (Owner::Stopped, ExternalService::Inactive) => true,
        (
            Owner::ExternalService {
                main_pid: Some(pid),
            },
            ExternalService::Active {
                main_pid: Some(now),
            },
        ) => pid == now,
        _ => false,
    };
    ensure!(
        allowed,
        "Service ownership changed or uncertain · F2 Doctor"
    );
    if matches!(
        (operation, current),
        (Start, ExternalService::Active { .. }) | (Stop, ExternalService::Inactive)
    ) {
        println!("{EXTERNAL_UNIT} · already in requested state");
        return Ok(());
    }
    let result = timeout(
        Duration::from_secs(60),
        Command::new("systemctl")
            .args([
                "--system",
                "--no-pager",
                operation.verb(),
                "--",
                EXTERNAL_UNIT,
            ])
            .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
            .env_remove("SYSTEMD_BUS_ADDRESS")
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("systemd timeout · check service status")?
    .context("systemctl unavailable")?;
    ensure!(
        result.success(),
        "{} failed or authorization declined · systemctl {} {EXTERNAL_UNIT}",
        operation.verb(),
        operation.verb()
    );
    let snapshot = ownership::service_snapshot().await;
    let state = snapshot.state;
    ensure!(
        operation == Stop || snapshot.active,
        "Unit did not reach active state · check F4"
    );
    ensure!(
        matches!(
            (operation, state),
            (Stop, ExternalService::Inactive)
                | (
                    Start | Restart,
                    ExternalService::Active { main_pid: Some(_) }
                )
        ),
        "Unexpected unit state · systemctl status {EXTERNAL_UNIT}"
    );
    println!("{EXTERNAL_UNIT} · {state:?}");
    Ok(())
}

pub const HELPER: &str = "/usr/local/libexec/boxtui-core/enable-tun";

pub async fn authorize(graphical: bool) -> Result<()> {
    ensure!(
        ownership::external_service().await == ExternalService::Inactive,
        "Service active or ownership uncertain"
    );
    ensure!(
        std::path::Path::new(HELPER).is_file(),
        "Administrator must install the TUN helper · see README"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for path in std::path::Path::new(HELPER).ancestors() {
            let info = std::fs::symlink_metadata(path)?;
            ensure!(
                info.uid() == 0 && info.mode() & 0o022 == 0 && !info.is_symlink(),
                "TUN helper must be installed under a protected root-owned directory"
            );
        }
    }
    let program = if graphical {
        "/usr/bin/pkexec"
    } else {
        "/usr/bin/sudo"
    };
    let status = Command::new(program)
        .arg(HELPER)
        .kill_on_drop(true)
        .status()
        .await
        .context("Cannot start system authorization")?;
    ensure!(
        status.success(),
        "TUN authorization cancelled or failed · check F4"
    );
    ensure!(
        matches!(
            ownership::external_service().await,
            ExternalService::Active { main_pid: Some(_) }
        ),
        "Service not running · check F4"
    );
    Ok(())
}
