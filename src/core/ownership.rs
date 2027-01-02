use std::path::Path;

pub const EXTERNAL_UNIT: &str = "boxtui-core.service";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalService {
    Inactive,
    Active { main_pid: Option<u32> },
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RuntimeOwnership {
    #[default]
    Stopped,
    Managed {
        pid: u32,
    },
    ExternalService {
        main_pid: Option<u32>,
    },
    Conflict {
        managed_pid: Option<u32>,
        service_pid: Option<u32>,
    },
    Unknown,
}

impl RuntimeOwnership {
    pub fn classify(service: ExternalService, managed: anyhow::Result<Option<u32>>) -> Self {
        match (service, managed) {
            (ExternalService::Inactive, Ok(None)) => Self::Stopped,
            (ExternalService::Inactive, Ok(Some(pid))) => Self::Managed { pid },
            (ExternalService::Active { main_pid }, Ok(None)) => Self::ExternalService { main_pid },
            (ExternalService::Active { main_pid }, Ok(Some(pid))) if main_pid == Some(pid) => {
                Self::ExternalService { main_pid }
            }
            (ExternalService::Active { main_pid }, Ok(Some(pid))) => Self::Conflict {
                managed_pid: Some(pid),
                service_pid: main_pid,
            },
            (ExternalService::Active { main_pid }, Err(_)) => Self::Conflict {
                managed_pid: None,
                service_pid: main_pid,
            },
            _ => Self::Unknown,
        }
    }

    pub fn blocks_mutation(self) -> bool {
        matches!(
            self,
            Self::ExternalService { .. } | Self::Conflict { .. } | Self::Unknown
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Managed { .. } => "Managed",
            Self::ExternalService { .. } => "External Service",
            Self::Conflict { .. } => "Runtime ownership conflict",
            Self::Unknown => "Runtime ownership unknown",
        }
    }
}

pub async fn detect(runtime: &Path) -> RuntimeOwnership {
    #[cfg(target_os = "linux")]
    {
        let runtime = runtime.to_path_buf();
        let managed = tokio::task::spawn_blocking(move || {
            super::diagnostic_session(&runtime).map(|session| session.map(|(pid, _, _)| pid))
        });
        let (service, managed) = tokio::join!(external_service(), managed);
        RuntimeOwnership::classify(
            service,
            managed.map_err(anyhow::Error::from).and_then(|r| r),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = runtime;
        RuntimeOwnership::Stopped
    }
}

pub async fn external_service() -> ExternalService {
    service_snapshot().await.state
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceSnapshot {
    pub state: ExternalService,
    pub installed: bool,
    pub active: bool,
}

impl ServiceSnapshot {
    const ABSENT: Self = Self {
        state: ExternalService::Inactive,
        installed: false,
        active: false,
    };

    #[cfg(target_os = "linux")]
    const UNKNOWN: Self = Self {
        state: ExternalService::Unknown,
        ..Self::ABSENT
    };

    #[cfg(any(target_os = "linux", test))]
    fn parse(properties: &str) -> Self {
        let state = parse_service(properties);
        Self {
            state,
            installed: properties.lines().any(|line| line == "LoadState=loaded"),
            active: properties.lines().any(|line| line == "ActiveState=active"),
        }
    }
}

pub async fn service_snapshot() -> ServiceSnapshot {
    #[cfg(target_os = "linux")]
    {
        use std::{io::ErrorKind, process::Stdio, time::Duration};

        // sd_booted() uses the same directory to identify a booted systemd system.
        match tokio::fs::metadata("/run/systemd/system").await {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return ServiceSnapshot::ABSENT,
            _ => return ServiceSnapshot::UNKNOWN,
        }

        let output = tokio::process::Command::new("systemctl")
            .args([
                "--system",
                "--no-pager",
                "--no-ask-password",
                "show",
                "--property=LoadState",
                "--property=ActiveState",
                "--property=MainPID",
                "--",
                EXTERNAL_UNIT,
            ])
            .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
            .env_remove("SYSTEMD_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(Duration::from_secs(2), output).await {
            Ok(Ok(output)) if output.status.success() => std::str::from_utf8(&output.stdout)
                .map(ServiceSnapshot::parse)
                .unwrap_or(ServiceSnapshot::UNKNOWN),
            _ => ServiceSnapshot::UNKNOWN,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        ServiceSnapshot::ABSENT
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_service(properties: &str) -> ExternalService {
    let (mut load, mut active, mut pid) = (None, None, None);
    for line in properties.lines() {
        let (property, value) = match line.split_once('=') {
            Some((key, value)) if !value.is_empty() => (key, value),
            _ => return ExternalService::Unknown,
        };
        let target = match property {
            "LoadState" => &mut load,
            "ActiveState" => &mut active,
            "MainPID" => &mut pid,
            _ => continue,
        };
        if target.replace(value).is_some() {
            return ExternalService::Unknown;
        }
    }
    let Some(pid) = pid.and_then(|value| value.parse::<u32>().ok()) else {
        return ExternalService::Unknown;
    };
    match (load, active, pid) {
        (Some("loaded" | "masked" | "not-found"), Some("inactive" | "failed"), 0) => {
            ExternalService::Inactive
        }
        (
            Some("loaded" | "masked" | "not-found"),
            Some(
                "active" | "activating" | "deactivating" | "reloading" | "refreshing"
                | "maintenance",
            ),
            pid,
        ) => ExternalService::Active {
            main_pid: (pid > 0).then_some(pid),
        },
        _ => ExternalService::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_service_remains_identifiable_when_stopped() {
        let snapshot = ServiceSnapshot::parse("LoadState=loaded\nActiveState=inactive\nMainPID=0");
        assert!(snapshot.installed && !snapshot.active);
        assert_eq!(snapshot.state, ExternalService::Inactive);
    }

    #[test]
    fn detects_active_and_transitional_units() {
        for state in [
            "active",
            "activating",
            "deactivating",
            "reloading",
            "refreshing",
            "maintenance",
        ] {
            assert_eq!(
                parse_service(&format!(
                    "MainPID=42\nLoadState=loaded\nActiveState={state}\n"
                )),
                ExternalService::Active { main_pid: Some(42) }
            );
        }
        assert_eq!(
            parse_service("MainPID=0\nLoadState=loaded\nActiveState=activating\n"),
            ExternalService::Active { main_pid: None }
        );
    }

    #[test]
    fn accepts_only_explicitly_inactive_units_as_inactive() {
        assert_eq!(
            parse_service("MainPID=0\nLoadState=not-found\nActiveState=inactive\n"),
            ExternalService::Inactive
        );
        assert_eq!(
            parse_service("ActiveState=failed\nMainPID=0\nLoadState=loaded\n"),
            ExternalService::Inactive
        );
        for invalid in [
            "",
            "ActiveState=inactive\nMainPID=0\n",
            "ActiveState=inactive\nMainPID=987\nLoadState=loaded\n",
            "ActiveState=inactive\nMainPID=0\nLoadState=error\n",
            "ActiveState=inactive\nMainPID=0\nLoadState=loaded\nActiveState=active\n",
        ] {
            assert_eq!(parse_service(invalid), ExternalService::Unknown);
        }
    }

    #[test]
    fn restricts_control_for_external_conflicting_and_unverified_processes() {
        let service = ExternalService::Active { main_pid: Some(42) };
        assert_eq!(
            RuntimeOwnership::classify(service, Ok(Some(42))),
            RuntimeOwnership::ExternalService { main_pid: Some(42) }
        );
        assert_eq!(
            RuntimeOwnership::classify(service, Ok(Some(27))),
            RuntimeOwnership::Conflict {
                managed_pid: Some(27),
                service_pid: Some(42),
            }
        );
        assert!(
            RuntimeOwnership::classify(service, Err(anyhow::anyhow!("invalid snapshot")))
                .blocks_mutation()
        );
        assert!(
            RuntimeOwnership::classify(ExternalService::Unknown, Ok(Some(27))).blocks_mutation()
        );
        assert!(
            !RuntimeOwnership::classify(ExternalService::Inactive, Ok(Some(27))).blocks_mutation()
        );
        assert!(!RuntimeOwnership::classify(ExternalService::Inactive, Ok(None)).blocks_mutation());
    }
}
