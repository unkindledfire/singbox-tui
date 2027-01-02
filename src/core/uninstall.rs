use std::{fs, io, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};

use super::{
    ownership::{ExternalService, external_service},
    state::{CoreState, RuntimeLock, VerifiedProcess},
    verified_session,
};

fn verify_owner(process: &VerifiedProcess) -> Result<()> {
    let status = fs::read_to_string(format!("/proc/{}/status", process.id()))
        .context("checking the managed kernel's user")?;
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    // SAFETY: this system call takes no arguments.
    let user = unsafe { libc::geteuid() };
    ensure!(
        ids.is_some_and(|ids| ids.split_whitespace().eq([user.to_string().as_str(); 4])),
        "the verified kernel does not belong to the current user"
    );
    Ok(())
}

pub(crate) async fn with_stopped_managed_kernel<T>(
    runtime: &Path,
    cleanup: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let runtime = match fs::symlink_metadata(runtime) {
        Ok(metadata) if metadata.is_dir() => Some(runtime),
        Ok(_) => bail!("runtime path must be a real directory"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("checking the runtime directory"),
    };
    // Keep the same lock the TUI uses through stopping and removal.
    let _lock = runtime.map(RuntimeLock::acquire).transpose()?;
    match external_service().await {
        ExternalService::Inactive => {}
        ExternalService::Active { .. } => {
            bail!("boxtui-core.service is active. Manage that service before uninstalling")
        }
        ExternalService::Unknown => bail!("could not confirm the state of boxtui-core.service"),
    }
    if let Some(runtime) = runtime
        && let Some((_, process)) = verified_session(runtime)?
    {
        verify_owner(&process)?;
        match process.signal(libc::SIGTERM) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error).context("stopping the verified managed kernel"),
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while process.alive()? {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            io::Result::Ok(())
        })
        .await
        .context("the managed kernel did not exit within five seconds")??;
        CoreState::clear(runtime)?;
    }
    cleanup()
}
