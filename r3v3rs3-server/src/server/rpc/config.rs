use super::RpcMethod;
use crate::accounts::Permission;
use crate::audit::AuditRecord;
use crate::server::state::ServerState;
use r3v3rs3_api::app::{AppConfig, WebhookConfig};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;

pub struct GetConfig;

impl RpcMethod for GetConfig {
    type Output = AppConfig;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.config().masked())
    }
}

pub struct SetConfig {
    pub config: AppConfig,
}

impl RpcMethod for SetConfig {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;
    const WAITS_FOR_PLATFORM: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state.set_config(self.config).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateConfig))
    }
}

/// Changes some fields of the host firewall settings and keeps every other setting as it is.
pub struct PatchFirewall {
    pub patch: super::Patch<r3v3rs3_api::firewall::FirewallConfig>,
}

impl RpcMethod for PatchFirewall {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;
    const WAITS_FOR_PLATFORM: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let mut config = state.config().clone();
        (self.patch)(&mut config.firewall)?;
        state.set_config(config).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateConfig))
    }
}

/// The notification webhook with its token and the name of the node. The admin API sends a test
/// notification with them outside the server loop, so a slow webhook does not delay the server.
pub struct GetNotificationWebhook;

impl RpcMethod for GetNotificationWebhook {
    type Output = Option<WebhookConfig>;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let config = state.config();
        Ok(config.notifications.webhook.clone())
    }
}

/// Exports a complete configuration backup with secrets masked and accounts excluded.
pub struct ExportConfigBackup;

impl RpcMethod for ExportConfigBackup {
    type Output = r3v3rs3_api::config_backup::ConfigBackup;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state.export_config_backup().await
    }
}

/// Restores the configuration from a backup.
pub struct ImportConfigBackup {
    pub backup: Box<r3v3rs3_api::config_backup::ConfigBackup>,
}

impl RpcMethod for ImportConfigBackup {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Admin;
    const WAITS_FOR_PLATFORM: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state.import_config_backup(*self.backup).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::RestoreConfig).summary(self.backup.summary()))
    }
}
