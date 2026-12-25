//! Open connections, traffic statistics and the replay of a request.

use super::*;

impl ApiClient {
    pub async fn list_active_connections(&self, proxy_id: Option<&str>) -> anyhow::Result<()> {
        let path = match proxy_id {
            Some(id) => format!("/api/traffic/connections?proxy_id={id}"),
            None => "/api/traffic/connections".to_string(),
        };
        let conns: Vec<r3v3rs3_api::traffic::ActiveConnectionInfo> = self.get_json(&path).await?;
        if conns.is_empty() {
            println!("No active long-lived connections found.");
            return Ok(());
        }

        println!(
            "{:<10} {:<12} {:<20} {:<24} {:<12} {:<14} {:<14} SPEED",
            "ID", "PROTO", "PROXY", "CLIENT", "UPTIME", "SENT", "RECV"
        );
        println!(
            "{:-<10} {:-<12} {:-<20} {:-<24} {:-<12} {:-<14} {:-<14} {:-<12}",
            "", "", "", "", "", "", "", ""
        );

        for c in &conns {
            let proto = c.protocol.as_str();
            let uptime = format_duration_secs(c.uptime_secs);
            let sent = format_cli_bytes(c.bytes_sent);
            let recv = format_cli_bytes(c.bytes_received);
            let speed = format!("{}/s", format_cli_bytes(c.current_rate_bps));

            println!(
                "{:<10} {:<12} {:<20} {:<24} {:<12} {:<14} {:<14} {}",
                c.id, proto, c.proxy_name, c.client_addr, uptime, sent, recv, speed
            );
        }
        Ok(())
    }

    pub async fn terminate_active_connection(&self, id: &str) -> anyhow::Result<()> {
        let path = format!("/api/traffic/connections/{id}");
        self.request(Method::DELETE, &path, None).await?;
        println!("connection/{id} terminated successfully");
        Ok(())
    }

    pub async fn get_traffic_priority_stats(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, "/api/traffic/priority", None)
            .await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn traffic_geo(&self) -> anyhow::Result<()> {
        let res: r3v3rs3_api::traffic::TrafficGeoDistribution =
            self.get_json("/api/traffic/geo").await?;
        println!("{:<10} {:<12} PERCENTAGE", "COUNTRY", "REQUESTS");
        println!("{:-<10} {:-<12} {:-<10}", "", "", "");
        for item in &res.top_countries {
            println!(
                "{:<10} {:<12} {:.1}%",
                item.country, item.count, item.percentage
            );
        }
        Ok(())
    }

    pub async fn traffic_replay(&self, id: u64) -> anyhow::Result<()> {
        let entry: r3v3rs3_api::traffic::AccessLogEntry =
            self.get_json(&format!("/api/traffic/{id}")).await?;
        let request = replay_request(entry)?;
        let res: r3v3rs3_api::traffic::RequestReplayResponse =
            self.post_json("/api/traffic/replay", &request).await?;
        println!(
            "traffic log entry {id} replayed (status: {}, latency: {:.2}ms)",
            res.status, res.latency_ms
        );
        if let Some(err) = res.error {
            println!("replay error: {err}");
        }
        Ok(())
    }
}

/// The request that sends an access log entry again to the address that the client requested, with
/// the body that the entry stored.
pub(super) fn replay_request(
    entry: r3v3rs3_api::traffic::AccessLogEntry,
) -> anyhow::Result<r3v3rs3_api::traffic::RequestReplayRequest> {
    let url = entry
        .request_url()
        .context("the entry names no valid host, so its address is unknown")?;
    Ok(r3v3rs3_api::traffic::RequestReplayRequest {
        method: entry.method,
        url,
        headers: entry.request_headers,
        body: entry.request_body,
        timeout_ms: Some(10000),
        allow_internal: false,
        insecure_skip_verify: false,
    })
}
