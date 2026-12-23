use super::openapi::ErrorResponses;
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::server::self_upgrade;
use crate::server::upgrade::ProcessRequest;
use axum::{Extension, Json, extract::State};
use r3v3rs3_api::app::{UpgradeStage, UpgradeStageResponse, UpgradeStarted};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use tracing::error;

/// Installs the newest release of the server binary and starts the version that carries it.
/// The running server hands its listeners over and drains, so the upgrade does not drop the
/// connections. With `worker_mode = "workers"` the server finishes its running requests and starts
/// again instead, so the ports are closed for a short time.
#[utoipa::path(
    post,
    path = "/",
    tag = "upgrade",
    operation_id = "upgrade_server",
    responses(
        (status = 200, description = "The upgrade is installed and the new process starts.", body = UpgradeStarted),
        ErrorResponses
    )
)]
pub async fn upgrade(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<UpgradeStarted>, AppError> {
    caller.authorize(Permission::Admin)?;

    set_stage(&state, Some(UpgradeStage::CheckingRelease));
    let client = crate::cdn::fetch::build_client()
        .await
        .map_err(|err| log_upgrade_failure(&err, "the HTTP client of the upgrade did not start"))?;
    let json = self_upgrade::fetch_latest(&client)
        .await
        .map_err(|err| log_upgrade_failure(&err, "the release information could not be fetched"))?;
    let current = crate::release::version()
        .map_err(|err| log_upgrade_failure(&err, "the running version is unknown"))?;
    let Some(release) = self_upgrade::parse_release(&String::from_utf8_lossy(&json), current)
        .map_err(|err| log_upgrade_failure(&err, "the release information is not usable"))?
    else {
        set_stage(&state, None);
        return Err(Error::NoNewRelease.into());
    };
    set_stage(&state, Some(UpgradeStage::Downloading));
    let archive = self_upgrade::download(&client, &release.url)
        .await
        .map_err(|err| log_upgrade_failure(&err, "the release archive could not be downloaded"))?;
    set_stage(&state, Some(UpgradeStage::Installing));
    if let Err(err) = self_upgrade::install(&release, &archive) {
        set_stage(&state, None);
        return Err(log_upgrade_failure(&err, "the server upgrade could not be installed").into());
    }

    // The release is on the disk now, and the server can stop right after the request below.
    let record = AuditRecord::new(AuditAction::UpgradeServer);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;

    set_stage(&state, Some(UpgradeStage::HandingOver));
    // The server process picks this up and starts the new version.
    if state.process.try_send(ProcessRequest::HandOver).is_err() {
        set_stage(&state, None);
        return Err(Error::UpgradeFailed.into());
    }
    set_stage(&state, Some(UpgradeStage::Done));
    Ok(Json(UpgradeStarted { tag: release.tag }))
}

/// Logs the cause of a failed upgrade step and maps it to the API error. The alternate format
/// prints the whole chain, so the operating system error below the context stays in the log.
fn log_upgrade_failure(err: &anyhow::Error, message: &str) -> Error {
    error!(error = format!("{err:#}"), "{message}");
    Error::UpgradeFailed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl MakeWriter<'_> for Capture {
        type Writer = Capture;

        fn make_writer(&self) -> Capture {
            self.clone()
        }
    }

    /// Required behavior: the log of a failed upgrade names the operating system error. The
    /// 3.8.9 panels logged only "failed to write the downloaded archive" for a read-only
    /// file system, so the cause stayed hidden.
    #[test]
    fn a_failed_upgrade_step_logs_the_error_below_its_context() {
        const EROFS: i32 = 30;
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .finish();
        let err = anyhow::Error::new(std::io::Error::from_raw_os_error(EROFS))
            .context("failed to write the downloaded archive");

        let mapped = tracing::subscriber::with_default(subscriber, || {
            log_upgrade_failure(&err, "the server upgrade could not be installed")
        });

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(matches!(mapped, Error::UpgradeFailed));
        assert!(
            log.contains("failed to write the downloaded archive"),
            "{log}"
        );
        assert!(log.contains(&format!("os error {EROFS}")), "{log}");
    }
}

/// Returns the step of the upgrade that runs at the moment, for the upgrade dialog.
#[utoipa::path(
    get,
    path = "/status",
    tag = "upgrade",
    operation_id = "get_upgrade_status",
    responses((status = 200, description = "The current upgrade step.", body = UpgradeStageResponse), ErrorResponses)
)]
pub async fn status(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<UpgradeStageResponse>, AppError> {
    caller.authorize(Permission::Read)?;
    let stage = state
        .upgrade_stage
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .copied();
    Ok(Json(UpgradeStageResponse { stage }))
}

/// Stores the current step of the upgrade, or clears it.
fn set_stage(state: &AppState, stage: Option<UpgradeStage>) {
    *state
        .upgrade_stage
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = stage;
}
