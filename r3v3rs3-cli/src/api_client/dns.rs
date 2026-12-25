//! DNS credentials.

use super::*;

impl ApiClient {
    pub async fn list_dns(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::acme::DnsCredentialInfo> =
            self.get_json("/api/dns_credentials").await?;
        println!("{:<26} {:<30} PROVIDER", "ID", "NAME");
        println!("{:-<26} {:-<30} {:-<20}", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<30} {}",
                item.id,
                item.name,
                item.provider.as_str()
            );
        }
        Ok(())
    }

    pub async fn get_dns(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/dns_credentials/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_dns(&self, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::acme::DnsCredentialRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/dns_credentials",
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("dns credential added");
        print_json(&res)
    }

    pub async fn update_dns(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::acme::DnsCredentialRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/dns_credentials/{id}"),
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("dns-credential/{id} updated");
        print_json(&res)
    }

    pub async fn delete_dns(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/dns_credentials/{id}"), None)
            .await?;
        println!("dns-credential/{id} deleted");
        Ok(())
    }
}
