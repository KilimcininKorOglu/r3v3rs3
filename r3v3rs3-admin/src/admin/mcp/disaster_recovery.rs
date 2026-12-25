//! Disaster recovery backups and their copies on S3.

use crate::admin::mcp::*;

/// The arguments of `create_disaster_recovery_backup`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateDrBackupParams {
    /// The passphrase that encrypts the bundle with AES-256-GCM; a restore needs the same one.
    pub passphrase: String,
    /// Whether to replicate the backup to configured S3 storage.
    pub upload_s3: Option<bool>,
    /// Whether to add the local database and volume backups of the server.
    pub include_backups: Option<bool>,
}

/// The arguments of `restore_disaster_recovery_backup` and `restore_s3_disaster_recovery_backup`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RestoreDrBackupParams {
    /// Identifier of the disaster recovery backup snapshot to restore.
    pub backup_id: String,
    /// The passphrase that the bundle was created with.
    pub passphrase: String,
}

/// The arguments of `delete_disaster_recovery_backup` and `delete_s3_disaster_recovery_backup`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeleteDrBackupParams {
    /// Identifier of the disaster recovery backup snapshot to delete.
    pub backup_id: String,
}

#[tool_router(router = disaster_recovery_router, vis = "pub(super)")]
impl McpServer {
    /// List all full disaster recovery backup snapshots.
    #[tool(
        description = "List the disaster recovery bundles stored on this server with their id, creation time, size, whether they are encrypted and the number of files they hold. Takes no arguments. Read-only; admin accounts only."
    )]
    async fn list_disaster_recovery_backups(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let backups = crate::admin::disaster_recovery::list(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(backups.0)
    }

    /// Create a full system disaster recovery backup snapshot.
    #[tool(
        description = "Pack the whole server state into one AES-256-GCM encrypted disaster recovery bundle: settings, ports, proxies, access lists, certificates, accounts, the platform database and the platform secrets key. `passphrase` encrypts it; keep it safe, because the bundle cannot be restored without it. `upload_s3` (default true) also copies the bundle to the S3 bucket of the backup settings; without a bucket the bundle stays local. When the copy fails, the tool returns the error and the local bundle stays in `list_disaster_recovery_backups`. `include_backups` (default false) adds the local database backups, log archives and volume backups of the server; the bundle grows by their size, and a disk without that room refuses it. Returns the new bundle entry. Needs a token with the edit scope and an admin account."
    )]
    async fn create_disaster_recovery_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateDrBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = r3v3rs3_api::platform::CreateDisasterRecoveryRequest {
            passphrase: Some(params.passphrase),
            upload_s3: params.upload_s3.unwrap_or(true),
            include_backups: params.include_backups.unwrap_or_default(),
        };
        let backup = crate::admin::disaster_recovery::create(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(backup.0)
    }

    /// Restore a full system disaster recovery backup snapshot by ID.
    #[tool(
        description = "Overwrite the current server state with a disaster recovery bundle (`backup_id` from `list_disaster_recovery_backups`), decrypted with its `passphrase`. Every setting, proxy, account and platform record made after the bundle is lost. The server then restarts itself to load the restored state, so its ports and this endpoint are closed for a short time. Returns the number of restored files. Needs a token with the edit scope and an admin account."
    )]
    async fn restore_disaster_recovery_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RestoreDrBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = r3v3rs3_api::platform::RestoreDisasterRecoveryRequest {
            passphrase: Some(params.passphrase),
        };
        let restored = crate::admin::disaster_recovery::restore(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.backup_id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({
            "status": "restored",
            "files_restored": restored.0,
            "message": "Disaster recovery snapshot restored successfully. The server restarts itself to load it."
        }))
    }

    /// Delete a full system disaster recovery backup snapshot by ID.
    #[tool(
        description = "Delete one disaster recovery bundle (`backup_id`) from this server. A copy in S3 stays; `delete_s3_disaster_recovery_backup` deletes it. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_disaster_recovery_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteDrBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = crate::admin::disaster_recovery::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.backup_id),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({
            "status": "deleted"
        }))
    }

    /// List the S3 copies of the disaster recovery backups.
    #[tool(
        description = "List the copies of disaster recovery bundles in the S3 bucket of the backup settings with their id, size and upload time, newest first. The list comes from the bucket alone, so it also names the bundles of a server that lost its disk. Takes no arguments. Without an S3 target the tool returns an error. Read-only; admin accounts only."
    )]
    async fn list_s3_disaster_recovery_backups(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let copies = crate::admin::disaster_recovery::list_s3(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(copies.0)
    }

    /// Restore the S3 copy of a disaster recovery backup by ID.
    #[tool(
        description = "Overwrite the current server state with the S3 copy of a disaster recovery bundle (`backup_id` from `list_s3_disaster_recovery_backups`), decrypted with its `passphrase`. The server downloads and checks the copy first, and a refused copy changes nothing. Every setting, proxy, account and platform record made after the bundle is lost. The server then restarts itself to load the restored state, so its ports and this endpoint are closed for a short time. Returns the number of restored files. Needs a token with the edit scope and an admin account."
    )]
    async fn restore_s3_disaster_recovery_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RestoreDrBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = r3v3rs3_api::platform::RestoreDisasterRecoveryRequest {
            passphrase: Some(params.passphrase),
        };
        let restored = crate::admin::disaster_recovery::restore_s3(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.backup_id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({
            "status": "restored",
            "files_restored": restored.0,
            "message": "Disaster recovery snapshot restored from S3. The server restarts itself to load it."
        }))
    }

    /// Delete the S3 copy of a disaster recovery backup by ID.
    #[tool(
        description = "Delete the S3 copy of one disaster recovery bundle (`backup_id` from `list_s3_disaster_recovery_backups`). The deletion cannot be undone. A bundle on this server stays. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_s3_disaster_recovery_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteDrBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = crate::admin::disaster_recovery::delete_s3(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.backup_id),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({
            "status": "deleted"
        }))
    }
}
