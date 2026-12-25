//! Deployment targets.

use super::*;

impl ApiClient {
    pub async fn list_targets(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::TargetEntry> =
            self.get_json("/api/targets").await?;
        println!("{:<26} {:<20} {:<12} STATUS", "ID", "NAME", "KIND");
        println!("{:-<26} {:-<20} {:-<12} {:-<10}", "", "", "", "");
        for item in &entries {
            let kind = match item.kind {
                r3v3rs3_api::platform::TargetKind::Local => "local",
                r3v3rs3_api::platform::TargetKind::Agent => "agent",
            };
            let status = if item.online { "online" } else { "offline" };
            println!("{:<26} {:<20} {:<12} {}", item.id, item.name, kind, status);
        }
        Ok(())
    }

    pub async fn get_target(&self, id: &str) -> anyhow::Result<()> {
        let target: serde_json::Value = self.get_json(&format!("/api/targets/{id}")).await?;
        print_json(&target)
    }

    pub async fn add_target(&self, name: &str, region: Option<&str>) -> anyhow::Result<()> {
        let req = r3v3rs3_api::platform::TargetRequest {
            name: name
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid target name: {e}"))?,
            region: region.map(str::to_string),
        };
        let res: r3v3rs3_api::platform::TargetToken = self.post_json("/api/targets", &req).await?;
        println!(
            "target added: id={}, enrollment token={}",
            res.target.id, res.token
        );
        Ok(())
    }

    pub async fn delete_target(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/targets/{id}"), None)
            .await?;
        println!("target/{id} deleted");
        Ok(())
    }

    pub async fn drain_target(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/targets/{id}/drain"), None)
            .await?;
        println!("target/{id} drained for maintenance");
        Ok(())
    }

    pub async fn undrain_target(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/targets/{id}/undrain"), None)
            .await?;
        println!("target/{id} restored to traffic pool");
        Ok(())
    }

    pub async fn set_target_region(&self, id: &str, region: Option<&str>) -> anyhow::Result<()> {
        let payload = r3v3rs3_api::platform::SetTargetRegionRequest {
            region: region.map(str::to_string),
        };
        let updated: serde_json::Value = self
            .request(
                Method::PUT,
                &format!("/api/targets/{id}/region"),
                Some(&serde_json::to_value(&payload)?),
            )
            .await?;
        println!(
            "target/{id} region set to {}",
            region.unwrap_or("none (global fallback)")
        );
        print_json(&updated)
    }

    pub async fn new_target_token(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, &format!("/api/targets/{id}/token"), None)
            .await?;
        print_json(&res)
    }

    pub async fn upgrade_target(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, &format!("/api/targets/{id}/upgrade"), None)
            .await?;
        println!("target/{id} binary upgrade initiated");
        print_json(&res)
    }

    pub async fn upgrade_all_targets(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, "/api/targets/upgrade", None)
            .await?;
        println!("all agent targets binary upgrade initiated");
        print_json(&res)
    }
}
