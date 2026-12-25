//! The recorded requests, their replay and the open connections.

use crate::admin::mcp::*;

/// Arguments for listing active long-lived connections.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListActiveConnectionsParams {
    /// Optional proxy ID filter.
    pub proxy_id: Option<String>,
}

/// The filters of `get_traffic` and `get_traffic_geo`.
#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct TrafficQueryParams {
    /// Only entries of this proxy.
    pub resource_id: Option<String>,
    /// Only entries with this HTTP status.
    pub status: Option<u16>,
    /// Only entries whose host, path or client holds this text.
    pub search: Option<String>,
    /// The most entries to return.
    pub limit: Option<usize>,
    /// Only entries newer than this entry id.
    pub since_id: Option<u64>,
    /// Only entries from this ISO country code.
    pub country: Option<String>,
}

impl TrafficQueryParams {
    fn query(self) -> Result<r3v3rs3_api::traffic::AccessLogQuery, ErrorData> {
        let resource_id = self.resource_id.as_deref().map(parse_id).transpose()?;
        Ok(r3v3rs3_api::traffic::AccessLogQuery {
            resource_id,
            status: self.status,
            search: self.search,
            limit: self.limit,
            since_id: self.since_id,
            country: self.country,
        })
    }
}

/// The arguments of `get_traffic_entry`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TrafficEntryParams {
    /// The id of the access log entry.
    pub id: u64,
}

#[tool_router(router = traffic_router, vis = "pub(super)")]
impl McpServer {
    /// Get HTTP stream priority and adaptive concurrency statistics.
    #[tool(
        description = "Show the server-wide counters of the stream priority scheduler since the start: streams per RFC 9218 urgency class and how often adaptive backpressure throttled streams. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_traffic_priority_stats(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let _ = caller_of(&parts)?;
        json_result(r3v3rs3_api::priority::GLOBAL_STREAM_CONTROLLER.stats())
    }

    /// Read the HTTP access log.
    #[tool(
        description = "List recent HTTP access log entries, newest first. Optional filters: `resource_id` (a proxy id), `status`, `search` (a text in the host, path or client), `country` (ISO code), `since_id` and `limit`. An account with a proxy list sees only its proxies. Read-only."
    )]
    async fn get_traffic(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<TrafficQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let query = params.query()?;
        let entries =
            crate::admin::traffic::get(axum::Extension(caller), axum::extract::Query(query))
                .await
                .map_err(any_error)?;
        json_result(entries.0)
    }

    /// Read one access log entry.
    #[tool(
        description = "Show the access log entry `id` with its request and response headers and its request body. Only JSON and form bodies are stored, and secrets are hidden. Read-only."
    )]
    async fn get_traffic_entry(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<TrafficEntryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let entry = crate::admin::traffic::get_entry(
            axum::Extension(caller),
            axum::extract::Path(params.id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Count the access log by country.
    #[tool(
        description = "Count recent requests by client country. Takes the same filters as `get_traffic`. Read-only."
    )]
    async fn get_traffic_geo(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<TrafficQueryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let query = params.query()?;
        let geo = crate::admin::traffic::geo(axum::Extension(caller), axum::extract::Query(query))
            .await
            .map_err(any_error)?;
        json_result(geo.0)
    }

    /// Send a captured request again.
    #[tool(
        description = "Send an HTTP request and return the answer. `request` holds `method`, `url`, `headers` (a list of `name`/`value`), optional `body` and `timeout_ms`. To send an access log entry again, build `url` from its `host` and the path and query of its `uri`, with the scheme `http` when its `proto` is `http` and `https` otherwise. An HTTP/2 or HTTP/3 entry can have an empty `host`: its `uri` is then the full `url`. A redirect is not followed: the answer holds the `3xx` status and the `location` header. Private and loopback addresses are refused unless `allow_internal` is true. Needs a token with the edit scope and an admin account."
    )]
    async fn replay_traffic_request(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::traffic::RequestReplayRequest = json_arg(params.request)?;
        let answer = crate::admin::traffic::replay(axum::Extension(caller), axum::Json(request))
            .await
            .map_err(any_error)?;
        json_result(answer.0)
    }

    /// List active long-lived connections and streams.
    #[tool(
        description = "List the open long-lived connections with their connection id, protocol (`web_socket`, `tcp`, `sse` or `http_upgrade` for other HTTP upgrades and HTTP/2 CONNECT), client address, proxy id and name, upstream address, start time and uptime, bytes sent and received and current rate in bytes per second. `proxy_id` limits the list to one proxy. An account with a proxy list sees only the connections of its proxies. Read-only; any account can call it."
    )]
    async fn list_traffic_connections(
        &self,
        Parameters(params): Parameters<ListActiveConnectionsParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let proxy_id = params
            .proxy_id
            .as_deref()
            .map(|s| s.parse::<ShortId>())
            .transpose()
            .map_err(|e| ErrorData::invalid_params(format!("invalid proxy_id: {e}"), None))?;
        let conns = crate::proxy::connection_tracker::list(proxy_id.as_ref());
        let filtered: Vec<_> = conns
            .into_iter()
            .filter(|c| match c.proxy_id {
                Some(id) => caller.can_see(id),
                None => caller.proxies.is_none(),
            })
            .collect();
        json_result(filtered)
    }

    /// Terminate an active connection or stream by its unique ID.
    #[tool(
        description = "Close one open long-lived connection now by its connection `id` from `list_traffic_connections`. The client may reconnect. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn terminate_traffic_connection(
        &self,
        Parameters(params): Parameters<IdParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Edit).map_err(tool_error)?;
        let conn_id = params
            .id
            .parse::<ShortId>()
            .map_err(|e| ErrorData::invalid_params(format!("invalid connection id: {e}"), None))?;
        crate::proxy::connection_tracker::terminate(conn_id).map_err(tool_error)?;
        let record = AuditRecord::new(AuditAction::TerminateTrafficConnection)
            .summary(format!("Terminated active connection {} via MCP", conn_id));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(serde_json::json!({
            "status": "terminated",
            "id": conn_id.to_string(),
        }))
    }
}
