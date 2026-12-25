//! Disaster recovery backups, on the server and on S3.

use super::*;

impl ApiClient {
    pub async fn list_dr_backups(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::DisasterRecoveryBackupEntry> =
            self.get_json("/api/disaster-recovery/backups").await?;
        println!(
            "{:<26} {:<10} {:<8} {:<15} CREATED",
            "SNAPSHOT ID", "SIZE", "FILES", "S3 REPLICATED"
        );
        println!("{:-<26} {:-<10} {:-<8} {:-<15} {:-<20}", "", "", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<10} {:<8} {:<15} {}",
                item.id,
                format_cli_bytes(item.size),
                item.files_count,
                if item.s3_replicated { "yes" } else { "no" },
                item.created_at
            );
        }
        Ok(())
    }

    pub async fn create_dr_backup(
        &self,
        passphrase: Option<&str>,
        upload_s3: bool,
        include_backups: bool,
    ) -> anyhow::Result<()> {
        let payload = r3v3rs3_api::platform::CreateDisasterRecoveryRequest {
            passphrase: passphrase.map(str::to_string),
            upload_s3,
            include_backups,
        };
        let res = self
            .request(
                Method::POST,
                "/api/disaster-recovery/backups",
                Some(&serde_json::to_value(&payload)?),
            )
            .await?;
        println!("Disaster recovery snapshot created successfully:");
        print_json(&res)
    }

    pub async fn restore_dr_backup(
        &self,
        backup_id: &str,
        passphrase: Option<&str>,
    ) -> anyhow::Result<()> {
        let payload = r3v3rs3_api::platform::RestoreDisasterRecoveryRequest {
            passphrase: passphrase.map(str::to_string),
        };
        self.request(
            Method::POST,
            &format!("/api/disaster-recovery/backups/{backup_id}/restore"),
            Some(&serde_json::to_value(&payload)?),
        )
        .await?;
        println!(
            "Disaster recovery snapshot {backup_id} restored successfully. The server restarts itself to load it."
        );
        Ok(())
    }

    pub async fn delete_dr_backup(&self, backup_id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/disaster-recovery/backups/{backup_id}"),
            None,
        )
        .await?;
        println!("Disaster recovery snapshot {backup_id} deleted.");
        Ok(())
    }

    pub async fn download_dr_backup(
        &self,
        backup_id: &str,
        output: Option<&str>,
    ) -> anyhow::Result<()> {
        let target_path = output
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{backup_id}.r3bundle"));
        let path = format!("/api/disaster-recovery/backups/{backup_id}/download");
        self.download_to(&path, &target_path).await
    }

    pub async fn list_s3_dr_backups(&self) -> anyhow::Result<()> {
        let copies: Vec<r3v3rs3_api::platform::S3DisasterRecoveryBackup> =
            self.get_json("/api/disaster-recovery/s3/backups").await?;
        println!("{:<26} {:<10} UPLOADED", "SNAPSHOT ID", "SIZE");
        println!("{:-<26} {:-<10} {:-<20}", "", "", "");
        for item in &copies {
            println!(
                "{:<26} {:<10} {}",
                item.id,
                format_cli_bytes(item.size),
                item.last_modified
            );
        }
        Ok(())
    }

    pub async fn download_s3_dr_backup(
        &self,
        backup_id: &str,
        output: Option<&str>,
    ) -> anyhow::Result<()> {
        let default_path = format!("{backup_id}.r3bundle");
        let path = format!("/api/disaster-recovery/s3/backups/{backup_id}/download");
        self.download_to(&path, output.unwrap_or(&default_path))
            .await
    }

    pub async fn restore_s3_dr_backup(
        &self,
        backup_id: &str,
        passphrase: &str,
    ) -> anyhow::Result<()> {
        let payload = r3v3rs3_api::platform::RestoreDisasterRecoveryRequest {
            passphrase: Some(passphrase.to_string()),
        };
        self.request(
            Method::POST,
            &format!("/api/disaster-recovery/s3/backups/{backup_id}/restore"),
            Some(&serde_json::to_value(&payload)?),
        )
        .await?;
        println!(
            "Disaster recovery snapshot {backup_id} restored from S3. The server restarts itself to load it."
        );
        Ok(())
    }

    pub async fn delete_s3_dr_backup(&self, backup_id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/disaster-recovery/s3/backups/{backup_id}"),
            None,
        )
        .await?;
        println!("The S3 copy of disaster recovery snapshot {backup_id} deleted.");
        Ok(())
    }

    pub async fn restore_dr_file(
        &self,
        file: &str,
        passphrase: Option<&str>,
    ) -> anyhow::Result<()> {
        let unreadable = || format!("failed to read bundle file: {file}");
        let bundle = tokio::fs::File::open(file).await.with_context(unreadable)?;
        let size = bundle.metadata().await.with_context(unreadable)?.len();
        let url = format!("{}/api/disaster-recovery/restore-upload", self.server);
        let mut req = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/octet-stream")
            .header("content-length", size);
        if let Some(pass) = passphrase {
            req = req.header("x-passphrase", pass);
        }
        let resp = req
            .body(bundle)
            .send()
            .await
            .context("failed to upload disaster recovery bundle")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("restore-upload failed ({status}): {text}");
        }
        println!(
            "Disaster recovery bundle restored successfully from {file}. The server restarts itself to load it."
        );
        Ok(())
    }
}
