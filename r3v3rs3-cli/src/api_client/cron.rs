//! Scheduled commands of the apps.

use super::*;

impl ApiClient {
    pub async fn list_cron(&self, app_id: &str) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::AppScheduledCommand> = self
            .get_json(&format!("/api/apps/{app_id}/commands"))
            .await?;
        println!("{:<26} {:<18} {:<16} COMMAND", "ID", "NAME", "CRON");
        println!("{:-<26} {:-<18} {:-<16} {:-<30}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<18} {:<16} {}",
                item.id, item.name, item.schedule, item.command
            );
        }
        Ok(())
    }

    pub async fn add_cron(
        &self,
        app_id: &str,
        cron: &str,
        command: &str,
        name: Option<&str>,
    ) -> anyhow::Result<()> {
        let req = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: name.unwrap_or(command).to_string(),
            schedule: cron.to_string(),
            command: command.to_string(),
            enabled: true,
        };
        let res: r3v3rs3_api::platform::AppScheduledCommand = self
            .post_json(&format!("/api/apps/{app_id}/commands"), &req)
            .await?;
        println!("scheduled command added to app/{app_id}: id={}", res.id);
        Ok(())
    }

    pub async fn update_cron(
        &self,
        app_id: &str,
        id: &str,
        cron: Option<&str>,
        command: Option<&str>,
        name: Option<&str>,
        payload: Option<&str>,
    ) -> anyhow::Result<()> {
        let existing = if payload.is_none() {
            let list: Vec<r3v3rs3_api::platform::AppScheduledCommand> = self
                .get_json(&format!("/api/apps/{app_id}/commands"))
                .await?;
            list.into_iter().find(|it| it.id.to_string() == id)
        } else {
            None
        };
        let body = build_cron_update_payload(existing.as_ref(), cron, command, name, payload)?;
        let _res: r3v3rs3_api::platform::AppScheduledCommand = self
            .put_json(&format!("/api/apps/{app_id}/commands/{id}"), &body)
            .await?;
        println!("scheduled command/{id} updated on app/{app_id}");
        Ok(())
    }

    pub async fn delete_cron(&self, app_id: &str, id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/apps/{app_id}/commands/{id}"),
            None,
        )
        .await?;
        println!("scheduled command/{id} deleted from app/{app_id}");
        Ok(())
    }

    pub async fn run_cron(&self, app_id: &str, id: &str) -> anyhow::Result<()> {
        let res: r3v3rs3_api::platform::ScheduledCommandRunResult = self
            .post_json(
                &format!("/api/apps/{app_id}/commands/{id}/run"),
                &serde_json::json!({}),
            )
            .await?;
        println!(
            "scheduled command/{id} executed on app/{app_id}: success={}, status={}, duration={}ms",
            res.success, res.status, res.duration_ms
        );
        if !res.output.is_empty() {
            println!("output:\n{}", res.output);
        }
        Ok(())
    }
}

pub fn build_cron_update_payload(
    existing: Option<&r3v3rs3_api::platform::AppScheduledCommand>,
    cron: Option<&str>,
    command: Option<&str>,
    name: Option<&str>,
    payload: Option<&str>,
) -> anyhow::Result<r3v3rs3_api::platform::ScheduledCommandRequest> {
    if let Some(p) = payload {
        return load_typed_payload(p);
    }
    let cur = existing.context("scheduled command not found on application")?;
    Ok(r3v3rs3_api::platform::ScheduledCommandRequest {
        name: name.unwrap_or(&cur.name).to_string(),
        schedule: cron.unwrap_or(&cur.schedule).to_string(),
        command: command.unwrap_or(&cur.command).to_string(),
        enabled: cur.enabled,
    })
}
