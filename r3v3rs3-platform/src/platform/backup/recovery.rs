//! Point-in-time recovery and the archived log segments.

use super::new_database::branch_spec;
use super::*;

/// The archived segments in the directory `dir`, sorted by start time.
pub(in crate::platform) async fn segments_in(
    dir: &std::path::Path,
) -> anyhow::Result<Vec<WalSegment>> {
    let mut segments = Vec::new();
    let mut reader = match tokio::fs::read_dir(dir).await {
        Ok(reader) => reader,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(segments),
        Err(err) => return Err(err.into()),
    };
    while let Some(file) = reader.next_entry().await? {
        let path = file.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Ok(json) = tokio::fs::read(&path).await
            && let Ok(segment) = serde_json::from_slice::<WalSegment>(&json)
        {
            segments.push(segment);
        }
    }
    segments.sort_by_key(|s| s.start_time);
    Ok(segments)
}

impl Platform {
    /// The directory under the config directory that holds WAL / binary log segments.
    pub async fn wal_dir(&self, db_id: ShortId) -> anyhow::Result<std::path::PathBuf> {
        let base = self.backup_dir(db_id).await?;
        Ok(base.join("wal"))
    }

    /// Lists the archived WAL / binary log segments of a database, sorted by start time.
    pub async fn list_wal_segments(&self, db_id: ShortId) -> anyhow::Result<Vec<WalSegment>> {
        segments_in(&self.wal_dir(db_id).await?).await
    }

    /// Archives the current WAL or binary log segment from the running database container.
    pub async fn archive_wal(&self, db_id: ShortId) -> anyhow::Result<WalSegment> {
        // The first call takes a base backup, which a shutdown stops.
        let _guard = self.begin_job()?;
        let stop = self.shutdown_token();
        let app = self.app(db_id).await?;
        match app.spec.database.as_deref() {
            Some("postgres") => self.archive_postgres_wal(db_id, stop).await,
            Some("mysql" | "mariadb") => self.archive_binlog(db_id, stop).await,
            Some("mongodb") => self.archive_oplog(db_id, stop).await,
            Some("redis") => self.archive_aof(db_id, stop).await,
            _ => Err(pitr_unsupported(&app)),
        }
    }

    /// Calculates the point-in-time recovery window and statistics for a database.
    pub async fn pitr_range(&self, db_id: ShortId) -> anyhow::Result<PitrRange> {
        let app = self.app(db_id).await?;
        match app.spec.database.as_deref() {
            Some("postgres") => self.postgres_pitr_range(db_id).await,
            Some("mysql" | "mariadb") => self.binlog_pitr_range(db_id).await,
            Some("mongodb") => self.oplog_pitr_range(db_id).await,
            Some("redis") => self.aof_pitr_range(db_id).await,
            _ => Err(pitr_unsupported(&app)),
        }
    }

    /// Performs point-in-time recovery to the requested timestamp.
    /// If request.new_name is provided, creates a new branched database (PITR Clone)
    /// and restores the base backup and WAL segments into it.
    /// If request.new_name is None, restores in-place into the existing container.
    pub async fn restore_pitr(
        self: &Arc<Self>,
        db_id: ShortId,
        request: PitrRestoreRequest,
    ) -> anyhow::Result<PitrRestoreResponse> {
        let app = self.app(db_id).await?;
        match app.spec.database.as_deref() {
            Some("postgres") => self.restore_postgres_pitr(db_id, &app, request).await,
            Some("mysql" | "mariadb") => self.restore_binlog_pitr(db_id, &app, request).await,
            Some("mongodb") => self.restore_oplog_pitr(db_id, &app, request).await,
            Some("redis") => self.restore_aof_pitr(db_id, &app, request).await,
            _ => Err(pitr_unsupported(&app)),
        }
    }

    pub(in crate::platform) async fn create_pitr_app(
        &self,
        source: &AppEntry,
        new_name: AppName,
        host_port: Option<u16>,
    ) -> anyhow::Result<AppEntry> {
        let resolved_port = match host_port {
            Some(p) => p,
            None => self.allocate_host_port().await?,
        };
        let app_spec = branch_spec(&source.spec, &new_name, resolved_port)?;
        let app_req = r3v3rs3_api::platform::AppRequest {
            name: new_name,
            target: source.target,
            spec: app_spec,
        };
        self.add_app(app_req, unix_ms()).await
    }

    pub(in crate::platform) async fn sync_pitr_password(
        &self,
        source_id: ShortId,
        dest_id: ShortId,
        info: &EngineInfo,
    ) -> anyhow::Result<String> {
        if info.password_env.is_empty() {
            return Ok(String::new());
        }
        let pass = self.database_password(source_id, info).await?;
        // The whole first environment of the engine: MongoDB creates its root user only with
        // both the user and the password variable.
        let entries = super::super::database_env::initial_db_env_entries(info, &pass)?;
        self.set_env(dest_id, entries).await?;
        Ok(pass)
    }
}

/// The error of an engine without a log archive: a recovery from dumps alone could reach only
/// the moments of the dumps, so the platform offers none.
fn pitr_unsupported(app: &AppEntry) -> anyhow::Error {
    Error::PitrUnsupported {
        engine: app.spec.database.clone().unwrap_or_default(),
    }
    .into()
}
