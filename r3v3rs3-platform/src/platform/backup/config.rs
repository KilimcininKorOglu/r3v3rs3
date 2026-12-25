//! The backup settings and their sealed secrets.

use super::ssh::{validate_rsync_config, validate_sftp_config};
use super::*;

/// Checks the SSH targets that the request changes. A stored target without a host key does not
/// block another setting: its uploads fail with the reason until the key is set.
pub(super) fn validate_backup_targets(
    config: &BackupConfig,
    stored: &BackupConfig,
) -> anyhow::Result<()> {
    if let Some(rsync) = &config.rsync
        && config.rsync != stored.rsync
    {
        validate_rsync_config(rsync)?;
    }
    if let Some(sftp) = &config.sftp
        && config.sftp != stored.sftp
    {
        validate_sftp_config(sftp)?;
    }
    Ok(())
}

/// Checks the schedule and the retention of the backup settings. The scheduler reads a schedule
/// that it cannot parse as no schedule, so a wrong value would turn every scheduled backup off
/// without an error.
fn validate_backup_policy(config: &BackupConfig) -> anyhow::Result<()> {
    if !config.schedule.is_empty() && !is_time_of_day(&config.schedule) {
        bail!("the schedule must be a time of day from 00:00 to 23:59 as HH:MM, or empty");
    }
    if config.keep == 0 {
        bail!("keep must be at least 1");
    }
    if config.heartbeat_is_hidden() {
        bail!("the heartbeat URL holds the mark of a hidden value; send the whole URL");
    }
    Ok(())
}

/// Whether the text is `HH:MM` with two digits each, from `00:00` to `23:59`.
fn is_time_of_day(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = [0, 1, 3, 4]
        .iter()
        .all(|&at| bytes.get(at).is_some_and(u8::is_ascii_digit));
    bytes.len() == 5 && bytes[2] == b':' && digits && &text[..2] < "24" && &text[3..] < "60"
}

impl Platform {
    /// The backup settings stored in the platform database, or the defaults.
    pub async fn backup_config(&self) -> anyhow::Result<BackupConfig> {
        match self.store.setting(BACKUP_CONFIG).await? {
            Some(json) => Ok(serde_json::from_str(&json)?),
            None => Ok(BackupConfig::default()),
        }
    }

    /// Replaces the backup settings. Secret keys/passwords in the request replace the stored ones,
    /// empty ones keep them, and removing a target clears its secret. The settings are stored
    /// without secrets; they live sealed in their own rows.
    pub async fn set_backup_config(&self, mut config: BackupConfig) -> anyhow::Result<()> {
        let stored = self.backup_config().await?;
        config.keep_shown_heartbeat(&stored);
        validate_backup_policy(&config)
            .and_then(|()| validate_backup_targets(&config, &stored))
            .map_err(|err| Error::InvalidBackupConfig {
                reason: format!("{err:#}"),
            })?;
        let mut tx = self.store.pool().begin().await?;
        self.save_s3_secret(&mut tx, &mut config.s3).await?;
        self.save_sftp_secret(&mut tx, &mut config.sftp).await?;
        self.save_rsync_secret(&mut tx, &mut config.rsync).await?;
        let json = serde_json::to_string(&config)?;
        self.store
            .set_setting_tx(&mut tx, BACKUP_CONFIG, Some(&json))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn save_s3_secret(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        s3: &mut Option<r3v3rs3_api::platform::S3Config>,
    ) -> anyhow::Result<()> {
        let secret = s3
            .as_mut()
            .map(|s| std::mem::take(&mut s.secret_key))
            .unwrap_or_default();
        match (s3.is_some(), secret.is_empty()) {
            (true, false) => {
                let sealed = hex::encode(self.keys().seal(S3_SECRET_AAD, secret.as_bytes())?);
                self.store
                    .set_setting_tx(tx, S3_SECRET, Some(&sealed))
                    .await
            }
            (true, true) => Ok(()),
            (false, _) => self.store.set_setting_tx(tx, S3_SECRET, None).await,
        }
    }

    async fn save_sftp_secret(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        sftp: &mut Option<r3v3rs3_api::platform::SftpConfig>,
    ) -> anyhow::Result<()> {
        let (key, password) = sftp
            .as_mut()
            .map(|s| (std::mem::take(&mut s.key), std::mem::take(&mut s.password)))
            .unwrap_or_default();
        let secret = if !key.is_empty() { key } else { password };
        match (sftp.is_some(), secret.is_empty()) {
            (true, false) => {
                let sealed = hex::encode(self.keys().seal(SFTP_SECRET_AAD, secret.as_bytes())?);
                self.store
                    .set_setting_tx(tx, SFTP_SECRET, Some(&sealed))
                    .await
            }
            (true, true) => Ok(()),
            (false, _) => self.store.set_setting_tx(tx, SFTP_SECRET, None).await,
        }
    }

    async fn save_rsync_secret(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        rsync: &mut Option<r3v3rs3_api::platform::RsyncConfig>,
    ) -> anyhow::Result<()> {
        let secret = rsync
            .as_mut()
            .map(|r| std::mem::take(&mut r.password))
            .unwrap_or_default();
        match (rsync.is_some(), secret.is_empty()) {
            (true, false) => {
                let sealed = hex::encode(self.keys().seal(RSYNC_SECRET_AAD, secret.as_bytes())?);
                self.store
                    .set_setting_tx(tx, RSYNC_SECRET, Some(&sealed))
                    .await
            }
            (true, true) => Ok(()),
            (false, _) => self.store.set_setting_tx(tx, RSYNC_SECRET, None).await,
        }
    }

    /// The S3 secret key, unsealed. `None` when no secret is stored.
    pub async fn s3_secret(&self) -> anyhow::Result<Option<String>> {
        let Some(sealed) = self.store.setting(S3_SECRET).await? else {
            return Ok(None);
        };
        let sealed_bytes = hex::decode(sealed)?;
        let bytes = self.keys().open(S3_SECRET_AAD, &sealed_bytes)?;
        Ok(Some(String::from_utf8(bytes)?))
    }

    /// The SFTP password or private key, unsealed. `None` when no secret is stored.
    pub async fn sftp_secret(&self) -> anyhow::Result<Option<String>> {
        let Some(sealed) = self.store.setting(SFTP_SECRET).await? else {
            return Ok(None);
        };
        let sealed_bytes = hex::decode(sealed)?;
        let bytes = self.keys().open(SFTP_SECRET_AAD, &sealed_bytes)?;
        Ok(Some(String::from_utf8(bytes)?))
    }

    /// The rsync password, unsealed. `None` when no secret is stored.
    pub async fn rsync_secret(&self) -> anyhow::Result<Option<String>> {
        let Some(sealed) = self.store.setting(RSYNC_SECRET).await? else {
            return Ok(None);
        };
        let sealed_bytes = hex::decode(sealed)?;
        let bytes = self.keys().open(RSYNC_SECRET_AAD, &sealed_bytes)?;
        Ok(Some(String::from_utf8(bytes)?))
    }
}
