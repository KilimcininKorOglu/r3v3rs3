//! The platform status, the prune policy, node alerts, server upgrades and the configuration.

use super::*;

#[derive(Default)]
pub struct SetPrunePolicyArgs {
    pub enabled: Option<bool>,
    pub interval: Option<String>,
    pub disk_pressure: Option<u8>,
    pub prune_images: Option<bool>,
    pub prune_volumes: Option<bool>,
    pub prune_build_cache: Option<bool>,
    pub prune_containers: Option<bool>,
    pub prune_logs: Option<bool>,
    pub log_threshold_mb: Option<u64>,
    pub log_max_size: Option<String>,
    pub log_max_file: Option<u32>,
    pub keep_cache_mb: Option<u64>,
    pub kept_builds: Option<u32>,
    pub dangling_layers_only: Option<bool>,
}

fn apply_prune_args(cur: &mut r3v3rs3_api::platform::PrunePolicy, args: &SetPrunePolicyArgs) {
    if let Some(en) = args.enabled {
        cur.enabled = en;
    }
    if let Some(ref intv) = args.interval {
        cur.interval = intv.clone();
    }
    if let Some(dp) = args.disk_pressure {
        cur.disk_pressure_threshold = Some(dp);
    }
    apply_prune_flags(cur, args);
    apply_prune_limits(cur, args);
}

fn apply_prune_flags(cur: &mut r3v3rs3_api::platform::PrunePolicy, args: &SetPrunePolicyArgs) {
    if let Some(pi) = args.prune_images {
        cur.prune_images = pi;
    }
    if let Some(pv) = args.prune_volumes {
        cur.prune_volumes = pv;
    }
    if let Some(pb) = args.prune_build_cache {
        cur.prune_build_cache = pb;
    }
    if let Some(pc) = args.prune_containers {
        cur.prune_containers = pc;
    }
    if let Some(pl) = args.prune_logs {
        cur.prune_logs = pl;
    }
}

fn apply_log_rotation(cur: &mut r3v3rs3_api::platform::PrunePolicy, args: &SetPrunePolicyArgs) {
    if let Some(size) = &args.log_max_size {
        cur.container_log_max_size = Some(size.clone());
    }
    if let Some(files) = args.log_max_file {
        cur.container_log_max_file = Some(files.to_string());
    }
}

fn apply_prune_limits(cur: &mut r3v3rs3_api::platform::PrunePolicy, args: &SetPrunePolicyArgs) {
    if let Some(lt) = args.log_threshold_mb {
        cur.log_vacuum_threshold_mb = Some(lt);
    }
    apply_log_rotation(cur, args);
    if let Some(kc) = args.keep_cache_mb {
        cur.build_cache_keep_storage_mb = Some(kc);
    }
    if let Some(kb) = args.kept_builds {
        cur.kept_builds_count = Some(kb);
    }
    if let Some(dl) = args.dangling_layers_only {
        cur.dangling_layers_only = dl;
    }
}

impl ApiClient {
    pub async fn platform_status(&self) -> anyhow::Result<()> {
        let app = self.request(Method::GET, "/api/app_info", None).await?;
        let workers = self.request(Method::GET, "/api/workers", None).await?;
        print_json(&serde_json::json!({ "app": app, "workers": workers }))
    }

    pub async fn platform_metrics(&self) -> anyhow::Result<()> {
        let res = self.request(Method::GET, "/api/metrics", None).await?;
        print_json(&res)
    }

    pub async fn upgrade_server(&self) -> anyhow::Result<()> {
        let res = self.request(Method::POST, "/api/upgrade", None).await?;
        println!("the new version is installed and starts now");
        print_json(&res)
    }

    pub async fn get_server_upgrade_status(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, "/api/upgrade/status", None)
            .await?;
        println!("server upgrade status: {}", res);
        Ok(())
    }

    pub async fn platform_prune(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, "/api/platform/prune/run", None)
            .await?;
        println!("platform disk hygiene prune completed");
        print_json(&res)
    }

    pub async fn get_prune_policy(&self) -> anyhow::Result<()> {
        let res: r3v3rs3_api::platform::PrunePolicy = self.get_json("/api/platform/prune").await?;
        print_json(&serde_json::to_value(&res)?)
    }

    pub async fn set_prune_policy(&self, args: &SetPrunePolicyArgs) -> anyhow::Result<()> {
        let mut cur: r3v3rs3_api::platform::PrunePolicy =
            self.get_json("/api/platform/prune").await?;
        apply_prune_args(&mut cur, args);
        let res = self
            .request(
                Method::PUT,
                "/api/platform/prune",
                Some(&serde_json::to_value(&cur)?),
            )
            .await?;
        println!("Platform prune policy updated successfully.");
        print_json(&res)
    }

    pub async fn vacuum_platform_logs(&self, threshold_mb: Option<u64>) -> anyhow::Result<()> {
        let url = match threshold_mb {
            Some(mb) => format!("/api/platform/logs/vacuum?threshold_mb={mb}"),
            None => "/api/platform/logs/vacuum".to_string(),
        };
        let res = self.request(Method::POST, &url, None).await?;
        println!("platform container logs vacuum completed");
        print_json(&res)
    }

    pub async fn rotate_platform_key(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, "/api/platform/key/rotate", None)
            .await?;
        println!("Platform encryption key rotated successfully.");
        print_json(&res)
    }

    pub async fn get_node_alerts(&self) -> anyhow::Result<()> {
        let res: r3v3rs3_api::platform::NodeAlertRules =
            self.get_json("/api/platform/node_alerts").await?;
        let text = serde_json::to_string_pretty(&res)?;
        println!("{text}");
        Ok(())
    }

    pub async fn set_node_alerts(
        &self,
        enabled: bool,
        min_disk_percent: Option<u8>,
        bandwidth_spike: Option<u64>,
        max_fd_percent: Option<u8>,
        max_time_wait: Option<u32>,
    ) -> anyhow::Result<()> {
        let rules = r3v3rs3_api::platform::NodeAlertRules {
            enabled,
            min_free_disk_percent: min_disk_percent,
            bandwidth_spike_bytes_per_sec: bandwidth_spike,
            max_fd_ratio_percent: max_fd_percent,
            max_time_wait_sockets: max_time_wait,
        };
        let res: r3v3rs3_api::platform::NodeAlertRules =
            self.put_json("/api/platform/node_alerts", &rules).await?;
        println!(
            "Node threshold alert rules updated successfully (enabled: {}).",
            res.enabled
        );
        Ok(())
    }

    pub async fn get_config(&self) -> anyhow::Result<()> {
        let res = self.request(Method::GET, "/api/config", None).await?;
        print_json(&res)
    }

    pub async fn update_config(&self, payload: &str) -> anyhow::Result<()> {
        let config = load_payload(payload)?;
        self.request(Method::PUT, "/api/config", Some(&config))
            .await?;
        println!("settings saved");
        Ok(())
    }

    pub async fn export_config_backup(&self, output: Option<&str>) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, "/api/config/backup", None)
            .await?;
        let json_text = serde_json::to_string_pretty(&res)?;
        if let Some(path) = output {
            std::fs::write(path, &json_text)
                .with_context(|| format!("failed to write backup to {path}"))?;
            println!("Configuration backup saved to {path}");
        } else {
            println!("{json_text}");
        }
        Ok(())
    }

    pub async fn test_notification(&self) -> anyhow::Result<()> {
        self.request(Method::POST, "/api/config/notifications/test", None)
            .await?;
        println!("test notification delivered");
        Ok(())
    }

    pub async fn restore_config_backup(&self, file: &str) -> anyhow::Result<()> {
        let content = if file == "-" {
            let mut buf = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
                .context("failed to read backup from stdin")?;
            buf
        } else {
            std::fs::read_to_string(file)
                .with_context(|| format!("failed to read backup file: {file}"))?
        };
        let body: Value = serde_json::from_str(&content).context("failed to parse backup JSON")?;
        self.request(Method::POST, "/api/config/restore", Some(&body))
            .await?;
        println!("Configuration successfully restored.");
        Ok(())
    }
}
