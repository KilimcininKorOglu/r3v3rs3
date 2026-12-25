//! Deployments: start, approval, cancellation and rollback.

use crate::admin::mcp::*;

/// The `{ "deployment_id": "..." }` argument of `rollback_deployment`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RollbackParams {
    /// The deployment id to roll back to.
    pub deployment_id: String,
}

#[tool_router(router = deployments_router, vis = "pub(super)")]
impl McpServer {
    /// Trigger immediate application deployment.
    #[tool(
        description = "Start a deployment of the current spec and environment of an app (`id`): pull the image, build it from Git or run `docker compose`, start the new containers and switch the traffic over (blue-green for image apps). It returns the queued deployment at once; follow it with `list_app_deployments` and `get_app_logs`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn deploy_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let deployment = crate::admin::platform::deploy_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(deployment.0)
    }

    /// List deployment history of an application.
    #[tool(
        description = "List the deployments of an app (`id`), newest first, with each deployment id, trigger, state (`queued`, `pending_approval`, `building`, `deploying`, `running`, `superseded`, `failed` or `cancelled`), image digest and times. Use a deployment id from here for `rollback_deployment` or `cancel_deployment`. Read-only; any account without a proxy list."
    )]
    async fn list_app_deployments(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let deployments = platform.deployments(id).await.map_err(any_error)?;
        json_result(deployments)
    }

    /// Roll back an application to a prior deployment.
    #[tool(
        description = "Start a new deployment that repeats an earlier one (`deployment_id` from `list_app_deployments`): the same image digest, container settings and environment. The domains and the other proxy settings of the app stay as they were saved last. Use it to go back to the last working version. Returns the queued deployment. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn rollback_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RollbackParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let dep_id: ShortId = parse_id(&params.deployment_id)?;
        let deployment = crate::admin::platform::rollback_deployment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(dep_id),
        )
        .await
        .map_err(any_error)?;
        json_result(deployment.0)
    }

    /// Cancel an in-progress or pending deployment.
    #[tool(
        description = "Cancel a queued or running deployment (`deployment_id`). The containers of the previous deployment keep serving. Returns the cancelled deployment. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn cancel_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<RollbackParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let dep_id: ShortId = parse_id(&params.deployment_id)?;
        let deployment = crate::admin::platform::cancel_deployment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(dep_id),
        )
        .await
        .map_err(any_error)?;
        json_result(deployment.0)
    }

    /// Read one deployment.
    #[tool(
        description = "Show one deployment (`id` from `list_app_deployments`): its app, state, image, commit, timestamps and error. Read-only; any account can call it."
    )]
    async fn get_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry = crate::admin::platform::get_deployment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Approve a deployment that waits for approval.
    #[tool(
        description = "Approve the deployment `id` that waits for approval (apps with `require_approval` or outside their `deploy_window`); it starts at once. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn approve_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry = crate::admin::platform::approve_deployment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Reject a deployment that waits for approval.
    #[tool(
        description = "Reject the deployment `id` that waits for approval; it never starts. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn reject_deployment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry = crate::admin::platform::reject_deployment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }
}
