//! The restart of the deployment platform while the server loop goes on.
//!
//! The old platform can wait seconds for its jobs, and the new one opens a database and asks the
//! Docker Engine. A task does both, and the loop installs the new platform when the task ends.

use super::rpc::{ErasedRpcMethod, RpcCallback};
use crate::accounts::Caller;
use crate::audit::AuditLog;
use crate::command::ServerCommand;
use crate::platform::PlatformHandle;
use r3v3rs3_api::app::AppConfig;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::error;

/// The longest wait for the jobs of the platform that closes.
const JOB_TIMEOUT: Duration = Duration::from_secs(5);

/// A call of an RPC method that did not run yet.
pub(super) struct Call {
    pub id: usize,
    pub method: Box<dyn ErasedRpcMethod>,
    pub caller: Caller,
}

/// What the server loop does once the new platform is open.
#[derive(Default)]
pub(super) struct AfterRestart {
    /// Set when the public address changed too: whether only the webhooks that waited for an
    /// address are installed.
    pub pending_hooks_only: Option<bool>,
    /// The answer of the call that started the restart.
    pub answer: Option<RpcCallback>,
    /// The calls that wait for the new platform, in the order of their arrival.
    pub calls: Vec<Call>,
}

/// What the task needs to replace the platform.
pub(super) struct Replacement {
    pub old: PlatformHandle,
    pub config: AppConfig,
    pub config_dir: PathBuf,
    pub command: mpsc::Sender<ServerCommand>,
    pub audit: Arc<AuditLog>,
    pub pool: Option<sqlx::SqlitePool>,
}

impl Replacement {
    /// Starts the task. `opened` gets the new platform.
    pub fn spawn(self, opened: watch::Sender<Option<PlatformHandle>>) {
        let replaced = tokio::spawn(self.run());
        tokio::spawn(async move {
            // The calls that wait need an answer also when the task panics.
            let platform = replaced.await.unwrap_or_else(|err| {
                error!(%err, "the restart of the deployment platform stopped");
                PlatformHandle::Failed
            });
            opened.send_replace(Some(platform));
        });
    }

    async fn run(self) -> PlatformHandle {
        self.old.shutdown(JOB_TIMEOUT).await;
        // The closed platform sends nothing more. The new one sends its app ports again; a
        // disabled one opens none.
        let ports = Vec::new();
        let command = ServerCommand::SetAppHostPorts { ports };
        if let Err(err) = self.command.send(command).await {
            error!(%err, "the server stopped before it closed the ports of the apps");
        }
        PlatformHandle::start(
            &self.config,
            &self.config_dir,
            self.command,
            self.audit,
            self.pool,
        )
        .await
    }
}

/// Ends when a restarted platform waits for its installation.
pub(super) async fn opened(platform: &mut watch::Receiver<Option<PlatformHandle>>) {
    if platform.wait_for(Option::is_some).await.is_err() {
        // The server state holds the sender, so it is gone only when the server is.
        std::future::pending::<()>().await;
    }
}
