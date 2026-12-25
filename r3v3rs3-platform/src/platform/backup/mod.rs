//! The backups of the managed databases. A backup is the dump of the engine, gzipped, in the
//! `backups` directory of the config directory, with one JSON manifest per file. A restore
//! uploads the dump back into the running container and runs the restore command of the engine.

mod config;
mod drill;
mod dump;
mod dump_file;
mod format;
mod new_database;
mod recovery;
mod restore;
mod s3_list;
mod schedule;
mod ssh;
#[cfg(test)]
mod tests;
mod upload;
mod verify;

use super::stop::{is_stopped, never, unless_stopped};
use super::{Platform, is_local, proxy};
use crate::clock::unix_ms;
use crate::runtime::ContainerRuntime;
use anyhow::{Context, bail};
use async_compression::tokio::bufread::GzipEncoder;
#[cfg(any(test, feature = "test-util"))]
pub use dump::dump_for_test;
use dump::{dump_plan, take_dump_to};
pub use dump_file::{DumpFile, gzip};
pub(super) use new_database::FirstRestore;
use r3v3rs3_api::container::{AppName, ContainerName};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppEntry, BackupConfig, BackupDrillDetails, BackupEntry, DeploymentEntry, EngineInfo,
    PitrRange, PitrRestoreRequest, PitrRestoreResponse, RestoreFromS3Request,
    RestoreFromS3Response, S3BackupSnapshot, WalSegment,
};
pub(super) use recovery::segments_in;
#[cfg(any(test, feature = "test-util"))]
pub use restore::restore_for_test;
use schedule::log_unverified_backup;
pub use schedule::spawn_scheduler;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// The settings row of the backup configuration in the platform database.
pub const BACKUP_CONFIG: &str = "backup_config";

/// The directory under the config directory that holds the backups.
pub const BACKUP_DIR: &str = "backups";

/// The settings row of the sealed S3 secret key.
pub(super) const S3_SECRET: &str = "backup_s3_secret";

/// The associated data that binds the sealed S3 secret key.
pub(super) const S3_SECRET_AAD: &str = "backup/s3/secret_key";

/// The settings row of the sealed SFTP secret key/password.
pub(super) const SFTP_SECRET: &str = "backup_sftp_secret";

/// The associated data that binds the sealed SFTP secret.
pub(super) const SFTP_SECRET_AAD: &str = "backup/sftp/secret";

/// The settings row of the sealed rsync secret password.
pub(super) const RSYNC_SECRET: &str = "backup_rsync_secret";

/// The associated data that binds the sealed rsync secret.
pub(super) const RSYNC_SECRET_AAD: &str = "backup/rsync/secret";

impl Platform {
    /// The backups of one database, newest first.
    pub async fn list_backups(&self, db_id: ShortId) -> anyhow::Result<Vec<BackupEntry>> {
        let dir = self.backup_dir(db_id).await?;
        let mut entries = Vec::new();
        let mut reader = match tokio::fs::read_dir(&dir).await {
            Ok(reader) => reader,
            // A database without a backup has no directory yet.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
            Err(err) => return Err(err.into()),
        };
        while let Some(file) = reader.next_entry().await? {
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Ok(json) = tokio::fs::read(&path).await
                && let Ok(entry) = serde_json::from_slice::<BackupEntry>(&json)
            {
                entries.push(entry);
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        Ok(entries)
    }

    /// Lists all database backups across all databases, sorted newest first.
    pub async fn list_all_backups(&self) -> anyhow::Result<Vec<BackupEntry>> {
        let apps = self.apps().await?;
        let mut all = Vec::new();
        for app in apps.into_iter().filter(|a| a.spec.database.is_some()) {
            if let Ok(backups) = self.list_backups(app.id).await {
                all.extend(backups);
            }
        }
        all.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        Ok(all)
    }

    /// Computes high-level statistics and overview of all backups in the platform.
    pub async fn backups_overview(&self) -> anyhow::Result<r3v3rs3_api::platform::BackupsOverview> {
        let all = self.list_all_backups().await?;
        let config = self.backup_config().await?;
        let total_bytes: u64 = all.iter().map(|b| b.size).sum();
        let total_backups = all.len();
        let last_backup_at = all.first().map(|b| b.created_at);
        let total_databases = self
            .apps()
            .await?
            .into_iter()
            .filter(|app| app.spec.database.is_some())
            .count();
        let s3_enabled = config.s3.is_some();
        let heartbeat_configured = config
            .heartbeat_url
            .as_ref()
            .is_some_and(|u| !u.trim().is_empty());

        Ok(r3v3rs3_api::platform::BackupsOverview {
            total_backups,
            total_bytes,
            total_databases,
            last_backup_at,
            schedule: config.schedule,
            s3_enabled,
            retention_count: config.keep,
            restore_test_enabled: config.restore_test_enabled,
            heartbeat_configured,
        })
    }

    async fn capture_database_dump(
        &self,
        db_id: ShortId,
        dump_path: &std::path::Path,
    ) -> anyhow::Result<(AppEntry, String, u64, String)> {
        let (app, container, runtime) = self.database_container(db_id).await?;
        let engine = app
            .spec
            .database
            .clone()
            .context("the app is not a managed database")?;
        let info = r3v3rs3_api::platform::app_engine_info(&app.spec)
            .context("the engine is not in the database catalog")?;
        let password = self.database_password(db_id, &info).await?;
        let plan = dump_plan(&engine, &info, &password)?;
        let dump = DumpFile::new(&self.backup_dir).await?;
        let stop = self.shutdown_token();
        take_dump_to(&runtime, &container, plan, &dump.path, stop).await?;
        let (size, sha256) = super::transfer::gzip_file_until(&dump.path, dump_path, stop).await?;
        Ok((app, engine, size, sha256))
    }

    /// Dumps the database of the local target into the backup directory, and applies the
    /// retention of the settings. A shutdown stops the dump and leaves no part of it behind; a
    /// dump that is complete already stays as a local backup, and only its uploads stop.
    pub async fn run_backup(&self, db_id: ShortId) -> anyhow::Result<BackupEntry> {
        let _guard = self.begin_job()?;
        let app = self.app(db_id).await?;
        let _lock = self.lock_app(&app)?;
        let dir = self.backup_dir(db_id).await?;
        tokio::fs::create_dir_all(&dir).await?;
        let id = backup_id();
        let dump_path = dir.join(format!("{id}.dump.gz"));
        let (app, engine, size, sha256) = match self.capture_database_dump(db_id, &dump_path).await
        {
            Ok(captured) => captured,
            Err(err) => {
                let _ = tokio::fs::remove_file(&dump_path).await;
                return Err(err);
            }
        };
        let entry = BackupEntry {
            id,
            app: db_id,
            name: app.name.to_string(),
            engine,
            size,
            sha256,
            created_at: unix_ms() as i64,
            verified_at: None,
            verification_status: None,
            drill: None,
        };
        self.keep_backup(&entry, &dump_path).await?;
        Ok(entry)
    }

    /// Stores a captured dump as a backup and deletes the backups that it replaces. A dump that
    /// cannot be stored is removed. A stored backup is complete, so a failed deletion of an old
    /// one is logged and costs nothing of the new one.
    async fn keep_backup(
        &self,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        if let Err(err) = self.store_backup(entry.app, entry, dump_path).await {
            let _ = tokio::fs::remove_file(dump_path).await;
            return Err(err);
        }
        if let Err(err) = self.apply_retention(entry.app).await {
            tracing::error!(database = %entry.name, "failed to delete the old backups: {err:#}");
        }
        Ok(())
    }

    /// Writes one backup file manifest, uploads it to remote targets, and runs initial
    /// restore testing when enabled.
    async fn store_backup(
        &self,
        db_id: ShortId,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let dir = self.backup_dir(db_id).await?;
        let manifest_path = dir.join(format!("{}.json", entry.id));
        let manifest = serde_json::to_vec(entry)?;
        tokio::fs::write(&manifest_path, manifest).await?;

        self.dispatch_remote_backups(entry, dump_path, &manifest_path)
            .await;

        let summary = format!(
            "Backup of database '{}' completed successfully ({} bytes)",
            entry.name, entry.size
        );
        let data = serde_json::json!({
            "backup_id": entry.id,
            "db_id": db_id.to_string(),
            "db_name": entry.name,
            "engine": entry.engine,
            "size_bytes": entry.size,
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupSuccess,
            summary,
            data,
        )
        .await;

        match self.backup_config().await {
            Ok(config) if config.restore_test_enabled => {
                self.verify_stored_backup(db_id, &entry.id).await;
            }
            Ok(_) => {}
            Err(err) => log_unverified_backup(db_id, &err),
        }
        Ok(())
    }

    /// Verifies a backup that is already stored. A failure leaves the backup in place and goes to
    /// the log, because no caller waits for the result.
    async fn verify_stored_backup(&self, db_id: ShortId, backup_id: &str) {
        if let Err(err) = self.verify_backup(db_id, backup_id).await {
            log_unverified_backup(db_id, &err.context(format!("backup {backup_id}")));
        }
    }

    /// Removes one backup and its manifest. The manifest of a dump that is gone already is
    /// removed too, so that it does not stay in the list.
    pub async fn delete_backup(&self, db_id: ShortId, backup_id: &str) -> anyhow::Result<()> {
        let entry = self.backup_entry(db_id, backup_id).await?;
        let dir = self.backup_dir(db_id).await?;
        match tokio::fs::remove_file(dir.join(format!("{}.dump.gz", entry.id))).await {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        tokio::fs::remove_file(dir.join(format!("{}.json", entry.id))).await?;
        Ok(())
    }

    /// One stored backup, opened for reading, and its size. A download reads it in pieces,
    /// so a backup of any size passes without being held in memory.
    pub async fn open_backup(
        &self,
        db_id: ShortId,
        backup_id: &str,
    ) -> anyhow::Result<(tokio::fs::File, u64)> {
        let entry = self.backup_entry(db_id, backup_id).await?;
        let dir = self.backup_dir(db_id).await?;
        let file = tokio::fs::File::open(dir.join(format!("{}.dump.gz", entry.id))).await?;
        let size = file.metadata().await?.len();
        Ok((file, size))
    }

    /// Deletes the oldest backups beyond the `keep` count of the settings.
    async fn apply_retention(&self, db_id: ShortId) -> anyhow::Result<()> {
        let keep = self.backup_config().await?.keep.max(1);
        let backups = self.list_backups(db_id).await?;
        for entry in backups.into_iter().skip(keep as usize) {
            self.delete_backup(db_id, &entry.id).await?;
        }
        Ok(())
    }

    async fn backup_entry(&self, db_id: ShortId, backup_id: &str) -> anyhow::Result<BackupEntry> {
        self.list_backups(db_id)
            .await?
            .into_iter()
            .find(|entry| entry.id == backup_id)
            .ok_or_else(|| {
                Error::BackupNotFound {
                    id: backup_id.to_string(),
                }
                .into()
            })
    }

    /// The backup directory of one database, named after the immutable app id so that a rename
    /// or a new app with the same name never reaches another app's dumps or WAL timeline.
    pub(super) async fn backup_dir(&self, db_id: ShortId) -> anyhow::Result<std::path::PathBuf> {
        let app = self.app(db_id).await?;
        Ok(self.backup_dir.join(app.id.to_string()))
    }

    /// The running container of a managed database on the local target.
    pub(super) async fn database_container(
        &self,
        db_id: ShortId,
    ) -> anyhow::Result<(
        r3v3rs3_api::platform::AppEntry,
        ContainerName,
        Arc<dyn ContainerRuntime>,
    )> {
        let app = self.app(db_id).await?;
        if app.spec.database.is_none() {
            bail!("the app {} is not a managed database", app.name);
        }
        if !is_local(app.target) {
            return Err(Error::TerminalUnsupported.into());
        }
        let Some(deployment) = self.store.running_deployment(db_id).await? else {
            return Err(Error::AppNotRunning {
                name: app.name.to_string(),
            }
            .into());
        };
        let name = proxy::container_name(db_id, deployment)?;
        let runtime = self.runtime(app.target);
        Ok((app, name, runtime))
    }

    /// Opens the generated password of the database from its secret environment variable.
    pub(super) async fn database_password(
        &self,
        db_id: ShortId,
        info: &EngineInfo,
    ) -> anyhow::Result<String> {
        if info.password_env.is_empty() {
            return Ok(String::new());
        }
        for var in self.store.env(db_id).await? {
            if var.key.as_str() == info.password_env {
                let value = self
                    .keys()
                    .open(&super::env_aad(db_id, var.key.as_str()), &var.sealed)?;
                let value = String::from_utf8(value).context("a password is not UTF-8")?;
                return Ok(value);
            }
        }
        Ok(String::new())
    }
}

/// The local connection string of a MongoDB container, with the user and the password
/// percent-encoded into it.
pub fn mongodb_uri(user: &str, password: &str) -> anyhow::Result<String> {
    let mut uri = url::Url::parse("mongodb://127.0.0.1:27017/?authSource=admin")?;
    uri.set_username(user)
        .map_err(|()| anyhow::anyhow!("the MongoDB user cannot go into a connection string"))?;
    uri.set_password(Some(password))
        .map_err(|()| anyhow::anyhow!("the MongoDB password cannot go into a connection string"))?;
    Ok(uri.to_string())
}

/// The environment that signs `redis-cli` in with the password of the default user. A Redis
/// from before the password, which has none, takes no sign-in.
pub(super) fn redis_auth(password: &str) -> Vec<String> {
    if password.is_empty() {
        Vec::new()
    } else {
        vec![format!("REDISCLI_AUTH={password}")]
    }
}

/// The id of a new backup: the time and four random bytes, both in hex.
pub(super) fn backup_id() -> String {
    format!("{:x}-{:08x}", unix_ms(), rand::random::<u32>())
}
