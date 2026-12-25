//! IP bans, the quarantine, the host firewall, GeoIP and the security header check.

use crate::admin::mcp::*;

/// The `{ "ip": "..." }` argument of the tools that address an IP address.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct IpParams {
    /// The IP address.
    pub ip: String,
}

/// The argument of `update_firewall`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SetFirewallParams {
    /// Whether r3v3rs3 keeps the host firewall table.
    pub enabled: Option<bool>,
    /// The extra ports the table opens, such as `udp/51820` or `tcp/8000-8010`; replaces the list.
    pub extra_ports: Option<Vec<String>>,
}

/// Reads the extra ports of `update_firewall`; an invalid port is refused before anything changes.
fn firewall_ports(
    ports: Option<Vec<String>>,
) -> Result<Option<Vec<r3v3rs3_api::firewall::HostPort>>, ErrorData> {
    ports
        .map(|ports| {
            ports
                .iter()
                .map(|port| port.trim().parse())
                .collect::<Result<_, _>>()
                .map_err(|err| ErrorData::invalid_params(format!("{err}"), None))
        })
        .transpose()
}

/// The arguments of `quarantine_ip`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct QuarantineIpParams {
    /// The client IP address to quarantine (IPv4 or IPv6).
    pub ip: String,
    /// Reason for quarantine.
    pub reason: Option<String>,
    /// Quarantine duration in seconds (default: 3600).
    pub duration_seconds: Option<u64>,
}

/// The arguments of `update_quarantine_config`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateQuarantineConfigParams {
    /// Whether auto-quarantine threat detection is enabled.
    pub enabled: Option<bool>,
    /// Max violations within window before ban.
    pub max_violations: Option<u32>,
    /// Sliding window duration in seconds.
    pub window_seconds: Option<u64>,
    /// Ban duration in seconds.
    pub ban_duration_seconds: Option<u64>,
    /// Status codes considered violations (e.g. [404, 403, 401]).
    pub block_status_codes: Option<Vec<u16>>,
    /// Scanner paths matched on whole path segments; each match is one violation
    /// (e.g. ["/.env", "/.git"]).
    pub scanner_patterns: Option<Vec<String>>,
    /// Addresses or CIDR networks that are never quarantined (e.g. ["198.51.100.0/24"]).
    /// Replaces the whole list; an empty list removes every entry.
    pub allowed_ips: Option<Vec<String>>,
}

/// The arguments of `update_geoip_config`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateGeoIpConfigParams {
    /// MaxMind account ID (optional).
    pub account_id: Option<String>,
    /// MaxMind license key for GeoLite2-Country downloads.
    pub license_key: Option<String>,
    /// Custom path to the GeoIP MMDB database file (optional).
    pub database: Option<String>,
    /// Whether automated background GeoIP MMDB updates are enabled.
    pub auto_update: Option<bool>,
    /// Automatic update interval in days (1 to 90).
    pub update_interval_days: Option<u32>,
}

fn apply_quarantine_overrides(
    config: &mut r3v3rs3_api::quarantine::AutoQuarantineConfig,
    params: UpdateQuarantineConfigParams,
) -> Result<(), r3v3rs3_api::error::Error> {
    if let Some(allowed_ips) = &params.allowed_ips {
        config.allowed_ips = r3v3rs3_api::cidr::parse_cidr_list(&allowed_ips.join(","))?;
    }
    apply_quarantine_limits(config, params);
    Ok(())
}

fn apply_quarantine_limits(
    config: &mut r3v3rs3_api::quarantine::AutoQuarantineConfig,
    params: UpdateQuarantineConfigParams,
) {
    if let Some(enabled) = params.enabled {
        config.enabled = enabled;
    }
    if let Some(max_violations) = params.max_violations {
        config.max_violations = max_violations;
    }
    if let Some(window_seconds) = params.window_seconds {
        config.window_seconds = window_seconds;
    }
    if let Some(ban_duration_seconds) = params.ban_duration_seconds {
        config.ban_duration_seconds = ban_duration_seconds;
    }
    if let Some(block_status_codes) = params.block_status_codes {
        config.block_status_codes = block_status_codes;
    }
    if let Some(scanner_patterns) = params.scanner_patterns {
        config.scanner_patterns = scanner_patterns;
    }
}

fn build_geoip_update_request(
    current: &r3v3rs3_api::geoip::GeoIpStatus,
    params: UpdateGeoIpConfigParams,
) -> r3v3rs3_api::geoip::UpdateGeoIpConfigRequest {
    r3v3rs3_api::geoip::UpdateGeoIpConfigRequest {
        account_id: params.account_id.or_else(|| current.account_id.clone()),
        license_key: params.license_key,
        database: params
            .database
            .map(std::path::PathBuf::from)
            .or_else(|| current.database_path.as_ref().map(std::path::PathBuf::from)),
        auto_update: params.auto_update.unwrap_or(current.auto_update),
        update_interval_days: params
            .update_interval_days
            .unwrap_or(current.update_interval_days),
    }
}

#[tool_router(router = security_router, vis = "pub(super)")]
impl McpServer {
    /// Banned client IP addresses.
    #[tool(
        description = "List the client addresses that the sign-in brute-force protection bans at the moment, with the failed sign-in count, the end time and the remaining seconds of each ban. These bans block sign-in to the panel, to the sites with Session authentication and at the OAuth token endpoint; in workers mode the list holds only the bans of the panel and the token endpoint. `list_quarantined_ips` lists the addresses blocked from all traffic. Takes no arguments. Read-only; admin accounts only."
    )]
    async fn list_banned_ips(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let banned = crate::admin::ban::list_banned_ips(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(banned.0)
    }

    /// Unban a client IP address.
    #[tool(
        description = "Lift the sign-in ban of one client address (`ip`, IPv4 or IPv6) and the blocks of its failed sign-ins, so it can sign in to the panel and to the sites with Session authentication again at once, also to an account that wrong passwords from many addresses closed. In workers mode it reaches only the panel. It does not release a quarantine; use `unquarantine_ip` for that. Needs a token with the edit scope and an admin account."
    )]
    async fn unban_ip(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IpParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = crate::admin::ban::unban_ip(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.ip.clone()),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "unbanned": params.ip }))
    }

    /// Quarantined client IP addresses.
    #[tool(
        description = "List the client addresses in quarantine at the moment, with the reason and the end time. A quarantined address gets no answer on any port. Addresses enter quarantine automatically (scanner paths, repeated error status codes) or through `quarantine_ip`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_quarantined_ips(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let quarantined = crate::admin::quarantine::list(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(quarantined.0)
    }

    /// Place a client IP into quarantine.
    #[tool(
        description = "Put one client address (`ip`) into quarantine at once, so it gets no answer on any port until the quarantine ends. `reason` is shown in the quarantine list, `duration_seconds` sets the length (default 3600). Never quarantine your own address: it also blocks the panel and this MCP endpoint. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn quarantine_ip(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<QuarantineIpParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let ip = params
            .ip
            .parse::<std::net::IpAddr>()
            .map_err(|e| ErrorData::invalid_params(format!("invalid IP address: {e}"), None))?;
        let request = r3v3rs3_api::quarantine::QuarantineIpRequest {
            ip,
            reason: params.reason,
            duration_seconds: params.duration_seconds,
        };
        let res = crate::admin::quarantine::add(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(res.0)
    }

    /// Release an IP address from quarantine.
    #[tool(
        description = "Release one client address (`ip`) from quarantine before its end time, so its traffic is served again. To keep it from returning to quarantine, add it to `allowed_ips` with `update_quarantine_config`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn unquarantine_ip(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IpParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = crate::admin::quarantine::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.ip.clone()),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "unquarantined": params.ip }))
    }

    /// Get auto-quarantine threat detection configuration.
    #[tool(
        description = "Show the rules of the automatic quarantine: whether it is on, how many violations within which window trigger it, the quarantine length, the status codes and scanner paths that count as violations, and the addresses that are never quarantined. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_quarantine_config(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let config = crate::admin::quarantine::get_config(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(config.0)
    }

    /// Update auto-quarantine threat detection configuration.
    #[tool(
        description = "Change the rules of the automatic quarantine and save them; they apply at once. Pass only the fields to change, every omitted field keeps its value. `allowed_ips` replaces the whole list of never-quarantined addresses and CIDR networks (an empty list removes all of them), so read the current list with `get_quarantine_config` first. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_quarantine_config(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateQuarantineConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let patch = crate::server::rpc::quarantine::PatchQuarantineConfig {
            patch: Box::new(move |config| apply_quarantine_overrides(config, params)),
        };
        self.state.call(&caller, patch).await.map_err(tool_error)?;
        json_result(json!({ "status": "updated" }))
    }

    /// The host firewall table that r3v3rs3 keeps.
    #[tool(
        description = "Show the host firewall table (nftables `inet r3v3rs3`) that r3v3rs3 keeps: whether it is enabled, the TCP and UDP ports it opens (`tcp/443`, `udp/49160-49240`), warnings about other firewalls of the host that can still drop these ports, and the error of the last update. Turn it on and set extra ports with `update_firewall`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_firewall_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let status = crate::admin::firewall::status(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// Turn the host firewall table on or off and set its extra ports.
    #[tool(
        description = "Turn the host firewall table (nftables `inet r3v3rs3`) on or off (`enabled`) and replace its extra ports (`extra_ports`, such as [\"udp/51820\", \"tcp/8443\"]; an empty list clears them). Omitted fields keep their value. The table always opens the SSH ports and the ports of r3v3rs3; check the result and the warnings with `get_firewall_status`. Needs a token with the edit scope and an admin account."
    )]
    async fn update_firewall(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SetFirewallParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let ports = firewall_ports(params.extra_ports)?;
        let enabled = params.enabled;
        let patch = crate::server::rpc::config::PatchFirewall {
            patch: Box::new(move |firewall| {
                if let Some(ports) = ports {
                    firewall.extra_ports = ports;
                }
                if let Some(enabled) = enabled {
                    firewall.enabled = enabled;
                }
                Ok(())
            }),
        };
        self.state.call(&caller, patch).await.map_err(tool_error)?;
        json_result(json!({ "status": "updated" }))
    }

    /// Get the current status and metadata of the loaded GeoIP database.
    #[tool(
        description = "Show the GeoIP country database that country rules and GeoIP steering use: whether one is loaded, its path, size and build date, the MaxMind account and whether a license key is set (the key itself is not shown), and the automatic update settings. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_geoip_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let status = crate::admin::geoip::status(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// Update GeoIP configuration and MaxMind license key.
    #[tool(
        description = "Change the GeoIP settings: MaxMind `account_id`, `license_key`, the `database` file path, `auto_update` and `update_interval_days` (1 to 90). Omitted fields keep their value; an empty `license_key` removes the stored key. It does not download a database; call `update_geoip_database` for that. Returns the new GeoIP status. Needs a token with the edit scope and an admin account."
    )]
    async fn update_geoip_config(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateGeoIpConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let current = crate::admin::geoip::status(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller.clone()),
        )
        .await
        .map_err(any_error)?;
        let req = build_geoip_update_request(&current.0, params);
        let updated = crate::admin::geoip::update_config(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(req),
        )
        .await
        .map_err(any_error)?;
        json_result(updated.0)
    }

    /// Download and hot-reload the latest GeoLite2-Country database from MaxMind.
    #[tool(
        description = "Download the newest GeoLite2-Country database from MaxMind now, verify it and load it without a restart. Needs a MaxMind license key (set it with `update_geoip_config`). Returns the new GeoIP status. Takes no arguments. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_geoip_database(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let status = crate::admin::geoip::update_database(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// Grade a set of response header rules.
    #[tool(
        description = "Grade the response header rules `request.rules` (the `header_rules` of a proxy) against the OWASP secure header recommendations: returns `score`, `grade`, one item per header and the matching profile. Read-only."
    )]
    async fn analyze_security_headers(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let body: r3v3rs3_api::security_headers::AnalyzeHeadersRequest = json_arg(params.request)?;
        let audit = crate::admin::security_headers::analyze_headers(
            axum::Extension(caller),
            axum::Json(body),
        )
        .await
        .map_err(any_error)?;
        json_result(audit.0)
    }
}
