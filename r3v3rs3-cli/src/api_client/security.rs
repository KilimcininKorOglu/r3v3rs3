//! IP bans, the quarantine, GeoIP, the host firewall and security headers.

use super::*;

/// The flags of `security set-quarantine-config`. A list flag holds comma-separated items.
#[derive(Default)]
pub struct SetQuarantineConfigArgs {
    pub enabled: Option<bool>,
    pub max_violations: Option<u32>,
    pub window_seconds: Option<u64>,
    pub ban_duration_seconds: Option<u64>,
    pub block_status_codes: Option<String>,
    pub scanner_patterns: Option<String>,
    pub allowed_ips: Option<String>,
}

pub(super) fn apply_quarantine_args(
    config: &mut r3v3rs3_api::quarantine::AutoQuarantineConfig,
    args: SetQuarantineConfigArgs,
) -> anyhow::Result<()> {
    if let Some(en) = args.enabled {
        config.enabled = en;
    }
    if let Some(mv) = args.max_violations {
        config.max_violations = mv;
    }
    if let Some(ws) = args.window_seconds {
        config.window_seconds = ws;
    }
    if let Some(bd) = args.ban_duration_seconds {
        config.ban_duration_seconds = bd;
    }
    apply_quarantine_lists(config, args)
}

fn apply_quarantine_lists(
    config: &mut r3v3rs3_api::quarantine::AutoQuarantineConfig,
    args: SetQuarantineConfigArgs,
) -> anyhow::Result<()> {
    if let Some(codes) = args.block_status_codes {
        config.block_status_codes = comma_list(&codes)
            .iter()
            .map(|code| code.parse::<u16>())
            .collect::<Result<_, _>>()
            .context("block-status-codes takes numbers such as 404,403")?;
    }
    if let Some(patterns) = args.scanner_patterns {
        config.scanner_patterns = comma_list(&patterns);
    }
    if let Some(allowed) = args.allowed_ips {
        config.allowed_ips = r3v3rs3_api::cidr::parse_cidr_list(&allowed)?;
    }
    Ok(())
}

impl ApiClient {
    pub async fn list_banned_ips(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::auth::BannedIpEntry> =
            self.get_json("/api/banned-ips").await?;
        println!(
            "{:<20} {:<10} {:<20} REMAINING",
            "IP ADDRESS", "FAILURES", "BANNED UNTIL"
        );
        println!("{:-<20} {:-<10} {:-<20} {:-<10}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<20} {:<10} {:<20} {}s",
                item.ip, item.failures, item.banned_until, item.remaining_seconds
            );
        }
        Ok(())
    }

    pub async fn unban_ip(&self, ip: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/banned-ips/{ip}"), None)
            .await?;
        println!("ip/{ip} unbanned");
        Ok(())
    }

    pub async fn list_quarantined_ips(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::quarantine::QuarantinedIpEntry> =
            self.get_json("/api/security/quarantine").await?;
        println!(
            "{:<18} {:<32} {:<12} {:<10}",
            "IP ADDRESS", "REASON", "VIOLATIONS", "REMAINING"
        );
        println!("{:-<18} {:-<32} {:-<12} {:-<10}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<18} {:<32} {:<12} {}s",
                item.ip, item.reason, item.violations, item.remaining_seconds
            );
        }
        Ok(())
    }

    pub async fn quarantine_ip(
        &self,
        ip: &str,
        reason: Option<&str>,
        duration_seconds: Option<u64>,
    ) -> anyhow::Result<()> {
        let payload = r3v3rs3_api::quarantine::QuarantineIpRequest {
            ip: ip
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid IP address: {e}"))?,
            reason: reason.map(str::to_string),
            duration_seconds,
        };
        let res = self
            .request(
                Method::POST,
                "/api/security/quarantine",
                Some(&serde_json::to_value(&payload)?),
            )
            .await?;
        println!("ip/{ip} quarantined successfully");
        print_json(&res)?;
        Ok(())
    }

    pub async fn unquarantine_ip(&self, ip: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/security/quarantine/{ip}"),
            None,
        )
        .await?;
        println!("ip/{ip} released from quarantine");
        Ok(())
    }

    pub async fn get_quarantine_config(&self) -> anyhow::Result<()> {
        let config: r3v3rs3_api::quarantine::AutoQuarantineConfig =
            self.get_json("/api/security/quarantine/config").await?;
        print_json(&serde_json::to_value(&config)?)?;
        Ok(())
    }

    pub async fn set_quarantine_config(&self, args: SetQuarantineConfigArgs) -> anyhow::Result<()> {
        let mut config: r3v3rs3_api::quarantine::AutoQuarantineConfig =
            self.get_json("/api/security/quarantine/config").await?;
        apply_quarantine_args(&mut config, args)?;
        self.request(
            Method::PUT,
            "/api/security/quarantine/config",
            Some(&serde_json::to_value(&config)?),
        )
        .await?;
        println!("auto-quarantine configuration updated");
        Ok(())
    }

    pub async fn get_geoip_status(&self) -> anyhow::Result<()> {
        let status: r3v3rs3_api::geoip::GeoIpStatus =
            self.get_json("/api/security/geoip/status").await?;
        let size = status
            .file_size_bytes
            .map(|b| format!("{:.2} MB", b as f64 / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "-".to_string());
        let build = status
            .build_epoch
            .map(|e| e.to_string())
            .unwrap_or_else(|| "-".to_string());

        println!(
            "{:<22} {:<10}",
            "GeoIP Status:",
            if status.loaded {
                "Loaded"
            } else {
                "Not Loaded"
            }
        );
        println!(
            "{:<22} {}",
            "Database Path:",
            status.database_path.as_deref().unwrap_or("-")
        );
        println!("{:<22} {}", "Database Size:", size);
        println!("{:<22} {}", "Build Epoch:", build);
        println!(
            "{:<22} {}",
            "Auto Update:",
            if status.auto_update {
                "Enabled"
            } else {
                "Disabled"
            }
        );
        println!(
            "{:<22} {} days",
            "Update Interval:", status.update_interval_days
        );
        println!(
            "{:<22} {}",
            "License Key:",
            if status.license_key_configured {
                "Configured"
            } else {
                "Not Configured"
            }
        );
        println!(
            "{:<22} {}",
            "Account ID:",
            status.account_id.as_deref().unwrap_or("-")
        );
        Ok(())
    }

    pub async fn update_geoip_database(&self) -> anyhow::Result<()> {
        println!("Downloading and updating GeoIP database from MaxMind...");
        let res = self
            .request(Method::POST, "/api/security/geoip/update", None)
            .await?;
        println!("GeoIP database downloaded and hot-reloaded successfully.");
        print_json(&res)?;
        Ok(())
    }

    pub async fn set_geoip_config(
        &self,
        account_id: Option<String>,
        license_key: Option<String>,
        database: Option<String>,
        auto_update: Option<bool>,
        interval_days: Option<u32>,
    ) -> anyhow::Result<()> {
        let current: r3v3rs3_api::geoip::GeoIpStatus =
            self.get_json("/api/security/geoip/status").await?;

        let payload = r3v3rs3_api::geoip::UpdateGeoIpConfigRequest {
            account_id: account_id.or_else(|| current.account_id.clone()),
            license_key,
            database: database
                .or(current.database_path)
                .map(std::path::PathBuf::from),
            auto_update: auto_update.unwrap_or(current.auto_update),
            update_interval_days: interval_days.unwrap_or(current.update_interval_days),
        };

        let res = self
            .request(
                Method::PUT,
                "/api/security/geoip/config",
                Some(&serde_json::to_value(&payload)?),
            )
            .await?;
        println!("GeoIP configuration updated successfully.");
        print_json(&res)?;
        Ok(())
    }

    pub async fn get_firewall_status(&self) -> anyhow::Result<()> {
        let status: r3v3rs3_api::firewall::FirewallStatus = self.get_json("/api/firewall").await?;
        let ports: Vec<String> = status.ports.iter().map(ToString::to_string).collect();
        println!("{:<10} {}", "Enabled:", status.enabled);
        println!("{:<10} {}", "Ports:", ports.join(", "));
        for warning in &status.warnings {
            println!("{:<10} {warning}", "Warning:");
        }
        if let Some(error) = &status.error {
            println!("{:<10} {error}", "Error:");
        }
        Ok(())
    }

    /// Changes `[firewall]` and keeps every other setting as the server returns it.
    pub async fn set_firewall(
        &self,
        enabled: Option<bool>,
        extra_ports: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut config: r3v3rs3_api::app::AppConfig = self.get_json("/api/config").await?;
        if let Some(enabled) = enabled {
            config.firewall.enabled = enabled;
        }
        if let Some(text) = extra_ports {
            config.firewall.extra_ports = text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::parse)
                .collect::<Result<_, _>>()?;
        }
        self.request(
            Method::PUT,
            "/api/config",
            Some(&serde_json::to_value(&config)?),
        )
        .await?;
        println!("Firewall settings updated.");
        self.get_firewall_status().await
    }

    pub async fn list_security_profiles(&self) -> anyhow::Result<()> {
        let list: Vec<r3v3rs3_api::security_headers::SecurityProfileInfo> =
            self.get_json("/api/security/headers/profiles").await?;
        println!("{:<16} {:<24} DESCRIPTION", "ID", "TITLE");
        println!("{}", "-".repeat(80));
        for item in &list {
            println!(
                "{:<16} {:<24} {}",
                item.id.title(),
                item.title,
                item.description
            );
        }
        Ok(())
    }

    pub async fn audit_proxy_security_headers(&self, id: &str) -> anyhow::Result<()> {
        let audit: r3v3rs3_api::security_headers::SecurityHeadersAudit = self
            .get_json(&format!("/api/proxies/{id}/security-headers"))
            .await?;

        let grade_colored = match audit.grade {
            r3v3rs3_api::security_headers::SecurityGrade::APlus
            | r3v3rs3_api::security_headers::SecurityGrade::A => {
                format!("\x1b[32m{}\x1b[0m", audit.grade.as_str())
            }
            r3v3rs3_api::security_headers::SecurityGrade::B => "\x1b[33mB\x1b[0m".to_string(),
            r3v3rs3_api::security_headers::SecurityGrade::C
            | r3v3rs3_api::security_headers::SecurityGrade::D => {
                format!("\x1b[33m{}\x1b[0m", audit.grade.as_str())
            }
            _ => "\x1b[31mF\x1b[0m".to_string(),
        };

        let detected = audit
            .detected_profile
            .map(|p| p.title())
            .unwrap_or("Custom");
        println!("Proxy Security Audit: {}", id);
        println!(
            "Score: {}/100 | Grade: {} | Matching Profile: {}",
            audit.score, grade_colored, detected
        );
        println!("{}", "-".repeat(85));
        println!(
            "{:<28} {:<12} {:<6} RISK / CURRENT VALUE",
            "HEADER", "STATUS", "PTS"
        );
        println!("{}", "-".repeat(85));

        for item in &audit.items {
            print_security_audit_item(item);
        }
        Ok(())
    }

    pub async fn apply_proxy_security_profile(
        &self,
        id: &str,
        profile_raw: &str,
    ) -> anyhow::Result<()> {
        let profile = match profile_raw.to_ascii_lowercase().as_str() {
            "strict" => r3v3rs3_api::security_headers::SecurityProfile::Strict,
            "balanced" => r3v3rs3_api::security_headers::SecurityProfile::Balanced,
            "api-only" | "api_only" | "api" => {
                r3v3rs3_api::security_headers::SecurityProfile::ApiOnly
            }
            "spa" | "spa-frontend" | "spa_frontend" => {
                r3v3rs3_api::security_headers::SecurityProfile::SpaFrontend
            }
            other => anyhow::bail!(
                "unknown profile: {other}. Expected strict, balanced, api-only, or spa"
            ),
        };

        let req = r3v3rs3_api::security_headers::ApplySecurityProfileRequest { profile };
        let res: r3v3rs3_api::security_headers::SecurityHeadersAudit = self
            .post_json(
                &format!("/api/proxies/{id}/security-headers/apply-profile"),
                &req,
            )
            .await?;

        println!(
            "\x1b[32mSuccessfully applied security profile '{}' to proxy {}.\x1b[0m",
            profile.title(),
            id
        );
        println!(
            "New Score: {}/100 (Grade: {})",
            res.score,
            res.grade.as_str()
        );
        Ok(())
    }
}

fn print_security_audit_item(item: &r3v3rs3_api::security_headers::HeaderAuditItem) {
    let status_tag = match item.status {
        r3v3rs3_api::security_headers::HeaderAuditStatus::Present => "\x1b[32m[SECURED]\x1b[0m",
        r3v3rs3_api::security_headers::HeaderAuditStatus::Weak => "\x1b[33m[ WEAK  ]\x1b[0m",
        r3v3rs3_api::security_headers::HeaderAuditStatus::Missing => "\x1b[31m[MISSING]\x1b[0m",
    };

    println!(
        "{:<28} {:<21} {:<6} {}",
        item.header_name, status_tag, item.earned_score, item.risk
    );
}
