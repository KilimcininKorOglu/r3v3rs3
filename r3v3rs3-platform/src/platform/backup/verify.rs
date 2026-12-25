//! The verification of a stored backup.

use super::drill::{compute_file_sha256, stream_verify_drill};
use super::*;

impl Platform {
    async fn verify_backup_checksum(
        &self,
        dir: &std::path::Path,
        entry: &mut BackupEntry,
        dump_path: &std::path::Path,
        db_id: ShortId,
    ) -> anyhow::Result<Option<r3v3rs3_api::platform::BackupVerifyReport>> {
        let digest = match compute_file_sha256(dump_path).await {
            Ok(d) => d,
            Err(err) => {
                let msg = format!("checksum calculation failed: {err:#}");
                self.save_verification_result(dir, entry, false, &msg, None)
                    .await?;
                self.dispatch_verification_failed(db_id, entry, &msg).await;
                return Ok(Some(self.build_verify_report(
                    &entry.id,
                    false,
                    0,
                    "read_error",
                    msg,
                    None,
                )));
            }
        };

        if digest != entry.sha256 {
            let msg = format!(
                "checksum mismatch: expected {}, got {}",
                entry.sha256, digest
            );
            self.save_verification_result(dir, entry, false, &msg, None)
                .await?;
            self.dispatch_verification_failed(db_id, entry, &msg).await;
            return Ok(Some(
                self.build_verify_report(&entry.id, false, 0, "unknown", msg, None),
            ));
        }
        Ok(None)
    }

    fn build_verify_report(
        &self,
        id: &str,
        verified: bool,
        uncompressed_size: u64,
        format_detected: &str,
        message: String,
        drill: Option<BackupDrillDetails>,
    ) -> r3v3rs3_api::platform::BackupVerifyReport {
        r3v3rs3_api::platform::BackupVerifyReport {
            backup_id: id.to_string(),
            verified,
            uncompressed_size,
            format_detected: format_detected.to_string(),
            message,
            drill,
        }
    }

    /// Tests decompression, integrity, and runs a simulated restore drill on a backup dump.
    pub async fn verify_backup(
        &self,
        db_id: ShortId,
        backup_id: &str,
    ) -> anyhow::Result<r3v3rs3_api::platform::BackupVerifyReport> {
        let mut entry = self.backup_entry(db_id, backup_id).await?;
        let dir = self.backup_dir(db_id).await?;
        let dump_path = dir.join(format!("{}.dump.gz", entry.id));
        let started_at = std::time::Instant::now();

        if let Some(report) = self
            .verify_backup_checksum(&dir, &mut entry, &dump_path, db_id)
            .await?
        {
            return Ok(report);
        }

        let (drill, uncompressed_size) =
            match stream_verify_drill(&entry.engine, &dump_path, started_at).await {
                Ok(res) => res,
                Err(err) => {
                    let msg = format!("decompression failed: {err:#}");
                    self.save_verification_result(&dir, &mut entry, false, &msg, None)
                        .await?;
                    self.dispatch_verification_failed(db_id, &entry, &msg).await;
                    return Ok(self.build_verify_report(
                        &entry.id,
                        false,
                        0,
                        "corrupt_gzip",
                        msg,
                        None,
                    ));
                }
            };

        let valid = drill.integrity_check_passed;
        let msg = drill.summary.clone();
        self.save_verification_result(&dir, &mut entry, valid, &msg, Some(drill.clone()))
            .await?;

        if !valid {
            self.dispatch_verification_failed(db_id, &entry, &msg).await;
        }

        let format_detected = drill.drill_mode.clone();
        Ok(self.build_verify_report(
            &entry.id,
            valid,
            uncompressed_size,
            &format_detected,
            msg,
            Some(drill),
        ))
    }

    async fn dispatch_verification_failed(
        &self,
        db_id: ShortId,
        entry: &BackupEntry,
        error_msg: &str,
    ) {
        let summary = format!(
            "Backup verification failed for database {}: {error_msg}",
            entry.name
        );
        let data = serde_json::json!({
            "app_id": db_id,
            "backup_id": entry.id,
            "database_name": entry.name,
            "engine": entry.engine,
            "size_bytes": entry.size,
            "error": error_msg,
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupVerificationFailed,
            summary,
            data,
        )
        .await;
    }

    async fn save_verification_result(
        &self,
        dir: &std::path::Path,
        entry: &mut BackupEntry,
        valid: bool,
        status: &str,
        drill: Option<BackupDrillDetails>,
    ) -> anyhow::Result<()> {
        entry.verified_at = Some(unix_ms() as i64);
        entry.verification_status = Some(if valid {
            "valid".to_string()
        } else {
            format!("failed: {status}")
        });
        entry.drill = drill;
        let manifest = serde_json::to_vec(entry)?;
        tokio::fs::write(dir.join(format!("{}.json", entry.id)), manifest).await?;
        Ok(())
    }
}
