//! The deployment targets and their agents.

use crate::admin::mcp::*;

/// The `{ "request": {...} }` argument of `create_target`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddTargetParams {
    /// Target node request (`{"name": "node-1"}`).
    pub request: r3v3rs3_api::platform::TargetRequest,
}

/// The arguments of `update_target_region`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SetTargetRegionParams {
    /// Target node ID.
    pub id: String,
    /// Geographical region identifier (e.g. "eu", "na", "tr", "apac") or null to clear.
    pub region: Option<String>,
}

#[tool_router(router = targets_router, vis = "pub(super)")]
impl McpServer {
    /// Get one agent target.
    #[tool(
        description = "Show one deployment target by `id` (from `list_targets`): its name, kind, region, drain state and the last contact of its agent. An unknown id is not found. Read-only; any account with platform access can call it."
    )]
    async fn get_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let target = crate::admin::platform::get_target(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(parse_id(&params.id)?),
        )
        .await
        .map_err(any_error)?;
        json_result(target.0)
    }

    /// List all Docker host targets and agent nodes.
    #[tool(
        description = "List the deployment targets: the `local` target (the Docker engine of this server) and every agent node, with id, name, kind, region, whether the agent enrolled and is online, last contact, agent version, drained flag and link quality (latency, jitter, packet loss). Use a target id as `target` of an app. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn list_targets(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let targets = platform.targets().await.map_err(any_error)?;
        json_result(targets)
    }

    /// Add an agent target and generate enrollment token.
    #[tool(
        description = "Add an agent target (another server that runs apps for this one). `request` holds `name` and an optional `region`. Returns the target, a one-time enrollment token and the agent host and port to dial; run the agent on the remote server with them (`r3-server agent`). The token appears only in this answer. Needs a token with the edit scope and an admin account."
    )]
    async fn create_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddTargetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let token = crate::admin::platform::add_target(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.request),
        )
        .await
        .map_err(any_error)?;
        json_result(token.0)
    }

    /// Delete an agent target node.
    #[tool(
        description = "Delete an agent target by its `id` and close the connection of its agent. A target that still has apps is refused; move or delete its apps first. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let axum::Json(()) = crate::admin::platform::delete_target(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Set or clear the geographical region of a target node.
    #[tool(
        description = "Set the region label of a target (`id`, `region`, for example `eu`, `na`, `tr` or `apac`; null clears it). GeoIP steering sends clients to targets of their region. Returns the updated target. Needs a token with the edit scope and an admin account."
    )]
    async fn update_target_region(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SetTargetRegionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let updated = crate::admin::platform::set_target_region(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(r3v3rs3_api::platform::SetTargetRegionRequest {
                region: params.region,
            }),
        )
        .await
        .map_err(any_error)?;
        json_result(updated.0)
    }

    /// Drain a target node for maintenance.
    #[tool(
        description = "Drain a target (`id`) for maintenance: it leaves the load-balancing pools, so apps that run on several targets stop sending it new traffic. Its containers keep running. Undo it with `undrain_target`. Returns the updated target. Needs a token with the edit scope and an admin account."
    )]
    async fn drain_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let updated = crate::admin::platform::drain_target(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(updated.0)
    }

    /// Undrain a target node, restoring it to the active traffic pool.
    #[tool(
        description = "Return a drained target (`id`) to the load-balancing pools, so it gets traffic again. Returns the updated target. Needs a token with the edit scope and an admin account."
    )]
    async fn undrain_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let updated = crate::admin::platform::undrain_target(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(updated.0)
    }

    /// Generate a new enrollment token for an agent target node.
    #[tool(
        description = "Replace the enrollment token of an agent target (`id`), for example when the old token leaked or a server is reinstalled. The enrolled agent keeps working until an agent enrolls with the new token. Returns the new token (shown only here) with the agent host and port. Needs a token with the edit scope and an admin account."
    )]
    async fn create_target_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let created = platform.new_target_token(id).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateTargetToken)
            .id(id)
            .summary(created.target.name.clone());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(created)
    }

    /// Upgrade target agent binary to match the server version.
    #[tool(
        description = "Push the binary of this server to the agent of one target (`id`) so the agent runs the same version as the server. The agent must be online. Returns the updated target. Needs a token with the edit scope and an admin account."
    )]
    async fn upgrade_target(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let updated = platform.upgrade_target(id).await.map_err(any_error)?;
        let version = crate::release::version().map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpgradeTarget)
            .id(id)
            .summary(format!("{} -> {version}", updated.name));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(updated)
    }

    /// Upgrade all agent target binaries to match the server version.
    #[tool(
        description = "Push the binary of this server to every connected agent that runs an older version. An agent of the same or a newer version is left alone. A failure on one agent is logged and does not stop the others. Returns the targets that were upgraded. Takes no arguments. Needs a token with the edit scope and an admin account."
    )]
    async fn upgrade_all_targets(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let upgraded = crate::admin::platform::upgrade_all_targets(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(upgraded.0)
    }
}
