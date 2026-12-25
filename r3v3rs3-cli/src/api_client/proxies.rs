//! Proxies, their compression dictionaries and stream priority.

use super::*;

impl ApiClient {
    pub async fn list_proxies(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::proxy::ProxyEntry> = self.get_json("/api/proxies").await?;
        println!("{:<26} {:<24} {:<12} PORTS", "ID", "NAME", "PROTOCOL");
        println!("{:-<26} {:-<24} {:-<12} {:-<16}", "", "", "", "");
        for item in &entries {
            let protocol = match &item.proxy.kind {
                r3v3rs3_api::proxy::ProxyKind::Http(_) => "http",
                r3v3rs3_api::proxy::ProxyKind::Tcp(_) => "tcp",
                r3v3rs3_api::proxy::ProxyKind::Udp(_) => "udp",
            };
            let ports = item
                .proxy
                .ports
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{:<26} {:<24} {:<12} {}",
                item.id, item.proxy.name, protocol, ports
            );
        }
        Ok(())
    }

    pub async fn get_proxy(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/proxies/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_proxy(&self, payload: &str) -> anyhow::Result<()> {
        let proxy: r3v3rs3_api::proxy::Proxy = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/proxies",
                Some(&serde_json::to_value(&proxy)?),
            )
            .await?;
        println!("proxy added");
        print_json(&res)
    }

    pub async fn update_proxy(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let proxy: r3v3rs3_api::proxy::Proxy = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/proxies/{id}"),
                Some(&serde_json::to_value(&proxy)?),
            )
            .await?;
        println!("proxy/{id} updated");
        print_json(&res)
    }

    pub async fn proxy_status(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/proxies/{id}/status"), None)
            .await?;
        print_json(&res)
    }

    pub async fn check_proxy_grpc_health(
        &self,
        id: &str,
        service: Option<&str>,
        target_url: Option<&str>,
    ) -> anyhow::Result<()> {
        let body = r3v3rs3_api::grpc::GrpcHealthCheckRequest {
            service: service.map(str::to_string),
            target_url: target_url.map(str::to_string),
        };
        let res: r3v3rs3_api::grpc::GrpcHealthCheckResponse = self
            .post_json(&format!("/api/proxies/{id}/grpc/health"), &body)
            .await?;
        let healthy = res.healthy;
        let status = res.status;
        let status_code = res.status_code;
        let grpc_status = res.grpc_status;
        let grpc_name = &res.grpc_status_name;
        let latency_ms = res.latency_ms;

        let status_str = status.as_str();
        let status_colored = if healthy {
            format!("\x1b[32m{status_str}\x1b[0m")
        } else {
            format!("\x1b[31m{status_str}\x1b[0m")
        };
        println!("Proxy ID:       {id}");
        println!("Healthy:        {}", if healthy { "yes" } else { "no" });
        println!("Serving Status: {status_colored} (code {status_code})");
        println!("gRPC Status:    {grpc_status} ({grpc_name})");
        if let Some(ref msg) = res.grpc_message {
            println!("gRPC Message:   {msg}");
        }
        println!("Latency:        {latency_ms} ms");
        Ok(())
    }

    pub async fn delete_proxy(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/proxies/{id}"), None)
            .await?;
        println!("proxy/{id} deleted");
        Ok(())
    }

    pub async fn purge_cache(&self, id: &str, path: Option<&str>) -> anyhow::Result<()> {
        let url = match path {
            Some(p) => {
                let encoded: String = url::form_urlencoded::byte_serialize(p.as_bytes()).collect();
                format!("/api/proxies/{id}/cache?path={encoded}")
            }
            None => format!("/api/proxies/{id}/cache"),
        };
        self.request(Method::DELETE, &url, None).await?;
        println!("proxy/{id} cache purged");
        Ok(())
    }

    pub async fn list_proxy_dictionaries(&self, proxy_id: &str) -> anyhow::Result<()> {
        let list: serde_json::Value = self
            .get_json(&format!("/api/proxies/{proxy_id}/dictionaries"))
            .await?;
        print_json(&list)
    }

    pub async fn get_proxy_dictionary(&self, proxy_id: &str, dict_id: &str) -> anyhow::Result<()> {
        let dict: serde_json::Value = self
            .get_json(&format!("/api/proxies/{proxy_id}/dictionaries/{dict_id}"))
            .await?;
        print_json(&dict)
    }

    pub async fn create_proxy_dictionary(
        &self,
        proxy_id: &str,
        name: &str,
        match_pattern: &str,
        path: &str,
        data: &str,
    ) -> anyhow::Result<()> {
        let raw_data = if let Some(file_path) = data.strip_prefix('@') {
            std::fs::read_to_string(file_path)
                .with_context(|| format!("failed to read dictionary file from {file_path}"))?
        } else {
            data.to_string()
        };
        let request = r3v3rs3_api::compression_dictionary::CompressionDictionaryRequest {
            name: name.to_string(),
            match_pattern: match_pattern.to_string(),
            path: path.to_string(),
            raw_data,
        };
        let created = self
            .request(
                Method::POST,
                &format!("/api/proxies/{proxy_id}/dictionaries"),
                Some(&serde_json::to_value(&request)?),
            )
            .await?;
        print_json(&created)
    }

    pub async fn delete_proxy_dictionary(
        &self,
        proxy_id: &str,
        dict_id: &str,
    ) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/proxies/{proxy_id}/dictionaries/{dict_id}"),
            None,
        )
        .await?;
        println!("Compression dictionary {dict_id} deleted from proxy {proxy_id}");
        Ok(())
    }

    pub async fn get_stream_priority(&self, id: &str) -> anyhow::Result<()> {
        let res: r3v3rs3_api::priority::StreamPriorityConfig = self
            .get_json(&format!("/api/proxies/{id}/priority"))
            .await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn set_stream_priority(
        &self,
        id: &str,
        enable: bool,
        inject_header: Option<bool>,
        adaptive_concurrency: Option<bool>,
    ) -> anyhow::Result<()> {
        let mut config: r3v3rs3_api::priority::StreamPriorityConfig = self
            .get_json(&format!("/api/proxies/{id}/priority"))
            .await?;
        config.enabled = enable;
        if let Some(inject) = inject_header {
            config.inject_header = inject;
        }
        if let Some(adaptive) = adaptive_concurrency {
            config.adaptive_concurrency = adaptive;
        }

        let body = r3v3rs3_api::priority::SetStreamPriorityRequest { config };
        // The API answers `null` on success.
        let () = self
            .put_json(&format!("/api/proxies/{id}/priority"), &body)
            .await?;
        println!("proxy/{id} stream_priority enabled set to {enable}");
        Ok(())
    }
}
