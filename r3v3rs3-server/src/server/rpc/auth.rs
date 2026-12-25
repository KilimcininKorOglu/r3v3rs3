use super::RpcMethod;
use crate::accounts::Permission;
use crate::audit::AuditLog;
use crate::platform::PlatformHandle;
use crate::running::RunningWork;
use crate::security::{ban::SharedIpBans, login_attempts::SharedLoginAttempts};
use crate::server::state::ServerState;
use crate::sessions::SessionBackend;
use r3v3rs3_api::{
    auth::{LoginRequest, LoginResponse},
    error::Error,
};
use std::sync::Arc;

/// The sessions that the admin API shares with the proxies, and in a cluster with the other nodes.
pub struct GetSessionBackend;

impl RpcMethod for GetSessionBackend {
    type Output = Arc<dyn SessionBackend>;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.session_backend())
    }
}

/// The failed sign-ins and the banned addresses that the admin API shares with the proxies of this
/// process.
pub struct GetLoginAttempts;

impl RpcMethod for GetLoginAttempts {
    type Output = (SharedLoginAttempts, SharedIpBans);
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.login_attempts())
    }
}

/// The audit log, for the sign-ins and the other changes of the admin API outside the RPC methods.
pub struct GetAuditLog;

impl RpcMethod for GetAuditLog {
    type Output = Arc<AuditLog>;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.audit_log())
    }
}

/// The deployment platform, which the admin API calls outside the server loop.
pub struct GetPlatform;

impl RpcMethod for GetPlatform {
    type Output = PlatformHandle;
    const PERMISSION: Permission = Permission::Admin;
    const WAITS_FOR_PLATFORM: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.platform())
    }
}

/// Counts the listeners of the admin API. A stop of the server waits until they answered their
/// running requests.
pub struct GetAdminListeners;

impl RpcMethod for GetAdminListeners {
    type Output = RunningWork;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.admin_listeners())
    }
}

/// The unified SQLite connection pool, shared across storage, platform, and OAuth.
pub struct GetSqlitePool;

impl RpcMethod for GetSqlitePool {
    type Output = Option<sqlx::SqlitePool>;
    const PERMISSION: Permission = Permission::Admin;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.sqlite_pool())
    }
}

/// The tag of the newest release, when the update check found a newer one.
pub struct GetUpdateAvailable;

impl RpcMethod for GetUpdateAvailable {
    type Output = Option<String>;
    const PERMISSION: Permission = Permission::Read;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state.update_available())
    }
}

pub struct VerifyAccount {
    pub request: LoginRequest,
}

impl RpcMethod for VerifyAccount {
    type Output = LoginResponse;
    const PERMISSION: Permission = Permission::Admin;

    /// A valid sign-in reads the accounts again, so an account that `add-user` created while the
    /// server runs gets a session.
    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let public_url = state.config().public_url.clone();
        let response = state
            .storage
            .verify_account(self.request, public_url.as_ref())
            .await?;
        state.reload_accounts().await;
        Ok(response)
    }
}
