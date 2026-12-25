//! Container registries.

use crate::admin::mcp::*;

/// The arguments of `create_registry`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddRegistryParams {
    /// Container registry server address (e.g. "docker.io", "ghcr.io", "registry.gitlab.com").
    pub server: String,
    /// Username or service account for authentication.
    pub username: String,
    /// Password or personal access token with pull permissions.
    pub password: String,
}

/// The arguments of `update_registry`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateRegistryParams {
    /// Registry ID to update.
    pub id: String,
    /// Container registry server address (e.g. "docker.io", "ghcr.io").
    pub server: String,
    /// Username or service account for authentication.
    pub username: String,
    /// Optional updated password or token (empty string or omitted keeps current).
    pub password: Option<String>,
}

#[tool_router(router = registries_router, vis = "pub(super)")]
impl McpServer {
    /// List all configured container registries for image pulls.
    #[tool(
        description = "List the stored container registry logins with their id, registry server, user name and times; passwords are never returned. The platform uses a matching login when it pulls a private image. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn list_registries(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let registries = platform.registries().await.map_err(any_error)?;
        json_result(registries)
    }

    /// Add container registry credentials for private image pulls.
    #[tool(
        description = "Store a login for a private container registry: `server` (for example `ghcr.io` or `registry.gitlab.com`; one login per server), `username` and `password` (required: a password or an access token with pull rights). Deployments of images from that server use it. Returns the new entry without the password. Needs a token with the edit scope and an admin account."
    )]
    async fn create_registry(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddRegistryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = r3v3rs3_api::platform::RegistryRequest {
            server: params.server,
            username: params.username,
            password: Some(params.password),
        };
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform.add_registry(request).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateRegistry)
            .id(entry.id)
            .summary(entry.server.clone());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(entry)
    }

    /// Update container registry credentials.
    #[tool(
        description = "Change a stored registry login by its `id`: `server` and `username` are required; an omitted or empty `password` keeps the stored one. Returns the updated entry without the password. Needs a token with the edit scope and an admin account."
    )]
    async fn update_registry(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateRegistryParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request = r3v3rs3_api::platform::RegistryRequest {
            server: params.server,
            username: params.username,
            password: params.password,
        };
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform
            .update_registry(id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdateRegistry)
            .id(id)
            .summary(entry.server.clone());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(entry)
    }

    /// Delete container registry credentials by id.
    #[tool(
        description = "Delete a stored registry login by its `id`. Later pulls of private images from that server fail until a new login is stored. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_registry(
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
        platform.delete_registry(id).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::DeleteRegistry).id(id);
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(json!({ "deleted": true }))
    }
}
