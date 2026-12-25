use super::RpcMethod;
use crate::accounts::Permission;
use crate::audit::AuditRecord;
use crate::ipc::WorkerCommand;
use crate::server::state::ServerState;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::quarantine::{AutoQuarantineConfig, QuarantinedIpEntry};
use std::net::IpAddr;

/// Retrieves the list of currently quarantined IP addresses.
pub struct GetQuarantinedList;

impl RpcMethod for GetQuarantinedList {
    type Output = Vec<QuarantinedIpEntry>;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.registries.quarantine.list_quarantined())
    }
}

/// Manually quarantines an IP address.
pub struct QuarantineIp {
    pub ip: IpAddr,
    pub reason: String,
    pub duration_seconds: u64,
}

impl RpcMethod for QuarantineIp {
    type Output = QuarantinedIpEntry;
    const PERMISSION: Permission = Permission::Edit;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let quarantine = &state.registries.quarantine;
        if quarantine.is_exempt(&self.ip) {
            return Err(Error::QuarantineAllowedIp {
                ip: self.ip.to_string(),
            });
        }
        let entry = quarantine.quarantine(self.ip, self.reason, self.duration_seconds);
        state.forward_to_worker(WorkerCommand::Quarantine(Box::new(entry.clone())));
        Ok(entry)
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(
            AuditRecord::new(AuditAction::QuarantineIp)
                .summary(format!("{} - {}", self.ip, self.reason)),
        )
    }
}

/// Releases an IP address from quarantine.
pub struct UnquarantineIp {
    pub ip: IpAddr,
}

impl RpcMethod for UnquarantineIp {
    type Output = bool;
    const PERMISSION: Permission = Permission::Edit;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state.forward_to_worker(WorkerCommand::Unquarantine(self.ip));
        Ok(state.registries.quarantine.unban(&self.ip))
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UnquarantineIp).summary(self.ip.to_string()))
    }
}

/// Retrieves the current auto-quarantine configuration.
pub struct GetQuarantineConfig;

impl RpcMethod for GetQuarantineConfig {
    type Output = AutoQuarantineConfig;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.registries.quarantine.get_config())
    }
}

/// Updates and persists the auto-quarantine configuration.
pub struct UpdateQuarantineConfig {
    pub config: AutoQuarantineConfig,
}

impl RpcMethod for UpdateQuarantineConfig {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Edit;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.config.validate()?;
        let mut app_config = state.config().clone();
        app_config.auto_quarantine = self.config;
        state.set_config(app_config).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateQuarantineConfig))
    }
}

/// Changes some fields of the auto-quarantine configuration and persists it.
pub struct PatchQuarantineConfig {
    pub patch: super::Patch<AutoQuarantineConfig>,
}

impl RpcMethod for PatchQuarantineConfig {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::Edit;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let mut app_config = state.config().clone();
        (self.patch)(&mut app_config.auto_quarantine)?;
        app_config.auto_quarantine.validate()?;
        state.set_config(app_config).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateQuarantineConfig))
    }
}
