//! The copies of a backup on S3, SFTP and rsync targets.

use super::ssh::{
    format_rsync_rsh, host_key_options, known_hosts_file, rsync_uses_ssh,
    sanitize_sftp_path_component,
};
use super::*;

/// A file that one upload hands to its command. It can hold a private key, so it is deleted when
/// it goes out of scope, also after a failed or cancelled upload.
pub(super) struct UploadFile(std::path::PathBuf);

impl UploadFile {
    pub(super) async fn create(name: &str, content: &str) -> anyhow::Result<Self> {
        let path = std::env::temp_dir().join(format!("{name}-{}", backup_id()));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = options
            .open(&path)
            .await
            .with_context(|| format!("failed to create temporary file {}", path.display()))?;
        let upload_file = Self(path);
        file.write_all(content.as_bytes()).await?;
        file.flush().await?;
        Ok(upload_file)
    }

    pub(super) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for UploadFile {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0) {
            tracing::error!(path = %self.0.display(), %err, "failed to delete a temporary file");
        }
    }
}

impl Platform {
    pub(super) async fn dispatch_remote_backups(
        &self,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
        manifest_path: &std::path::Path,
    ) {
        if let Err(err) = self.upload_to_s3(entry, dump_path).await {
            tracing::error!(
                err = format!("{err:#}"),
                "failed to upload the backup to S3"
            );
            // An upload that the shutdown stopped is no fault of the S3 target.
            if !is_stopped(&err) {
                self.notify_upload_failure(entry, &err).await;
            }
        }
        if let Err(err) = self.upload_to_sftp(entry, dump_path, manifest_path).await {
            tracing::error!(
                err = format!("{err:#}"),
                "failed to upload the backup to SFTP"
            );
        }
        if let Err(err) = self.upload_to_rsync(entry, dump_path, manifest_path).await {
            tracing::error!(
                err = format!("{err:#}"),
                "failed to sync the backup with rsync"
            );
        }
    }

    /// Sends the webhook event of a failed S3 upload.
    async fn notify_upload_failure(&self, entry: &BackupEntry, err: &anyhow::Error) {
        let summary = format!(
            "Remote S3 backup upload failed for database '{}'",
            entry.name
        );
        let data = serde_json::json!({
            "backup_id": entry.id,
            "db_id": entry.app.to_string(),
            "db_name": entry.name,
            "target": "s3",
            "error": err.to_string(),
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupUploadFailed,
            summary,
            data,
        )
        .await;
    }

    /// Uploads one backup to the configured S3 bucket. Does nothing without a target.
    async fn upload_to_s3(
        &self,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let config = self.backup_config().await?;
        let Some(s3) = config.s3 else {
            return Ok(());
        };
        let Some(secret) = self.s3_secret().await? else {
            bail!("the S3 target has no secret key stored");
        };
        let s3 = r3v3rs3_api::platform::S3Config {
            secret_key: secret,
            ..s3
        };
        let stop = self.shutdown_token();
        super::super::s3::upload(self.http().await?, &s3, entry, dump_path, stop).await
    }

    fn sftp_remote_spec(sftp: &r3v3rs3_api::platform::SftpConfig) -> String {
        if !sftp.user.is_empty() {
            format!("{}@{}", sftp.user, sftp.host)
        } else {
            sftp.host.clone()
        }
    }

    pub(super) async fn prepare_sftp_key(secret: &str) -> anyhow::Result<Option<UploadFile>> {
        let is_key =
            !secret.is_empty() && (secret.contains("BEGIN ") || secret.contains("PRIVATE KEY"));
        if !is_key {
            return Ok(None);
        }
        UploadFile::create("sftp-key", secret).await.map(Some)
    }

    pub(super) fn build_sftp_cmd(
        sftp: &r3v3rs3_api::platform::SftpConfig,
        key_path: Option<&std::path::Path>,
        known_hosts: &std::path::Path,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sftp");
        cmd.arg("-P").arg(sftp.port.to_string());
        for option in host_key_options(known_hosts) {
            cmd.arg("-o").arg(option);
        }
        cmd.arg("-o").arg("BatchMode=yes");
        if let Some(key) = key_path {
            cmd.arg("-i").arg(key);
        }
        cmd.arg("-b").arg("-");
        cmd.arg(Self::sftp_remote_spec(sftp));
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd
    }

    /// The SFTP commands that put one backup into the directory of its database, named by the
    /// app id like the local one; the manifest carries the name of the database.
    pub(super) fn build_sftp_batch(
        path: &str,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
        manifest_path: &std::path::Path,
    ) -> anyhow::Result<String> {
        let clean_path = sanitize_sftp_path_component(path)?;
        let target_dir = format!("{}/{}", clean_path.trim_end_matches('/'), entry.app);
        Ok(format!(
            "-mkdir \"{target_dir}\"\nput \"{}\" \"{target_dir}/\"\nput \"{}\" \"{target_dir}/\"\nquit\n",
            dump_path.display(),
            manifest_path.display()
        ))
    }

    pub(super) async fn execute_sftp_batch(
        mut cmd: tokio::process::Command,
        batch: &str,
    ) -> anyhow::Result<()> {
        // A command that runs into the time limit must not go on without its key file.
        let mut child = cmd.kill_on_drop(true).spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(batch.as_bytes()).await;
        }

        let output = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            child.wait_with_output(),
        )
        .await??;

        if !output.status.success() {
            let msg = String::from_utf8_lossy(&output.stderr);
            bail!("sftp upload failed: {msg}");
        }
        Ok(())
    }

    /// Uploads one backup to the configured SFTP server. Does nothing without a target.
    pub(super) async fn upload_to_sftp(
        &self,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
        manifest_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let config = self.backup_config().await?;
        let Some(sftp) = config.sftp else {
            return Ok(());
        };
        let known_hosts = known_hosts_file(&sftp.host_key).await?;
        let secret = self.sftp_secret().await?.unwrap_or_default();
        let batch = Self::build_sftp_batch(&sftp.path, entry, dump_path, manifest_path)?;
        let temp_key = Self::prepare_sftp_key(&secret).await?;
        let key_path = temp_key.as_ref().map(UploadFile::path);
        let cmd = Self::build_sftp_cmd(&sftp, key_path, known_hosts.path());
        let upload = Self::execute_sftp_batch(cmd, &batch);
        unless_stopped(self.shutdown_token(), upload).await
    }

    /// The rsync directory of the database of `entry`, named by the app id like the local one.
    pub(super) fn rsync_dest(
        rsync: &r3v3rs3_api::platform::RsyncConfig,
        entry: &BackupEntry,
    ) -> String {
        format!("{}/{}", rsync.destination.trim_end_matches('/'), entry.app)
    }

    /// Adds the SSH command of a destination over SSH. The returned known hosts file must live as
    /// long as the command runs.
    async fn add_rsync_ssh(
        cmd: &mut tokio::process::Command,
        rsync: &r3v3rs3_api::platform::RsyncConfig,
    ) -> anyhow::Result<Option<UploadFile>> {
        if !rsync_uses_ssh(rsync) {
            return Ok(None);
        }
        let known_hosts = known_hosts_file(&rsync.host_key).await?;
        let rsh = format_rsync_rsh(&rsync.ssh_options, known_hosts.path())?;
        cmd.arg("-e").arg(rsh);
        Ok(Some(known_hosts))
    }

    /// Syncs one backup to the configured rsync destination. Does nothing without a target.
    pub(super) async fn upload_to_rsync(
        &self,
        entry: &BackupEntry,
        dump_path: &std::path::Path,
        manifest_path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let config = self.backup_config().await?;
        let Some(rsync) = config.rsync else {
            return Ok(());
        };
        let secret = self.rsync_secret().await?.unwrap_or_default();
        let dest = Self::rsync_dest(&rsync, entry);

        let mut cmd = tokio::process::Command::new("rsync");
        cmd.arg("-avz").kill_on_drop(true);
        let _known_hosts = Self::add_rsync_ssh(&mut cmd, &rsync).await?;
        if !secret.is_empty() {
            cmd.env("RSYNC_PASSWORD", &secret);
        }
        // A destination that starts with `-` must not become an option, such as another `-e`.
        cmd.arg("--");
        cmd.arg(dump_path);
        cmd.arg(manifest_path);
        cmd.arg(dest);

        unless_stopped(self.shutdown_token(), execute_rsync(cmd)).await
    }
}

/// Runs a prepared rsync command for at most five minutes.
async fn execute_rsync(mut cmd: tokio::process::Command) -> anyhow::Result<()> {
    let output = tokio::time::timeout(Duration::from_secs(300), cmd.output()).await??;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr);
        bail!("rsync failed: {msg}");
    }
    Ok(())
}
