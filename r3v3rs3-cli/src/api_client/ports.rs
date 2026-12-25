//! Ports.

use super::*;

impl ApiClient {
    pub async fn list_ports(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::port::PortEntry> = self.get_json("/api/ports").await?;
        println!("{:<26} {:<32} STATUS", "ID", "LISTEN ADDRESS");
        println!("{:-<26} {:-<32} {:-<10}", "", "", "");
        for item in &entries {
            let status = if item.port.active {
                "active"
            } else {
                "inactive"
            };
            println!("{:<26} {:<32} {}", item.id, item.port.listen, status);
        }
        Ok(())
    }

    pub async fn get_port(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/ports/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_port(&self, payload: &str) -> anyhow::Result<()> {
        let port: r3v3rs3_api::port::Port = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/ports",
                Some(&serde_json::to_value(&port)?),
            )
            .await?;
        println!("port added");
        print_json(&res)
    }

    pub async fn update_port(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let port: r3v3rs3_api::port::Port = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/ports/{id}"),
                Some(&serde_json::to_value(&port)?),
            )
            .await?;
        println!("port/{id} updated");
        print_json(&res)
    }

    pub async fn delete_port(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/ports/{id}"), None)
            .await?;
        println!("port/{id} deleted");
        Ok(())
    }

    pub async fn reset_port(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::POST, &format!("/api/ports/{id}/reset"), None)
            .await?;
        println!("port/{id} listener reset");
        Ok(())
    }

    /// Turns TLS 1.3 0-RTT early data of a port on or off; the server refuses to turn it on for
    /// a port without TLS termination.
    pub async fn update_port_early_data(&self, id: &str, enable: bool) -> anyhow::Result<()> {
        let body = serde_json::json!({ "enabled": enable });
        self.request(
            Method::PUT,
            &format!("/api/ports/{id}/early_data"),
            Some(&body),
        )
        .await?;
        println!("port/{id} early_data set to {enable}");
        Ok(())
    }

    /// Turns the transparent option of a TCP or UDP port on or off; the server refuses it on
    /// another port and with a loopback upstream server.
    pub async fn update_port_transparent(&self, id: &str, enable: bool) -> anyhow::Result<()> {
        let body = serde_json::json!({ "enabled": enable });
        self.request(
            Method::PUT,
            &format!("/api/ports/{id}/transparent"),
            Some(&body),
        )
        .await?;
        println!("port/{id} transparent set to {enable}");
        Ok(())
    }
}
