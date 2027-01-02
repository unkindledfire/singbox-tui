//! Short-lived CLI sessions use the same lock, process identity and transactions as the UI.
use super::*;
use crate::service::Operation;
use ownership::RuntimeOwnership as Owner;

pub async fn execute(settings: Settings, operation: Operation, service: bool) -> Result<()> {
    process::initialize()?;
    fs::create_dir_all(&settings.runtime_dir).await?;
    let _lock = state::RuntimeLock::acquire(&settings.runtime_dir)?;
    let owner = ownership::detect(&settings.runtime_dir).await;
    match owner {
        Owner::Conflict { .. } | Owner::Unknown => {
            anyhow::bail!("{} · run boxtui doctor", owner.label())
        }
        Owner::Managed { .. } if service => {
            anyhow::bail!("Managed kernel active · refusing service control")
        }
        Owner::ExternalService { .. } => return crate::service::control(operation, owner).await,
        Owner::Stopped if service => return crate::service::control(operation, owner).await,
        Owner::Stopped if operation == Operation::Stop => {
            println!("Already stopped");
            return Ok(());
        }
        Owner::Managed { pid } if operation == Operation::Start => {
            println!("Already running · PID {pid}");
            return Ok(());
        }
        _ => {}
    }
    let (events, mut rx) = mpsc::channel(64);
    let (runtime, _runtime_rx) = mpsc::channel(8);
    let drain = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let Event::Notice(NoticeLevel::Warning | NoticeLevel::Error, message) = event {
                eprintln!("{}", crate::privacy::mask(&message));
            }
        }
    });
    let (mut supervisor, mut input) = prepare_session(
        settings,
        events,
        runtime,
        oneshot::channel().0,
        mpsc::unbounded_channel().0,
    )
    .await?;
    if operation == Operation::Stop {
        anyhow::ensure!(
            ownership::external_service().await == ownership::ExternalService::Inactive,
            "Service ownership changed"
        );
        supervisor.finish(ExitMode::Stop).await?;
        println!("Stopped");
    } else {
        let validated = kernel::validate(&input).await?;
        let prepared = supervisor.accept_validation(validated).await?;
        let rendered = prepared.rendered().await?;
        anyhow::ensure!(
            ownership::external_service().await == ownership::ExternalService::Inactive,
            "Service ownership changed"
        );
        let application = Application {
            executable: input.executable.clone(),
            updates: vec![],
            save: false,
            launch: true,
            hot_reload: false,
            allow_rollback: true,
        };
        let result = supervisor
            .apply_prepared(&mut input, prepared, rendered, application)
            .await;
        let detached = supervisor.finish(ExitMode::Detach).await?;
        result?;
        crate::print_detached(&detached.context("Kernel did not remain running")?);
    }
    drain.abort();
    Ok(())
}

pub async fn status(settings: &Settings) -> Result<()> {
    let runtime = &settings.runtime_dir;
    let owner = ownership::detect(runtime).await;
    if owner == Owner::Stopped && ownership::service_snapshot().await.installed {
        println!("{} · inactive · start --service", ownership::EXTERNAL_UNIT);
    }
    let mut tun = "unavailable";
    let mut mixed = "unavailable".to_owned();
    let mut rates = "unavailable".to_owned();
    let pid = match owner {
        Owner::Managed { pid } => {
            if let Some((saved, process)) = verified_session(runtime)?
                && process.id() == pid
                && let Some(config) = kernel::read_native_json(&fs::read(saved.config).await?)
            {
                tun = if config["inbounds"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|i| i["type"] == "tun"))
                {
                    "on"
                } else {
                    "off"
                };
                if let Ok(Some(addr)) = readiness::local_mixed_listener(pid, &config) {
                    mixed = if settings.preferences.privacy_mask {
                        "[hidden]".into()
                    } else {
                        addr.to_string()
                    };
                }
                if let Ok(Some(endpoint)) = Endpoint::from_config(&config)
                    && let Some(address) = endpoint.local_address()
                    && readiness::owns_listener(pid, address)
                    && process.alive()?
                    && let Ok(Some(sample)) =
                        time::timeout(Duration::from_millis(1600), endpoint.traffic()).await
                {
                    rates = format!("↑ {} B/s  ↓ {} B/s", sample.up, sample.down);
                }
                anyhow::ensure!(process.alive()?, "Kernel exited during sampling");
            }
            Some(pid)
        }
        Owner::ExternalService { main_pid } => main_pid,
        _ => None,
    };
    println!(
        "{} · PID {}\nTUN {tun} · Mixed {mixed}\nTraffic {rates}",
        owner.label(),
        pid.map_or_else(|| "unavailable".into(), |p| p.to_string())
    );
    if let Owner::Conflict {
        managed_pid,
        service_pid,
    } = owner
    {
        println!("Managed {managed_pid:?} · systemd {service_pid:?} · run boxtui doctor");
    }
    Ok(())
}
