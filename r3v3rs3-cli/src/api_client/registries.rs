//! Container registries.

use super::*;

pub(super) fn build_registry_payload(
    server: Option<String>,
    username: Option<String>,
    password: Option<String>,
    payload: Option<String>,
) -> anyhow::Result<r3v3rs3_api::platform::RegistryRequest> {
    if let Some(p) = payload {
        load_typed_payload(&p)
    } else {
        let s = server
            .ok_or_else(|| anyhow::anyhow!("--server is required when payload is omitted"))?;
        let u = username
            .ok_or_else(|| anyhow::anyhow!("--username is required when payload is omitted"))?;
        Ok(r3v3rs3_api::platform::RegistryRequest {
            server: s,
            username: u,
            password,
        })
    }
}

impl ApiClient {
    pub async fn list_registries(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::platform::RegistryEntry> =
            self.get_json("/api/registries").await?;
        println!("{:<26} {:<32} USERNAME", "ID", "SERVER");
        println!("{:-<26} {:-<32} {:-<20}", "", "", "");
        for item in &entries {
            println!("{:<26} {:<32} {}", item.id, item.server, item.username);
        }
        Ok(())
    }

    pub async fn add_registry(
        &self,
        server: Option<String>,
        username: Option<String>,
        password: Option<String>,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val = build_registry_payload(server, username, password, payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/registries",
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("registry added");
        print_json(&res)
    }

    pub async fn update_registry(
        &self,
        id: &str,
        server: Option<String>,
        username: Option<String>,
        password: Option<String>,
        payload: Option<String>,
    ) -> anyhow::Result<()> {
        let val = build_registry_payload(server, username, password, payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/registries/{id}"),
                Some(&serde_json::to_value(&val)?),
            )
            .await?;
        println!("registry/{id} updated");
        print_json(&res)
    }

    pub async fn delete_registry(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/registries/{id}"), None)
            .await?;
        println!("registry/{id} deleted");
        Ok(())
    }
}
