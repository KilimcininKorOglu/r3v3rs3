//! Certificates, ACME entries and the Certificate Transparency monitor.

use super::*;

#[derive(Default)]
pub struct SetCtConfigArgs<'a> {
    pub enable: Option<bool>,
    pub domains: Option<&'a str>,
    pub auto_discover: Option<bool>,
    pub allowed_issuers: Option<&'a str>,
    pub alert_unknown: Option<bool>,
    pub interval: Option<u64>,
    pub api_url: Option<&'a str>,
}

fn apply_ct_args(cur: &mut r3v3rs3_api::ct::CtMonitorConfig, args: SetCtConfigArgs<'_>) {
    if let Some(en) = args.enable {
        cur.enabled = en;
    }
    if let Some(doms) = args.domains {
        cur.monitored_domains = comma_list(doms);
    }
    if let Some(auto) = args.auto_discover {
        cur.auto_discover_domains = auto;
    }
    if let Some(issuers) = args.allowed_issuers {
        cur.allowed_issuers = comma_list(issuers);
    }
    if let Some(alert) = args.alert_unknown {
        cur.alert_on_unknown_issuer = alert;
    }
    if let Some(int) = args.interval {
        cur.check_interval_secs = int;
    }
    if let Some(url) = args.api_url {
        cur.ct_api_url = Some(url.to_string());
    }
}

impl ApiClient {
    pub async fn list_certs(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::cert::CertInfo> = self.get_json("/api/certs").await?;
        println!("{:<26} {:<30} {:<12} ISSUER", "ID", "DOMAINS", "EXPIRES");
        println!("{:-<26} {:-<30} {:-<12} {:-<20}", "", "", "", "");
        for item in &entries {
            let domains = item
                .san
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let expires = item.not_after.to_string();
            println!(
                "{:<26} {:<30} {:<12} {}",
                item.id, domains, expires, item.issuer
            );
        }
        Ok(())
    }

    pub async fn get_cert(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/certs/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn delete_cert(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/certs/{id}"), None)
            .await?;
        println!("cert/{id} deleted");
        Ok(())
    }

    pub async fn cert_coverage(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, "/api/certs/coverage", None)
            .await?;
        print_json(&res)
    }

    pub async fn upload_cert(
        &self,
        cert_path: &str,
        key_path: &str,
        kind: Option<&str>,
    ) -> anyhow::Result<()> {
        let cert_bytes =
            std::fs::read(cert_path).context("failed to read certificate chain file")?;
        let key_bytes = std::fs::read(key_path).context("failed to read private key file")?;
        let kind = kind.unwrap_or("server");

        let part_chain = reqwest::multipart::Part::bytes(cert_bytes)
            .file_name("chain.pem")
            .mime_str("application/x-pem-file")?;
        let part_key = reqwest::multipart::Part::bytes(key_bytes)
            .file_name("key.pem")
            .mime_str("application/x-pem-file")?;

        let form = reqwest::multipart::Form::new()
            .part("chain", part_chain)
            .part("key", part_key);

        let url = format!("{}/api/certs/upload?kind={kind}", self.server);
        let res = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.token))
            .multipart(form)
            .send()
            .await?;
        if !res.status().is_success() {
            let text = res.text().await.unwrap_or_default();
            bail!("failed to upload certificate: {text}");
        }
        println!("certificate uploaded successfully");
        Ok(())
    }

    pub async fn list_acme(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::acme::AcmeInfo> = self.get_json("/api/acme").await?;
        println!("{:<26} {:<32} IDENTIFIERS", "ID", "ACME SERVER");
        println!("{:-<26} {:-<32} {:-<30}", "", "", "");
        for item in &entries {
            let identifiers = item.identifiers.join(", ");
            println!(
                "{:<26} {:<32} {}",
                item.id, item.config.provider, identifiers
            );
        }
        Ok(())
    }

    pub async fn get_acme(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/acme/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_acme(&self, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::acme::AcmeRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/acme",
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("acme order added");
        print_json(&res)
    }

    pub async fn update_acme(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let req: r3v3rs3_api::acme::AcmeRequest = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/acme/{id}"),
                Some(&serde_json::to_value(&req)?),
            )
            .await?;
        println!("acme/{id} updated");
        print_json(&res)
    }

    pub async fn delete_acme(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/acme/{id}"), None)
            .await?;
        println!("acme/{id} deleted");
        Ok(())
    }

    pub async fn order_acme(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, &format!("/api/acme/{id}/order"), None)
            .await?;
        println!("acme/{id} order triggered");
        print_json(&res)
    }

    pub async fn get_acme_cname_instructions(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(
                Method::GET,
                &format!("/api/acme/{id}/cname_instructions"),
                None,
            )
            .await?;
        if let Some(arr) = res.as_array() {
            println!(
                "{:<24} {:<40} {:<40} VERIFIED",
                "DOMAIN", "SOURCE (CUSTOMER CNAME)", "TARGET (ALIAS)"
            );
            println!("{:-<24} {:-<40} {:-<40} {:-<8}", "", "", "", "");
            for item in arr {
                let domain = item.get("domain").and_then(|v| v.as_str()).unwrap_or("-");
                let source = item
                    .get("source_fqdn")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-");
                let target = item
                    .get("target_fqdn")
                    .and_then(|v| v.as_str())
                    .unwrap_or("-");
                let verified = item
                    .get("cname_verified")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mark = if verified { "✓ YES" } else { "✗ NO" };
                println!("{:<24} {:<40} {:<40} {}", domain, source, target, mark);
            }
        } else {
            print_json(&res)?;
        }
        Ok(())
    }

    pub async fn get_ct_status(&self) -> anyhow::Result<()> {
        let res: r3v3rs3_api::ct::CtMonitorStatus = self.get_json("/api/certs/ct/status").await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn get_ct_config(&self) -> anyhow::Result<()> {
        let res: r3v3rs3_api::ct::CtMonitorConfig = self.get_json("/api/certs/ct/config").await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn set_ct_config(&self, args: SetCtConfigArgs<'_>) -> anyhow::Result<()> {
        let mut cur: r3v3rs3_api::ct::CtMonitorConfig =
            self.get_json("/api/certs/ct/config").await?;
        apply_ct_args(&mut cur, args);
        let body = r3v3rs3_api::ct::UpdateCtConfigRequest { config: cur };
        let res: r3v3rs3_api::ct::CtMonitorConfig =
            self.put_json("/api/certs/ct/config", &body).await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn check_ct_logs(&self, domain: Option<&str>) -> anyhow::Result<()> {
        let path = match domain {
            Some(d) => format!("/api/certs/ct/check?domain={d}"),
            None => "/api/certs/ct/check".to_string(),
        };
        let res = self.request(Method::POST, &path, None).await?;
        println!("Certificate Transparency check completed. New rogue certificates: {res}");
        Ok(())
    }

    pub async fn list_ct_entries(
        &self,
        domain: Option<&str>,
        rogue_only: bool,
        limit: Option<usize>,
    ) -> anyhow::Result<()> {
        let mut params = Vec::new();
        if let Some(d) = domain {
            params.push(format!("domain={d}"));
        }
        if rogue_only {
            params.push("rogue_only=true".to_string());
        }
        if let Some(l) = limit {
            params.push(format!("limit={l}"));
        }
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        };
        let res: Vec<r3v3rs3_api::ct::CtLogEntry> = self
            .get_json(&format!("/api/certs/ct/entries{query}"))
            .await?;
        println!("{}", serde_json::to_string_pretty(&res)?);
        Ok(())
    }

    pub async fn dismiss_ct_alert(&self, id: &str, status: Option<&str>) -> anyhow::Result<()> {
        let status = match status {
            Some(s) => match s.to_ascii_lowercase().as_str() {
                "investigating" => Some(r3v3rs3_api::ct::CtAlertStatus::Investigating),
                "dismissed" => Some(r3v3rs3_api::ct::CtAlertStatus::Dismissed),
                "confirmed_rogue" | "confirmed-rogue" | "rogue" => {
                    Some(r3v3rs3_api::ct::CtAlertStatus::ConfirmedRogue)
                }
                other => anyhow::bail!("unknown status: {other}"),
            },
            None => None,
        };
        let body = r3v3rs3_api::ct::DismissCtAlertRequest {
            id: id.to_string(),
            status,
        };
        let _res: bool = self.post_json("/api/certs/ct/dismiss", &body).await?;
        println!("Certificate Transparency alert {id} dismissed.");
        Ok(())
    }
}
