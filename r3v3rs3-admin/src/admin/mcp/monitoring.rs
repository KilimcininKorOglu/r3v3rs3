//! Metrics, logs, the dashboard, anomalies and the alerts of the nodes.

use crate::admin::mcp::*;

/// The arguments of `get_logs`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct LogsParams {
    /// `server`, or a port or proxy id.
    pub id: String,
    /// The oldest row, as Unix seconds.
    pub since: Option<i64>,
    /// The newest row, as Unix seconds.
    pub until: Option<i64>,
    /// The most rows: 100 by default, at most 500.
    pub limit: Option<u32>,
}

/// The arguments of `update_node_alerts`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateNodeAlertsParams {
    /// Whether node resource threshold alerts are enabled.
    pub enabled: bool,
    /// Low free disk space percentage threshold (e.g. 10 for <= 10% free space).
    pub min_free_disk_percent: Option<u8>,
    /// Bandwidth spike threshold in bytes per second (e.g. 104857600 for 100 MB/s).
    pub bandwidth_spike_bytes_per_sec: Option<u64>,
    /// Maximum open file descriptor ratio percentage threshold (e.g. 80 for >= 80% limit).
    pub max_fd_ratio_percent: Option<u8>,
    /// Maximum TCP TIME_WAIT socket count threshold (e.g. 10000).
    pub max_time_wait_sockets: Option<u32>,
}

#[tool_router(router = monitoring_router, vis = "pub(super)")]
impl McpServer {
    /// Process and system performance metrics.
    #[tool(
        description = "Show the current resource use of the server process and host: open file descriptors against their limit, memory use and the event loop lag of the runtime. Use it to check whether the server is overloaded. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_system_metrics(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let _caller = caller_of(&parts)?;
        let metrics = crate::system_metrics::collect_system_metrics();
        json_result(metrics)
    }

    /// Real-time system anomaly detection.
    #[tool(
        description = "Show the active and recent anomalies of the background monitor (high p99 latency, high 5xx error rate, request rate spike, event loop lag), the current requests per second and event loop lag, and the alert thresholds it compares against. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_system_anomalies(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let snapshot = crate::admin::anomaly::get_snapshot(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(snapshot.0)
    }

    /// Read the Prometheus metrics.
    #[tool(
        description = "Return the metrics of the /api/metrics endpoint in the Prometheus text format: request, byte, status, latency and TLS handshake counters, limited to the proxies the account sees. Read-only."
    )]
    async fn get_metrics(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let response =
            crate::admin::metrics::metrics(axum::http::HeaderMap::new(), axum::Extension(caller))
                .await
                .map_err(any_error)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            response_text(response).await?,
        )]))
    }

    /// Read the Grafana dashboard.
    #[tool(
        description = "Return the Grafana dashboard JSON for the Prometheus metrics of this server, ready to import. Read-only."
    )]
    async fn get_grafana_dashboard(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let response = crate::admin::metrics::grafana_dashboard(axum::Extension(caller))
            .await
            .map_err(any_error)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            response_text(response).await?,
        )]))
    }

    /// Read a system log.
    #[tool(
        description = "Read the log rows of `id`: `server` for the server log, or a port or proxy id. Optional `since` and `until` (Unix seconds) and `limit` (100 by default, at most 500). Read-only; a proxy outside the account's proxy list is not found."
    )]
    async fn get_logs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<LogsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let query = serde_json::json!({
            "since": params.since, "until": params.until, "limit": params.limit,
        });
        let query: r3v3rs3_api::log::LogQuery = serde_json::from_value(query)
            .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?;
        let rows = crate::admin::logs::get(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.id),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(rows.0)
    }

    /// Read the dashboard summary.
    #[tool(
        description = "Show the dashboard summary: port and proxy counts by state, certificates that expire soon and, with the platform on, the app counts. Read-only."
    )]
    async fn get_dashboard(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let summary = crate::admin::dashboard::get(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(summary.0)
    }

    /// Read the anomaly alert rules.
    #[tool(
        description = "Show the anomaly alert rules: `enabled` and the thresholds `max_p99_latency_ms`, `max_5xx_percent`, `max_request_rate_rps` and `max_event_loop_lag_ms`. Read-only."
    )]
    async fn get_anomaly_rules(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let rules = crate::admin::anomaly::get_rules(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(rules.0)
    }

    /// Replace the anomaly alert rules.
    #[tool(
        description = "Replace the anomaly alert rules with `request` (the fields that `get_anomaly_rules` returns; a missing threshold turns that alert off). Needs a token with the edit scope and an account that may edit."
    )]
    async fn update_anomaly_rules(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let rules: r3v3rs3_api::anomaly::AnomalyAlertRules = json_arg(params.request)?;
        let stored = crate::admin::anomaly::update_rules(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(rules),
        )
        .await
        .map_err(any_error)?;
        json_result(stored.0)
    }

    /// Dismiss the current anomaly alerts.
    #[tool(
        description = "Dismiss every current anomaly alert. New anomalies raise new alerts. Needs a token with the edit scope and an account that may edit."
    )]
    async fn dismiss_anomalies(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        crate::admin::anomaly::dismiss(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "dismissed": true }))
    }

    /// Read the host node resource threshold alert rules.
    #[tool(
        description = "Show the host resource alert rules: whether they are on, and the thresholds for low free disk space (percent), bandwidth spikes (bytes per second), open file descriptors (percent of the limit) and TCP TIME_WAIT sockets. A crossed threshold sends a `system.*` notification. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn get_node_alerts(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let rules = platform.node_alert_rules().await.map_err(any_error)?;
        json_result(rules)
    }

    /// Update the host node resource threshold alert rules.
    #[tool(
        description = "Replace all host resource alert rules. `enabled` is required; each threshold you omit is cleared, which turns that alert off, so pass every threshold you want to keep (read them with `get_node_alerts`). Returns the stored rules. Needs a token with the edit scope and an admin account."
    )]
    async fn update_node_alerts(
        &self,
        Parameters(params): Parameters<UpdateNodeAlertsParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let rules = r3v3rs3_api::platform::NodeAlertRules {
            enabled: params.enabled,
            min_free_disk_percent: params.min_free_disk_percent,
            bandwidth_spike_bytes_per_sec: params.bandwidth_spike_bytes_per_sec,
            max_fd_ratio_percent: params.max_fd_ratio_percent,
            max_time_wait_sockets: params.max_time_wait_sockets,
        };
        rules.validate().map_err(any_error)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        platform
            .update_node_alert_rules(rules)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdateNodeAlerts).summary(format!(
            "Updated node alert rules via MCP (enabled: {})",
            rules.enabled
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(rules)
    }
}
