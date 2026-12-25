//! Copies the disaster recovery bundles to the S3 target of the backup settings, and lists, reads
//! and deletes these copies.
//!
//! The copies matter most to a server that lost its disk, so nothing here needs a local backup:
//! the bucket alone tells which copies there are.

use super::Platform;
use super::backup::{BACKUP_CONFIG, S3_SECRET, S3_SECRET_AAD};
use super::disaster_recovery::{
    DATABASES, RESTORE_RESERVE, existing_bundle, list_dr_backups, open_read_only,
    required_passphrase, validate_dr_backup_id, write_manifest,
};
use super::dr_restore::{StagedRestore, UPLOAD_DIR, stage_restore};
use super::transfer::{DiskRoom, Scratch};
use crate::cdn::fetch::{HttpClient, build_client};
use crate::keys::crypto::ClusterKeys;
use crate::keys::key_file::load_keys;
use anyhow::Context as _;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::platform::{
    BackupConfig, DisasterRecoveryBackupEntry, S3Config, S3DisasterRecoveryBackup,
};
use sqlx::SqlitePool;
use std::path::Path;

/// The S3 target of the backup settings. Its secret key is still encrypted.
struct SealedTarget {
    s3: S3Config,
    secret: String,
}

impl SealedTarget {
    fn open(self, keys: &ClusterKeys) -> anyhow::Result<S3Config> {
        let secret = keys.open(S3_SECRET_AAD, &hex::decode(self.secret)?)?;
        Ok(S3Config {
            secret_key: String::from_utf8(secret)?,
            ..self.s3
        })
    }
}

async fn setting(pool: &SqlitePool, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM platform_settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

/// `None` when the backup settings name no S3 target.
async fn sealed_target(pool: &SqlitePool) -> anyhow::Result<Option<SealedTarget>> {
    let Some(config) = setting(pool, BACKUP_CONFIG).await? else {
        return Ok(None);
    };
    let config: BackupConfig = serde_json::from_str(&config)?;
    let Some(s3) = config.s3 else {
        return Ok(None);
    };
    let secret = setting(pool, S3_SECRET)
        .await?
        .ok_or(Error::S3NotConfigured)?;
    Ok(Some(SealedTarget { s3, secret }))
}

/// The directory of the copies under the prefix of the target.
const COPIES_DIR: &str = "disaster-recovery";

/// The name of the copy of a backup, without the prefix of the target.
fn copy_name(id: &str) -> String {
    format!("{COPIES_DIR}/{id}.r3bundle")
}

/// The error of an S3 request. A full disk of this server keeps its own error.
fn s3_failed(err: anyhow::Error) -> anyhow::Error {
    match err.downcast::<Error>() {
        Ok(err) => err.into(),
        Err(err) => Error::S3OperationFailed {
            reason: format!("{err:#}"),
        }
        .into(),
    }
}

async fn upload(http: &HttpClient, s3: &S3Config, id: &str, bundle: &Path) -> anyhow::Result<()> {
    super::s3::upload_file(http, s3, &copy_name(id), bundle)
        .await
        .map_err(|err| {
            tracing::error!(id, "a disaster recovery backup has no S3 copy: {err:#}");
            s3_failed(err)
        })
}

/// The bucket of the backup settings with the client that reaches it.
struct Bucket<'a> {
    http: &'a HttpClient,
    s3: S3Config,
}

impl<'a> Bucket<'a> {
    async fn open(platform: &'a Platform) -> anyhow::Result<Self> {
        let target = sealed_target(platform.store.pool())
            .await?
            .ok_or(Error::S3NotConfigured)?;
        let s3 = target.open(&platform.keys())?;
        let http = platform.http().await?;
        Ok(Self { http, s3 })
    }

    /// The full key of the copy of a backup.
    fn key(&self, id: &str) -> String {
        super::s3::object_key(&self.s3, &copy_name(id))
    }

    /// The backup id of a listed key. The list is outside input, and its prefix is compared as
    /// plain text, so only the exact key that a backup of this server gets is a copy.
    fn copy_id(&self, key: &str) -> Option<String> {
        let id = key.rsplit('/').next()?.strip_suffix(".r3bundle")?;
        validate_dr_backup_id(id).ok()?;
        (self.key(id) == key).then(|| id.to_string())
    }

    async fn copies(&self) -> anyhow::Result<Vec<S3DisasterRecoveryBackup>> {
        let items = super::s3::list_objects(self.http, &self.s3, COPIES_DIR)
            .await
            .map_err(s3_failed)?;
        Ok(items
            .into_iter()
            .filter_map(|item| {
                Some(S3DisasterRecoveryBackup {
                    id: self.copy_id(&item.key)?,
                    size: item.size,
                    last_modified: item.last_modified,
                })
            })
            .collect())
    }

    /// The key of a copy that the bucket has. S3 answers the deletion of a missing object with
    /// a success, so the list decides.
    async fn existing_key(&self, id: &str) -> anyhow::Result<String> {
        if self.copies().await?.iter().any(|copy| copy.id == id) {
            Ok(self.key(id))
        } else {
            Err(Error::BackupNotFound { id: id.to_string() }.into())
        }
    }

    /// Downloads a copy into the file `dest`.
    async fn fetch(&self, id: &str, dest: &Path, mut room: DiskRoom) -> anyhow::Result<()> {
        let key = self.existing_key(id).await?;
        super::s3::download_to_file(self.http, &self.s3, &key, (dest, &mut room))
            .await
            .map(|_| ())
            .map_err(s3_failed)
    }
}

/// Lists the copies in the bucket, newest first.
pub async fn list_s3_dr_backups(
    platform: &Platform,
) -> anyhow::Result<Vec<S3DisasterRecoveryBackup>> {
    let mut copies = Bucket::open(platform).await?.copies().await?;
    copies.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(copies)
}

/// Downloads a copy and opens it for reading, with its size. The file is removed at once; the
/// open handle keeps its content until the download to the caller ends.
pub async fn open_s3_dr_backup(
    config_dir: &Path,
    platform: &Platform,
    id: &str,
) -> anyhow::Result<(tokio::fs::File, u64)> {
    validate_dr_backup_id(id)?;
    let bucket = Bucket::open(platform).await?;
    let scratch = Scratch::new(&config_dir.join(UPLOAD_DIR)).await?;
    let bundle = scratch.path("copy.r3bundle");
    bucket
        .fetch(id, &bundle, DiskRoom::new(config_dir)?)
        .await?;
    let file = tokio::fs::File::open(&bundle).await?;
    let size = file.metadata().await?.len();
    Ok((file, size))
}

/// Stages the restore of a copy. A request without a passphrase asks the bucket for nothing.
pub async fn stage_s3_restore(
    config_dir: &Path,
    platform: &Platform,
    id: &str,
    passphrase: Option<&str>,
) -> anyhow::Result<StagedRestore> {
    validate_dr_backup_id(id)?;
    required_passphrase(passphrase)?;
    let bucket = Bucket::open(platform).await?;
    let scratch = Scratch::new(&config_dir.join(UPLOAD_DIR)).await?;
    let bundle = scratch.path("copy.r3bundle");
    let room = DiskRoom::with_reserve(config_dir, RESTORE_RESERVE)?;
    bucket.fetch(id, &bundle, room).await?;
    stage_restore(config_dir, &bundle, passphrase).await
}

/// Deletes a copy. The local backup stays, and its entry no longer names a copy.
pub async fn delete_s3_dr_backup(
    config_dir: &Path,
    platform: &Platform,
    id: &str,
) -> anyhow::Result<()> {
    validate_dr_backup_id(id)?;
    let bucket = Bucket::open(platform).await?;
    let key = bucket.existing_key(id).await?;
    super::s3::delete_object(bucket.http, &bucket.s3, &key)
        .await
        .map_err(s3_failed)?;
    let backups = list_dr_backups(config_dir).await?;
    let Some(mut entry) = backups.into_iter().find(|entry| entry.id == id) else {
        return Ok(());
    };
    // A deleted local backup must not get its manifest back.
    if existing_bundle(config_dir, id).is_err() {
        return Ok(());
    }
    entry.s3_replicated = false;
    write_manifest(config_dir, &entry).await
}

/// The S3 target of a config directory whose server can run at the same time, so this only reads.
/// The sealed secret is read before the keys, because a key rotation can run too.
pub(super) async fn read_s3_target(config_dir: &Path) -> anyhow::Result<S3Config> {
    let database = DATABASES
        .iter()
        .map(|name| config_dir.join(name))
        .find(|path| path.is_file())
        .ok_or(Error::S3NotConfigured)?;
    let pool = open_read_only(&database).await?;
    let target = sealed_target(&pool).await;
    pool.close().await;
    let target = target
        .context("cannot read the S3 target of the backup settings")?
        .ok_or(Error::S3NotConfigured)?;
    target.open(&load_keys(config_dir).await?)
}

/// Copies the bundle of the server command to the S3 target.
pub(super) async fn upload_bundle(s3: &S3Config, id: &str, bundle: &Path) -> anyhow::Result<()> {
    upload(&build_client().await?, s3, id, bundle).await
}

/// Copies a backup of this server to the S3 target and notes it in the entry. Without a target
/// the backup stays local. The local backup also stays when the copy fails.
pub async fn replicate_dr_backup(
    config_dir: &Path,
    entry: &mut DisasterRecoveryBackupEntry,
    platform: &Platform,
) -> anyhow::Result<()> {
    let Some(target) = sealed_target(platform.store.pool()).await? else {
        return Ok(());
    };
    let s3 = target.open(&platform.keys())?;
    let bundle = existing_bundle(config_dir, &entry.id)?;
    upload(platform.http().await?, &s3, &entry.id, &bundle).await?;
    // A delete during the upload must not leave a manifest without its bundle.
    existing_bundle(config_dir, &entry.id)?;
    entry.s3_replicated = true;
    write_manifest(config_dir, entry).await
}
