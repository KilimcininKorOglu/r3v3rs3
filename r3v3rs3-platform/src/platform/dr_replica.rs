//! Copies the disaster recovery bundles to the S3 target of the backup settings.

use super::Platform;
use super::backup::{BACKUP_CONFIG, S3_SECRET, S3_SECRET_AAD};
use super::disaster_recovery::{DATABASES, existing_bundle, open_read_only, write_manifest};
use crate::cdn::fetch::{HttpClient, build_client};
use crate::keys::crypto::ClusterKeys;
use crate::keys::key_file::load_keys;
use anyhow::Context as _;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::platform::{BackupConfig, DisasterRecoveryBackupEntry, S3Config};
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

async fn upload(http: &HttpClient, s3: &S3Config, id: &str, bundle: &Path) -> anyhow::Result<()> {
    let key = format!("disaster-recovery/{id}.r3bundle");
    super::s3::upload_file(http, s3, &key, bundle)
        .await
        .map_err(|err| {
            tracing::error!(id, "a disaster recovery backup has no S3 copy: {err:#}");
            Error::S3OperationFailed {
                reason: format!("{err:#}"),
            }
            .into()
        })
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
