//! Projects and environment groups.

use super::*;

impl ApiClient {
    /// Lists the environment variable groups as id, name and variable count.
    pub async fn list_env_groups(&self) -> anyhow::Result<()> {
        let groups: Vec<Value> = self.get_json("/api/env-groups").await?;
        println!("{:<26} {:<30} VARIABLES", "ID", "NAME");
        for group in &groups {
            let count = group["variables"].as_array().map_or(0, Vec::len);
            let (id, name) = (
                group["id"].as_str().unwrap_or(""),
                group["name"].as_str().unwrap_or(""),
            );
            println!("{id:<26} {name:<30} {count}");
        }
        Ok(())
    }

    pub async fn list_projects(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::ProjectSummary> =
            self.get_json("/api/projects").await?;
        println!("{:<26} {:<30} {:<15} APPS", "ID", "NAME", "ENVIRONMENTS");
        println!("{:-<26} {:-<30} {:-<15} {:-<10}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<30} {:<15} {}",
                item.id, item.name, item.environments_count, item.apps_count
            );
        }
        Ok(())
    }

    pub async fn get_project(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/projects/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn create_project(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> anyhow::Result<()> {
        let body = r3v3rs3_api::platform::ProjectSpec {
            name: name.to_string(),
            description: description.map(str::to_string),
            default_environments: Vec::new(),
        };
        let res = self
            .request(
                Method::POST,
                "/api/projects",
                Some(&serde_json::to_value(&body)?),
            )
            .await?;
        println!("project created");
        print_json(&res)
    }

    pub async fn delete_project(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/projects/{id}"), None)
            .await?;
        println!("project/{id} deleted");
        Ok(())
    }

    pub async fn sync_project_env(
        &self,
        project_id: &str,
        from: &str,
        to: &str,
    ) -> anyhow::Result<()> {
        let body = r3v3rs3_api::platform::EnvironmentSyncRequest {
            source_env_id: from
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid source env id: {e}"))?,
            target_env_id: to
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid target env id: {e}"))?,
            mode: r3v3rs3_api::platform::EnvironmentSyncMode::SyncMissing,
            keys: Vec::new(),
        };
        let res = self
            .request(
                Method::POST,
                &format!("/api/projects/{project_id}/environments/sync"),
                Some(&serde_json::to_value(&body)?),
            )
            .await?;
        println!("project/{project_id} environment variables synchronized from {from} to {to}");
        print_json(&res)
    }
}
