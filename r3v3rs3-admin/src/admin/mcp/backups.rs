//! Backups of databases and volumes, and the point-in-time recovery of databases.

use crate::admin::mcp::*;

/// The optional filter of `list_s3_database_backups`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct S3ListParams {
    /// Only the snapshots of this database name.
    pub database: Option<String>,
}

/// The arguments of `delete_database_backup`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeleteBackupParams {
    /// The database app id.
    pub db_id: String,
    /// The backup id.
    pub backup_id: String,
}

/// The arguments of `test_database_backup`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TestBackupParams {
    /// The database app id.
    pub db_id: String,
    /// The backup id to test.
    pub backup_id: String,
}

/// The arguments of `restore_database_pitr`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RestoreDatabasePitrParams {
    /// The database app id.
    pub id: String,
    /// Target restore timestamp in unix milliseconds (e.g. 1761642000000).
    pub target_time: u64,
    /// Optional database name if restoring as a new branched database (PITR Clone).
    pub new_name: Option<String>,
    /// Optional host port if restoring as a new branched database.
    pub host_port: Option<u16>,
}

/// The `{ "config": {...} }` argument of `update_backup_config`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateBackupConfigParams {
    /// The whole backup configuration (`{"schedule": "02:00", "keep": 7, "s3": {...}, "sftp": {...},
    /// "rsync": {...}, "restore_test_enabled": true, "heartbeat_url": "https://..."}`).
    /// `schedule` is a time of day as `HH:MM`; an empty schedule turns the backup scheduler off.
    pub config: r3v3rs3_api::platform::BackupConfig,
}

/// An app and one of its volumes.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct VolumeParams {
    /// The id of the app.
    pub id: String,
    /// The name of the volume.
    pub volume: String,
}

/// An app, one of its volumes and a stored backup of it.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct VolumeBackupParams {
    /// The id of the app.
    pub id: String,
    /// The name of the volume.
    pub volume: String,
    /// The id of the backup.
    pub backup_id: String,
}

#[tool_router(router = backups_router, vis = "pub(super)")]
impl McpServer {
    /// List database backup snapshots.
    #[tool(
        description = "List the backups of a managed database (`id`), newest first, with each backup id, engine, size, creation time and the result of its last restore test. Read-only; any account without a proxy list."
    )]
    async fn list_database_backups(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let backups = platform.list_backups(id).await.map_err(any_error)?;
        json_result(backups)
    }

    /// List the backups of every database.
    #[tool(
        description = "List the backups of every managed database with their database, size and creation time. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_all_backups(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let list = crate::admin::backups::list_all(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(list.0)
    }

    /// Summarize the backups of every database.
    #[tool(
        description = "Summarize the database backups: counts, total size, the newest backup and the databases without one. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_backups_overview(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let overview = crate::admin::backups::overview(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(overview.0)
    }

    /// Run a scheduled-style backup of one database now.
    #[tool(
        description = "Run a backup of the database `id` now, with the retention and S3 replication of the backup configuration, and return the new backup entry. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn run_database_backup_now(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = r3v3rs3_api::platform::RunBackupRequest {
            database_id: parse_id(&params.id)?,
        };
        let entry = crate::admin::backups::run_backup_now(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Restore a database from one of its backups.
    #[tool(
        description = "Restore the database `db_id` from its backup `backup_id` (from `list_database_backups`). The current data of the database is replaced. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn restore_database_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.db_id)?;
        let _ = crate::admin::backups::restore(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path((id, params.backup_id.clone())),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "restored": params.backup_id }))
    }

    /// List the backups stored in S3.
    #[tool(
        description = "List the database backup snapshots in the S3 bucket of the backup configuration, optionally only those of the database name `database`. Fails with `s3_not_configured` when no S3 storage is set. Read-only; any account can call it."
    )]
    async fn list_s3_database_backups(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<S3ListParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let query = r3v3rs3_api::platform::S3SnapshotsQuery {
            database: params.database,
        };
        let list = crate::admin::backups::list_s3(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(list.0)
    }

    /// Restore a database from an S3 snapshot.
    #[tool(
        description = "Restore a database from an S3 snapshot. `request` is the body of POST /api/databases/s3/restore: `key` (from `list_s3_database_backups`) and either `target_db_id` (restore into that database) or `new_database_name` with an optional `engine` (create a new database). A new database takes the snapshot in its deployment before it serves: `list_app_deployments` with the returned `app_id` shows `running` after the restore, or `failed` with the reason. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn restore_s3_database_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::platform::RestoreFromS3Request = json_arg(params.request)?;
        let done = crate::admin::backups::restore_s3(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(done.0)
    }

    /// List the stored backups of an app volume.
    #[tool(
        description = "List the stored snapshot backups of the volume `volume` of the app `id`: backup id, size and time. Needs an admin account."
    )]
    async fn list_volume_backups(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VolumeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let path = (parse_id(&params.id)?, params.volume);
        let entries = crate::admin::app_files::list_volume_backups(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(entries.0)
    }

    /// Back up an app volume now.
    #[tool(
        description = "Store a snapshot backup of the volume `volume` of the running app `id` and return it. The CLI command `r3 app volumes download-backup` saves the archive. Needs a token with the edit scope and an admin account."
    )]
    async fn create_volume_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VolumeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let path = (parse_id(&params.id)?, params.volume);
        let entry = crate::admin::app_files::create_volume_backup(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Restore an app volume from a backup.
    #[tool(
        description = "Replace the content of the volume `volume` of the app `id` with the stored backup `backup_id`. Needs a token with the edit scope and an admin account."
    )]
    async fn restore_volume_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VolumeBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let path = (parse_id(&params.id)?, params.volume, params.backup_id);
        let axum::Json(()) = crate::admin::app_files::restore_volume_backup(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "restored": true }))
    }

    /// Delete a stored volume backup.
    #[tool(
        description = "Delete the stored backup `backup_id` of the volume `volume` of the app `id`. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_volume_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VolumeBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let path = (parse_id(&params.id)?, params.volume, params.backup_id);
        let axum::Json(()) = crate::admin::app_files::delete_volume_backup(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "deleted": true }))
    }

    /// Take an immediate database backup snapshot.
    #[tool(
        description = "Take a backup of a managed database (`id`) now: a compressed dump made with the dump tool of its engine, copied to the configured S3, SFTP or rsync targets. Afterwards the oldest backups beyond the `keep` count are deleted. Returns the new backup entry. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_database_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry = crate::admin::backups::create(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Delete a database backup snapshot.
    #[tool(
        description = "Delete one backup (`backup_id` from `list_database_backups`) of a managed database (`db_id`). This cannot be undone. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_database_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.db_id)?;
        let axum::Json(()) = crate::admin::backups::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path((id, params.backup_id.clone())),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": params.backup_id }))
    }

    /// Get database backup storage configuration.
    #[tool(
        description = "Show the backup settings of the managed databases: the daily backup time (`schedule`, `HH:MM`), how many backups to keep, the S3, SFTP and rsync copy targets, restore testing and the heartbeat URL. Secret keys and passwords come back empty, and the heartbeat URL comes back as `<scheme>://<host>/[REDACTED]`, because its path or query is the token of the monitor. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn get_backup_config(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let config = platform.backup_config().await.map_err(any_error)?;
        json_result(config.without_secrets())
    }

    /// Update database backup storage settings.
    #[tool(
        description = "Replace the whole backup configuration with `config` (start from `get_backup_config`; omitted fields fall back to their defaults). An empty secret key or password keeps the stored one, and the heartbeat URL as `get_backup_config` shows it keeps the stored URL; send the whole URL to change it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_backup_config(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateBackupConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let axum::Json(()) = crate::admin::backups::put_config(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.config),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "updated": true }))
    }

    /// Test decompression and format integrity of a database backup snapshot.
    #[tool(
        description = "Check that one backup (`db_id`, `backup_id`) is usable: verify its SHA-256 checksum, decompress it and validate the dump format, without touching the running database. Returns the verification report and records the result on the backup; a failure also sends the `backup.verification_failed` notification. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn test_database_backup(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<TestBackupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.db_id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let report = platform
            .verify_backup(id, &params.backup_id)
            .await
            .map_err(any_error)?;
        let app = platform.app(id).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::TestDatabaseBackup)
            .id(id)
            .summary(format!("{}: test backup {}", app.name, params.backup_id));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(report)
    }

    /// Get the point-in-time recovery (PITR) window and available WAL segments for a database.
    #[tool(
        description = "Show the point-in-time recovery window of a managed database (`id`): the earliest and latest restorable time (Unix milliseconds), the number of base backups and archived log files (PostgreSQL WAL, MySQL and MariaDB binary log, MongoDB oplog, Redis AOF) over every timeline, and whether the running server archives its log; a database that ran before archiving starts it on its next deployment. Pick `target_time` for `restore_database_pitr` inside this window. Read-only; any account without a proxy list."
    )]
    async fn get_database_pitr_range(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let range = platform.pitr_range(id).await.map_err(any_error)?;
        json_result(range)
    }

    /// Restore a database to a specific point in time (PITR).
    #[tool(
        description = "Restore a managed database (`id`) to the state at `target_time` (Unix milliseconds, inside the window of `get_database_pitr_range`) from a base backup plus the archived change log, replayed up to the second before the target. Without `new_name` the running database is overwritten in place, and the archive before the recovery stays reachable for later targets; with `new_name` (and optional `host_port`) a new database is created from that point and the original stays untouched. Returns the restored app, the base backup used and the number of segments replayed. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn restore_database_pitr(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RestoreDatabasePitrParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let new_name = params
            .new_name
            .map(|n| n.parse::<r3v3rs3_api::container::AppName>())
            .transpose()
            .map_err(|e| ErrorData::invalid_params(format!("invalid new_name: {e}"), None))?;
        let request = r3v3rs3_api::platform::PitrRestoreRequest {
            target_time: params.target_time,
            new_name,
            host_port: params.host_port,
        };
        let resp = platform
            .restore_pitr(id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::RestoreDatabasePitr)
            .id(id)
            .summary(format!(
                "{}: PITR target {} (branched: {})",
                resp.app.name, resp.target_time, resp.branched
            ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(resp)
    }

    /// Archive the current WAL or binary log segment from the running database container.
    #[tool(
        description = "Capture the current change log of a running managed database (`id`) and archive it now (PostgreSQL WAL, MySQL and MariaDB binary log, MongoDB oplog, Redis AOF), so the point-in-time recovery window reaches the present. Returns the archived segment. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn archive_database_wal(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let segment = platform.archive_wal(id).await.map_err(any_error)?;
        let app = platform.app(id).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::ArchiveDatabaseWal)
            .id(id)
            .summary(format!("{}: archived WAL {}", app.name, segment.filename));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(segment)
    }

    /// List archived WAL and binary log segments for a database.
    #[tool(
        description = "List the archived change log segments (WAL, binary log, oplog or AOF) of a managed database (`id`) with file name, size and the time range each one covers. Read-only; any account without a proxy list."
    )]
    async fn list_database_wal_segments(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let segments = platform.list_wal_segments(id).await.map_err(any_error)?;
        json_result(segments)
    }
}
