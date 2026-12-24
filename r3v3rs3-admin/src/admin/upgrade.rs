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
use std::sync::{Arc, Mutex, MutexGuard};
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

    let running = RunningUpgrade::claim(&state.upgrade_stage)?;
    // A client that disconnects drops this request, but not the task, so it cannot leave a half
    // installed release.
    let tag = tokio::spawn(run(state, caller, running))
        .await
        .map_err(|err| log_upgrade_failure(&err.into(), "the upgrade stopped"))??;
    Ok(Json(UpgradeStarted { tag }))
}

/// Installs the newest release, asks the server process to start it, and returns its tag.
async fn run(state: AppState, caller: Caller, running: RunningUpgrade) -> Result<String, Error> {
    let client = crate::cdn::fetch::build_client()
        .await
        .map_err(|err| log_upgrade_failure(&err, "the HTTP client of the upgrade did not start"))?;
    let release = newest_release(&client).await?;
    running.enter(UpgradeStage::Downloading);
    let archive = self_upgrade::download(&client, &release.url)
        .await
        .map_err(|err| log_upgrade_failure(&err, "the release archive could not be downloaded"))?;
    running.enter(UpgradeStage::Installing);
    let tag = release.tag.clone();
    tokio::task::spawn_blocking(move || self_upgrade::install(&release, &archive))
        .await
        .map_err(anyhow::Error::from)
        .flatten()
        .map_err(|err| log_upgrade_failure(&err, "the server upgrade could not be installed"))?;

    // The release is on the disk now, and the server can stop right after the request below.
    let record = AuditRecord::new(AuditAction::UpgradeServer);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;

    running.enter(UpgradeStage::HandingOver);
    // The server process picks this up and starts the new version.
    state
        .process
        .try_send(ProcessRequest::HandOver)
        .map_err(|_| Error::UpgradeFailed)?;
    running.enter(UpgradeStage::Done);
    Ok(tag)
}

/// The newest release of this platform, which must be newer than the running version.
async fn newest_release(
    client: &crate::cdn::fetch::HttpClient,
) -> Result<self_upgrade::Release, Error> {
    let json = self_upgrade::fetch_latest(client)
        .await
        .map_err(|err| log_upgrade_failure(&err, "the release information could not be fetched"))?;
    let current = crate::release::version()
        .map_err(|err| log_upgrade_failure(&err, "the running version is unknown"))?;
    self_upgrade::parse_release(&String::from_utf8_lossy(&json), current)
        .map_err(|err| log_upgrade_failure(&err, "the release information is not usable"))?
        .ok_or(Error::NoNewRelease)
}

type SharedStage = Arc<Mutex<Option<UpgradeStage>>>;

/// The one upgrade that runs. An upgrade that ends before its last step clears the shared step
/// when this value drops, so the next upgrade can start.
struct RunningUpgrade(SharedStage);

impl RunningUpgrade {
    /// Starts an upgrade, unless another one runs. A finished one does not block the next: its new
    /// version can fail to start.
    fn claim(shared: &SharedStage) -> Result<Self, Error> {
        let mut stage = lock(shared);
        if stage.is_some_and(|stage| stage != UpgradeStage::Done) {
            return Err(Error::UpgradeRunning);
        }
        *stage = Some(UpgradeStage::CheckingRelease);
        Ok(Self(shared.clone()))
    }

    fn enter(&self, stage: UpgradeStage) {
        *lock(&self.0) = Some(stage);
    }
}

impl Drop for RunningUpgrade {
    fn drop(&mut self) {
        let mut stage = lock(&self.0);
        if *stage != Some(UpgradeStage::Done) {
            *stage = None;
        }
    }
}

fn lock(stage: &SharedStage) -> MutexGuard<'_, Option<UpgradeStage>> {
    stage
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    use tracing_subscriber::fmt::MakeWriter;

    /// The requirement: one upgrade runs at a time, and a refused one does not touch the step of
    /// the running one.
    #[test]
    fn a_second_upgrade_is_refused_while_one_runs() -> Result<(), Error> {
        let shared = SharedStage::default();
        let running = RunningUpgrade::claim(&shared)?;
        running.enter(UpgradeStage::Downloading);

        let second = RunningUpgrade::claim(&shared).map(|_| ());
        assert!(matches!(second, Err(Error::UpgradeRunning)), "{second:?}");
        assert_eq!(*lock(&shared), Some(UpgradeStage::Downloading));
        Ok(())
    }

    /// The requirement: an upgrade that fails at any step, or that stops while it waits for the
    /// network, leaves no step behind and does not block the next upgrade.
    #[tokio::test]
    async fn an_upgrade_that_stops_does_not_block_the_next_one() -> anyhow::Result<()> {
        let shared = SharedStage::default();
        let running = RunningUpgrade::claim(&shared)?;
        let waits = tokio::spawn(async move {
            running.enter(UpgradeStage::Downloading);
            std::future::pending::<()>().await;
        });
        while *lock(&shared) != Some(UpgradeStage::Downloading) {
            tokio::task::yield_now().await;
        }
        waits.abort();
        let stopped = waits.await.expect_err("the upgrade ended");
        assert!(stopped.is_cancelled(), "{stopped}");

        assert_eq!(*lock(&shared), None);
        RunningUpgrade::claim(&shared)?;
        Ok(())
    }

    /// The requirement of the upgrade dialog: a finished upgrade keeps its last step, because a
    /// server without a step counts as the new version. The new version can fail to start, so
    /// another upgrade is still possible.
    #[test]
    fn a_finished_upgrade_keeps_its_step_and_allows_another() -> Result<(), Error> {
        let shared = SharedStage::default();
        RunningUpgrade::claim(&shared)?.enter(UpgradeStage::Done);
        assert_eq!(*lock(&shared), Some(UpgradeStage::Done));
        RunningUpgrade::claim(&shared)?;
        Ok(())
    }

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
    let stage = *lock(&state.upgrade_stage);
    Ok(Json(UpgradeStageResponse { stage }))
}
