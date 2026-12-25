use super::RpcMethod;
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::command::ServerCommand;
use crate::server::state::ServerState;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::geoip::{GeoIpStatus, UpdateGeoIpConfigRequest};
use r3v3rs3_api::webhook::WebhookEvent;
use tokio::sync::{oneshot, watch};
use tracing::warn;

/// Retrieves the status and metadata of the currently loaded GeoIP database.
pub struct GetGeoIpStatus;

impl RpcMethod for GetGeoIpStatus {
    type Output = GeoIpStatus;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state
            .registries
            .geoip
            .status(state.config_dir(), &state.config().geoip))
    }
}

/// Updates the GeoIP configuration.
pub struct UpdateGeoIpConfig {
    pub request: UpdateGeoIpConfigRequest,
}

impl RpcMethod for UpdateGeoIpConfig {
    type Output = GeoIpStatus;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.request.validate()?;
        let mut app_config = state.config().clone();
        if let Some(account_id) = self.request.account_id {
            app_config.geoip.account_id = if account_id.trim().is_empty() {
                None
            } else {
                Some(account_id.trim().to_string())
            };
        }
        if let Some(license_key) = self.request.license_key {
            app_config.geoip.license_key = if license_key.trim().is_empty() {
                None
            } else {
                Some(license_key.trim().to_string())
            };
        }
        if let Some(database) = self.request.database {
            app_config.geoip.database = Some(database);
        }
        app_config.geoip.auto_update = self.request.auto_update;
        app_config.geoip.update_interval_days = self.request.update_interval_days;

        state.set_config(app_config).await?;
        Ok(state
            .registries
            .geoip
            .status(state.config_dir(), &state.config().geoip))
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateGeoipConfig))
    }
}

/// The result of a database update. It is `None` while the update runs.
pub type GeoIpUpdate = watch::Receiver<Option<Result<GeoIpStatus, Error>>>;

/// What started an update, for the texts of its webhook events.
#[derive(Clone, Copy)]
enum UpdateTrigger {
    Request,
    Schedule,
}

impl UpdateTrigger {
    fn success_summary(self) -> &'static str {
        match self {
            Self::Request => "GeoIP database updated successfully",
            Self::Schedule => "Automatic GeoIP database update succeeded",
        }
    }

    fn failure_summary(self, err: &anyhow::Error) -> String {
        match self {
            Self::Request => format!("GeoIP database update failed: {err}"),
            Self::Schedule => format!("Automatic GeoIP database update failed: {err}"),
        }
    }
}

/// Returns the update that runs, or starts one. The download can take minutes, so it runs in its
/// own task and the server loop goes on. A task that stopped without a result does not run.
fn join_or_start_update(state: &mut ServerState, trigger: UpdateTrigger) -> GeoIpUpdate {
    if let Some(update) = &state.geoip_update
        && update.borrow().is_none()
        && update.has_changed().is_ok()
    {
        return update.clone();
    }
    let (sender, update) = watch::channel(None);
    state.geoip_update = Some(update.clone());

    let resolver = state.registries.geoip.clone();
    let config = state.config().geoip.clone();
    let config_dir = state.config_dir().to_path_buf();
    let running_platform = state.running_platform();
    let command = state.command_sender();
    tokio::spawn(async move {
        let result = resolver.update_database(&config_dir, &config).await;
        let (event, summary, payload) = webhook_event(trigger, &result);
        let updated = result.is_ok();
        sender.send_replace(Some(result.map_err(|err| Error::GeoIpUpdateFailed {
            reason: err.to_string(),
        })));
        // A server that stops has no worker that needs the database.
        if updated {
            let _ = command.send(ServerCommand::GeoIpUpdated).await;
        }
        // The platform can restart during the download.
        let platform = running_platform.borrow().clone();
        platform
            .dispatch_webhook_event(event, summary, payload)
            .await;
    });
    update
}

fn webhook_event(
    trigger: UpdateTrigger,
    result: &anyhow::Result<GeoIpStatus>,
) -> (WebhookEvent, String, serde_json::Value) {
    match result {
        Ok(status) => (
            WebhookEvent::SystemGeoipUpdated,
            trigger.success_summary().to_string(),
            serde_json::json!({
                "loaded": status.loaded,
                "path": status.database_path,
                "size_bytes": status.file_size_bytes,
                "build_epoch": status.build_epoch,
            }),
        ),
        Err(err) => {
            // The answer to a request names the reason, but nobody waits for a scheduled update.
            if matches!(trigger, UpdateTrigger::Schedule) {
                warn!(%err, "automatic GeoIP database update failed");
            }
            (
                WebhookEvent::SystemGeoipUpdateFailed,
                trigger.failure_summary(err),
                serde_json::json!({ "error": err.to_string() }),
            )
        }
    }
}

/// Waits for the result of an update. An update that stops without one failed.
async fn update_result(mut update: GeoIpUpdate) -> Result<GeoIpStatus, Error> {
    let result = match update.wait_for(Option::is_some).await {
        Ok(result) => (*result).clone(),
        Err(_) => None,
    };
    result.unwrap_or_else(|| {
        Err(Error::GeoIpUpdateFailed {
            reason: "the update stopped before it ended".to_string(),
        })
    })
}

/// Triggers a download and hot-reload of the latest MaxMind GeoLite2 database. A request during a
/// download waits for that one. The output gives the result, which the caller awaits outside the
/// server loop.
pub struct RefreshGeoIpDatabase;

impl RpcMethod for RefreshGeoIpDatabase {
    type Output = oneshot::Receiver<Result<GeoIpStatus, Error>>;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Edit;

    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        let update = join_or_start_update(state, UpdateTrigger::Request);
        let audit = state.audit_log();
        let caller = caller.clone();
        let (reply, result) = oneshot::channel();
        // The call returns before the update ends, so the audit log entry of a successful update
        // comes from here. It does not depend on a client that still waits.
        tokio::spawn(async move {
            let result = update_result(update).await;
            if result.is_ok() && !caller.username.is_empty() {
                let record = AuditRecord::new(AuditAction::UpdateGeoipDatabase);
                audit.record(&caller.username, caller.client, record);
            }
            // A client that went away needs no answer.
            let _ = reply.send(result);
        });
        Ok(result)
    }
}

/// Periodic background check that updates the GeoIP database only if auto_update is true
/// and the update_interval_days has elapsed.
pub struct PeriodicGeoIpUpdateCheck;

impl RpcMethod for PeriodicGeoIpUpdateCheck {
    /// Whether an update runs now.
    type Output = bool;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let config = state.config().geoip.clone();
        if !config.auto_update || config.license_key.is_none() {
            return Ok(false);
        }
        let status = state.registries.geoip.status(state.config_dir(), &config);

        let interval_ms = (config.update_interval_days.max(1) as u64) * 86_400 * 1000;
        let now_ms = crate::clock::unix_ms();
        let last_updated = status.last_updated_ms.unwrap_or(0);

        if now_ms.saturating_sub(last_updated) < interval_ms {
            return Ok(false);
        }

        join_or_start_update(state, UpdateTrigger::Schedule);
        Ok(true)
    }
}
