//! The server itself: version, upgrade, settings, audit log, MCP sessions and cleanup.

use crate::admin::mcp::*;
use crate::server::rpc::auth::GetAuditLog;
use crate::server::rpc::config::GetConfig;
use crate::server::rpc::workers::GetWorkers;

/// Arguments for querying the audit log.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AuditLogParams {
    /// Maximum number of audit log entries to return (default: 50).
    pub limit: Option<u32>,
}

/// The argument of `restore_config`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RestoreConfigParams {
    /// The backup object, as `backup_config` returns it.
    pub backup: serde_json::Map<String, serde_json::Value>,
}

/// The arguments of `vacuum_platform_logs`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct VacuumLogsParams {
    /// Optional size threshold in megabytes. Only the containers whose log files exceed this
    /// size lose their rotated files.
    pub threshold_mb: Option<u64>,
}

/// The arguments of `update_prune_policy`. An omitted field keeps its stored value.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdatePrunePolicyParams {
    /// Whether the automatic prune runs.
    pub enabled: Option<bool>,
    /// The time between automatic prune runs, in hours or days, for example "24h", "7d" or "7days".
    pub interval: Option<String>,
    /// The disk usage percentage (10 to 99) at which an emergency prune runs at once.
    pub disk_pressure_threshold: Option<u8>,
    /// Whether to delete unused images.
    pub prune_images: Option<bool>,
    /// Whether to delete unused volumes. This deletes their data for good.
    pub prune_volumes: Option<bool>,
    /// Whether to delete the build cache.
    pub prune_build_cache: Option<bool>,
    /// Whether to delete stopped containers.
    pub prune_containers: Option<bool>,
    /// Whether to delete the rotated container log files during a prune.
    pub prune_logs: Option<bool>,
    /// Delete only the rotated files of the container logs larger than this many MB.
    pub log_vacuum_threshold_mb: Option<u64>,
    /// The largest log file of a newly deployed container: a number with an optional unit k, m or g, such as `50m`.
    pub container_log_max_size: Option<String>,
    /// The number of log files kept for a newly deployed container.
    pub container_log_max_file: Option<u32>,
    /// The MB of build cache to keep; older cache goes first.
    pub build_cache_keep_storage_mb: Option<u64>,
    /// The number of newest build images kept per app for rollbacks (default 5).
    pub kept_builds_count: Option<u32>,
    /// Delete only dangling images and layers (true) or every unused image (false).
    pub dangling_layers_only: Option<bool>,
}

fn apply_prune_policy_overrides(
    policy: &mut r3v3rs3_api::platform::PrunePolicy,
    params: &UpdatePrunePolicyParams,
) {
    if let Some(en) = params.enabled {
        policy.enabled = en;
    }
    if let Some(ref iv) = params.interval {
        policy.interval = iv.clone();
    }
    if let Some(dp) = params.disk_pressure_threshold {
        policy.disk_pressure_threshold = Some(dp);
    }
    apply_prune_flags(policy, params);
    apply_log_rotation(policy, params);
}

fn apply_log_rotation(
    policy: &mut r3v3rs3_api::platform::PrunePolicy,
    params: &UpdatePrunePolicyParams,
) {
    if let Some(size) = &params.container_log_max_size {
        policy.container_log_max_size = Some(size.clone());
    }
    if let Some(files) = params.container_log_max_file {
        policy.container_log_max_file = Some(files.to_string());
    }
}

fn apply_prune_flags(
    policy: &mut r3v3rs3_api::platform::PrunePolicy,
    params: &UpdatePrunePolicyParams,
) {
    if let Some(img) = params.prune_images {
        policy.prune_images = img;
    }
    if let Some(vol) = params.prune_volumes {
        policy.prune_volumes = vol;
    }
    if let Some(bc) = params.prune_build_cache {
        policy.prune_build_cache = bc;
    }
    if let Some(cnt) = params.prune_containers {
        policy.prune_containers = cnt;
    }
    if let Some(logs) = params.prune_logs {
        policy.prune_logs = logs;
    }
    apply_prune_retention(policy, params);
}

fn apply_prune_retention(
    policy: &mut r3v3rs3_api::platform::PrunePolicy,
    params: &UpdatePrunePolicyParams,
) {
    if let Some(th) = params.log_vacuum_threshold_mb {
        policy.log_vacuum_threshold_mb = Some(th);
    }
    if let Some(mb) = params.build_cache_keep_storage_mb {
        policy.build_cache_keep_storage_mb = Some(mb);
    }
    if let Some(kb) = params.kept_builds_count {
        policy.kept_builds_count = Some(kb);
    }
    if let Some(dangling) = params.dangling_layers_only {
        policy.dangling_layers_only = dangling;
    }
}

#[tool_router(router = server_router, vis = "pub(super)")]
impl McpServer {
    /// The version, the target and the state of the server.
    #[tool(
        description = "Show the release version and the build target of this r3v3rs3 server, and the state of the worker processes that serve the ports (in `workers = off` mode the master serves them itself). Use it first to check which server and version you talk to. Takes no arguments. Read-only; any account can call it."
    )]
    async fn server_status(
        &self,
        Extension(parts): Extension<Parts>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let _ = ctx;
        let caller = caller_of(&parts)?;
        let app_info = json!({
            "version": self.state.data.lock().await.app_info.version,
            "target": self.state.data.lock().await.app_info.target,
        });
        let workers: r3v3rs3_api::app::WorkerStatusReport = *self
            .state
            .call(&caller, GetWorkers)
            .await
            .map_err(tool_error)?;
        json_result(json!({
            "app": app_info,
            "workers": workers,
        }))
    }

    /// Get the current status and step of the server self-upgrade.
    #[tool(
        description = "Show the stage of the server self-upgrade that runs at the moment: `checking_release`, `downloading`, `installing`, `handing_over` or `done`; `null` when no upgrade runs, also after the new version started. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_upgrade_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let status = crate::admin::upgrade::status(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// Run server self-upgrade to the latest release.
    #[tool(
        description = "Upgrade this server to the newest GitHub release: download and install the binary, start the new version and hand the listening sockets over to it, so open connections are not dropped. With `worker_mode` `workers` the server finishes its running requests and starts again instead, so its ports are closed for a short time. The call returns the release tag as soon as the new version is installed; call `server_status` after it to see the running version. Takes no arguments. Needs a token with the edit scope and an admin account."
    )]
    async fn upgrade_server(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        caller.authorize(Permission::Admin).map_err(tool_error)?;
        let started = crate::admin::upgrade::upgrade(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(started.0)
    }

    /// The settings that the admin API can change.
    #[tool(
        description = "Show the global settings of the server (public URL, ACME, notifications, discovery, MCP, platform and the other settings of the Settings page). Secret values such as keys and passwords are masked. Takes no arguments. Read-only; admin accounts only."
    )]
    async fn get_config(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let config: r3v3rs3_api::app::AppConfig = *self
            .state
            .call(&caller, GetConfig)
            .await
            .map_err(tool_error)?;
        // `GetConfig` already masks the secrets; masking again clears the `*_set` flags.
        json_result(config)
    }

    /// List recent audit log entries.
    #[tool(
        description = "List the newest entries of the audit log: who changed what, when, from which client address, and the action name (for example `create_proxy` or `deploy_app`). `limit` caps the number of entries (default 50). Read-only; admin accounts only."
    )]
    async fn list_audit_log(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AuditLogParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let audit = self
            .state
            .call(&caller, GetAuditLog)
            .await
            .map_err(tool_error)?;
        let query = r3v3rs3_api::audit::AuditQuery {
            limit: params.limit,
            ..Default::default()
        };
        let filter = crate::audit::AuditFilter::new(&query, crate::clock::unix_ms());
        let entries = audit.query(&filter).await.map_err(any_error)?;
        json_result(entries)
    }

    /// Export the configuration backup.
    #[tool(
        description = "Export the configuration backup: the settings, ports, proxies, certificates requests and other stored configuration, with secrets masked and accounts left out. Pass the whole answer to `restore_config` to restore it. Takes no arguments. Needs an admin account."
    )]
    async fn backup_config(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let backup = crate::admin::config::backup(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(backup.0)
    }

    /// Restore a configuration backup.
    #[tool(
        description = "Restore a configuration backup (`backup`, the answer of `backup_config`). The stored configuration is replaced by the backup; masked secrets keep their current values. Needs a token with the edit scope and an admin account."
    )]
    async fn restore_config(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RestoreConfigParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let backup: r3v3rs3_api::config_backup::ConfigBackup = json_arg(params.backup)?;
        let _ = crate::admin::config::restore(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(backup),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "restored": true }))
    }

    /// Send a test notification to the saved webhook.
    #[tool(
        description = "Send a test notification to the notification webhook of the saved settings. It fails with `notification_webhook_missing` when no webhook is saved, and with the delivery error when the webhook does not accept it. Takes no arguments. Needs a token with the edit scope and an admin account."
    )]
    async fn test_notification(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = crate::admin::config::test_notification(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "delivered": true }))
    }

    /// Seal every platform secret with a new master key.
    #[tool(
        description = "Create a new platform master key and seal every stored secret (app environments, Git connections, GitHub Apps, settings, DNS credentials, ACME entries) with it. Returns the new key id and the count of resealed records. Needs a token with the edit scope and an admin account."
    )]
    async fn rotate_platform_key(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let report = crate::admin::platform::rotate_platform_key(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(report.0)
    }

    /// List the MCP sessions.
    #[tool(
        description = "List the MCP sessions that hold a valid token: session id, client id and name, account, scopes and times. Tokens are never returned. Needs an admin account."
    )]
    async fn list_mcp_sessions(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let sessions = crate::admin::oauth2::list_mcp_sessions(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(sessions.0)
    }

    /// End an MCP session.
    #[tool(
        description = "Revoke the MCP session `id` and its tokens; the client must authorize again. Needs a token with the edit scope and an admin account."
    )]
    async fn revoke_mcp_session(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        crate::admin::oauth2::revoke_mcp_session(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(params.id),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "revoked": true }))
    }

    /// Read the facts of this server.
    #[tool(
        description = "Show the server facts: version, build target and profile, configuration directory, whether the platform is on and whether a newer release is available. Read-only."
    )]
    async fn get_app_info(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        caller_of(&parts)?;
        let info = crate::admin::app_info::get(axum::extract::State(self.state.clone()))
            .await
            .map_err(any_error)?;
        json_result(info.0)
    }

    /// Read the CDN IP range status.
    #[tool(
        description = "Show the CDN IP ranges that restore the client address: when and from where they were loaded, each provider with its range count, and the last download errors. Read-only."
    )]
    async fn get_cdn_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        caller_of(&parts)?;
        json_result(crate::admin::cdn::get().await.0)
    }

    /// Download the CDN IP ranges again.
    #[tool(
        description = "Download the CDN IP ranges from every provider now and apply them. Needs a token with the edit scope and an account that may edit."
    )]
    async fn refresh_cdn_ranges(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let status = crate::admin::cdn::refresh(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// Read the state of the discovery sources.
    #[tool(
        description = "List the service discovery sources (Docker labels, etcd) with their state, last sync and the proxies they created. Read-only."
    )]
    async fn list_discovery_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let sources = crate::admin::discovery::list(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(sources.0)
    }

    /// The worker processes that serve the ports.
    #[tool(
        description = "Show the state of the worker processes that serve the ports: the mode (`workers = off` means the master serves them itself), and the pid, start time and restart count of each worker. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_workers(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let workers = crate::admin::workers::list(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(workers.0)
    }

    /// Replace the global settings.
    #[tool(
        description = "Replace the global settings of the server. `request` is the whole settings object as `get_config` returns it, with your changes: read it first, change the fields, and send it back. Masked secret values keep the saved secret, so a round trip does not erase keys or passwords. Needs a token with the edit scope and an admin account."
    )]
    async fn update_config(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let config: r3v3rs3_api::app::AppConfig = json_arg(params.request)?;
        let saved = crate::admin::config::put(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(config),
        )
        .await
        .map_err(any_error)?;
        json_result(saved.0)
    }

    /// Delete the rotated container log files across the platform.
    #[tool(
        description = "Delete the rotated container log files of every app on the platform to free disk space at once; with `threshold_mb` only the containers whose log files are larger than that many megabytes lose them. The active log files stay. The deleted lines are lost. Returns the number of deleted files and the bytes freed. Needs a token with the edit scope and an admin account."
    )]
    async fn vacuum_platform_logs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VacuumLogsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let res = platform
            .vacuum_all_logs(params.threshold_mb)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::VacuumPlatformLogs).summary(format!(
            "Platform vacuumed container logs, freed {} bytes",
            res.freed_bytes
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(res)
    }

    /// Execute automated Docker disk hygiene prune immediately.
    #[tool(
        description = "Run the Docker disk cleanup now on the Docker host of the r3v3rs3 server and on every agent target, with the switches of the prune policy (`get_prune_policy`): unused images, stopped containers, build cache, unused volumes and large container logs. On an agent host only the stopped platform containers, the dangling image layers, the build cache and the rotated logs of the platform apps go. The newest builds of each app stay for rollback, and so do the containers of a stopped app and of an app with a running job (a deployment, a backup, a restore). An offline agent fails the call with its name after the server host is cleaned. Returns the bytes reclaimed. Takes no arguments. Needs a token with the edit scope and an admin account."
    )]
    async fn run_prune(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let res = platform.run_prune().await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::RunPrune).summary(format!(
            "Ran disk prune, reclaimed {} bytes",
            res.space_reclaimed_bytes
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(res)
    }

    /// Read the Docker disk hygiene and garbage collector prune policy.
    #[tool(
        description = "Show the Docker disk cleanup policy: whether the scheduler runs and how often, the disk usage percentage that triggers an emergency cleanup, which kinds of data it prunes (images, volumes, build cache, containers, logs), the log size threshold, the build cache to keep, the number of builds kept per app and the container log rotation limits. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn get_prune_policy(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let policy = platform.prune_policy().await.map_err(any_error)?;
        json_result(policy)
    }

    /// Update the Docker disk hygiene and garbage collector prune policy.
    #[tool(
        description = "Change the Docker disk cleanup policy. Pass only the fields to change; every omitted field keeps its value. Pruning volumes (`prune_volumes`) deletes the data of unused volumes for good. Returns the new policy. Needs a token with the edit scope and an admin account."
    )]
    async fn update_prune_policy(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdatePrunePolicyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let policy = platform
            .patch_prune_policy(|policy| apply_prune_policy_overrides(policy, &params))
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdatePrunePolicy).summary(format!(
            "Updated prune policy via MCP (enabled: {})",
            policy.enabled
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(policy)
    }
}
