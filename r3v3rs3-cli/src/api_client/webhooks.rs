//! Outbound webhooks.

use super::*;

impl ApiClient {
    pub async fn list_webhooks(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::webhook::OutboundWebhook> =
            self.get_json("/api/webhooks").await?;
        println!("{:<26} {:<20} {:<40} ENABLED", "ID", "NAME", "URL");
        println!("{:-<26} {:-<20} {:-<40} {:-<10}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<20} {:<40} {}",
                item.id, item.name, item.url, item.enabled
            );
        }
        Ok(())
    }

    pub async fn get_webhook(&self, id: &str) -> anyhow::Result<()> {
        let res: r3v3rs3_api::webhook::OutboundWebhook =
            self.get_json(&format!("/api/webhooks/{id}")).await?;
        let text = serde_json::to_string_pretty(&res)?;
        println!("{text}");
        Ok(())
    }

    pub async fn add_webhook(&self, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::webhook::CreateWebhookRequest = load_typed_payload(payload)?;
        let res: r3v3rs3_api::webhook::OutboundWebhook =
            self.post_json("/api/webhooks", &req).await?;
        println!("webhook added: id={}", res.id);
        Ok(())
    }

    pub async fn update_webhook(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::webhook::UpdateWebhookRequest = load_typed_payload(payload)?;
        let _res: r3v3rs3_api::webhook::OutboundWebhook =
            self.put_json(&format!("/api/webhooks/{id}"), &req).await?;
        println!("webhook/{id} updated");
        Ok(())
    }

    pub async fn delete_webhook(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/webhooks/{id}"), None)
            .await?;
        println!("webhook/{id} deleted");
        Ok(())
    }

    pub async fn test_webhook(&self, id: &str) -> anyhow::Result<()> {
        let req = r3v3rs3_api::webhook::TestWebhookRequest {
            webhook_id: Some(
                id.parse()
                    .map_err(|e| anyhow::anyhow!("invalid webhook id: {e}"))?,
            ),
            url: None,
            secret: None,
            event: None,
        };
        let res: r3v3rs3_api::webhook::TestWebhookResponse =
            self.post_json("/api/webhooks/test", &req).await?;
        println!(
            "webhook/{id} test: success={}, status={:?}, elapsed={}ms",
            res.success, res.status_code, res.elapsed_ms
        );
        println!("message: {}", res.message);
        Ok(())
    }
}
