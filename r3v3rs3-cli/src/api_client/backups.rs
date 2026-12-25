//! Database backups, point-in-time recovery and WAL segments.

use super::*;

impl ApiClient {
    pub async fn run_backup_now(&self, database_id: &str) -> anyhow::Result<()> {
        let body = serde_json::json!({ "database_id": database_id });
        self.print_post("/api/backups/run", &body).await
    }

    pub async fn list_s3_backups(&self, database: Option<&str>) -> anyhow::Result<()> {
        match database {
            Some(name) => {
                let encoded: String =
                    url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
                self.print_get(&format!("/api/databases/s3/backups?database={encoded}"))
                    .await
            }
            None => self.print_get("/api/databases/s3/backups").await,
        }
    }

    pub async fn list_backups(&self, database_id: &str) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::BackupEntry> = self
            .get_json(&format!("/api/databases/{database_id}/backups"))
            .await?;
        println!(
            "{:<26} {:<10} {:<10} CREATED",
            "BACKUP ID", "SIZE", "STATUS"
        );
        println!("{:-<26} {:-<10} {:-<10} {:-<20}", "", "", "", "");
        for item in &entries {
            let status = item.verification_status.as_deref().unwrap_or("-");
            println!(
                "{:<26} {:<10} {:<10} {}",
                item.id,
                format_cli_bytes(item.size),
                status,
                item.created_at
            );
        }
        Ok(())
    }

    pub async fn create_backup(&self, database_id: &str) -> anyhow::Result<()> {
        self.request(
            Method::POST,
            &format!("/api/databases/{database_id}/backups"),
            None,
        )
        .await?;
        println!("backup for database/{database_id} initiated");
        Ok(())
    }

    pub async fn restore_backup(&self, database_id: &str, backup_id: &str) -> anyhow::Result<()> {
        self.request(
            Method::POST,
            &format!("/api/databases/{database_id}/backups/{backup_id}/restore"),
            None,
        )
        .await?;
        println!("database/{database_id} restore initiated from backup/{backup_id}");
        Ok(())
    }

    pub async fn backup_config(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, "/api/backup-config", None)
            .await?;
        print_json(&res)
    }

    pub async fn delete_backup(&self, database_id: &str, backup_id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/databases/{database_id}/backups/{backup_id}"),
            None,
        )
        .await?;
        println!("backup/{backup_id} of database/{database_id} deleted");
        Ok(())
    }

    pub async fn test_database_backup(
        &self,
        database_id: &str,
        backup_id: &str,
    ) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::POST,
                &format!("/api/databases/{database_id}/backups/{backup_id}/test"),
                None,
            )
            .await?;
        println!("backup/{backup_id} test verification completed for database/{database_id}");
        print_json(&res)
    }

    pub async fn get_database_pitr_range(&self, database_id: &str) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::GET,
                &format!("/api/databases/{database_id}/pitr"),
                None,
            )
            .await?;
        print_json(&res)
    }

    pub async fn restore_database_pitr(
        &self,
        database_id: &str,
        target_time: u64,
        new_name: Option<&str>,
        host_port: Option<u16>,
    ) -> anyhow::Result<()> {
        let body =
            build_pitr_restore_payload(target_time, new_name.map(str::to_string), host_port)?;
        let res = self
            .request(
                Method::POST,
                &format!("/api/databases/{database_id}/pitr/restore"),
                Some(&serde_json::to_value(&body)?),
            )
            .await?;
        println!("database/{database_id} PITR restore initiated to timestamp {target_time}");
        print_json(&res)
    }

    pub async fn archive_database_wal(&self, database_id: &str) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::POST,
                &format!("/api/databases/{database_id}/wal/archive"),
                None,
            )
            .await?;
        println!("database/{database_id} WAL segment archival triggered");
        print_json(&res)
    }

    pub async fn list_database_wal_segments(&self, database_id: &str) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::GET,
                &format!("/api/databases/{database_id}/wal/segments"),
                None,
            )
            .await?;
        if let Some(arr) = res.as_array() {
            println!("{:<32} {:<14} STATUS", "FILENAME", "BYTES");
            println!("{:-<32} {:-<14} {:-<10}", "", "", "");
            for item in arr {
                let name = item.get("filename").and_then(|v| v.as_str()).unwrap_or("-");
                let bytes = item.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                println!("{:<32} {:<14} archived", name, format_cli_bytes(bytes));
            }
        } else {
            print_json(&res)?;
        }
        Ok(())
    }
}

pub fn build_pitr_restore_payload(
    target_time: u64,
    new_name: Option<String>,
    host_port: Option<u16>,
) -> anyhow::Result<r3v3rs3_api::platform::PitrRestoreRequest> {
    let new_name = match new_name {
        Some(n) => Some(
            n.parse()
                .map_err(|e| anyhow::anyhow!("invalid database name: {e}"))?,
        ),
        None => None,
    };
    Ok(r3v3rs3_api::platform::PitrRestoreRequest {
        target_time,
        new_name,
        host_port,
    })
}
