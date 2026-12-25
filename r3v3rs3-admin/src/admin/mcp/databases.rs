//! Managed databases, their tenants and replicas.

use crate::admin::mcp::*;

/// The `{ "request": {...} }` argument of `create_database`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateDatabaseParams {
    /// Database creation request (`{"name": "mydb", "engine": "postgres", "version": "postgres:17-alpine", "host_port": 5432}`).
    pub request: r3v3rs3_api::platform::DatabaseRequest,
}

/// The arguments of `reset_database_password`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ResetDatabasePasswordParams {
    /// The id of the database.
    pub id: String,
    /// The tenant whose password changes. Omit it to change the root password.
    pub tenant: Option<String>,
}

/// The arguments of `delete_database_tenant`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeleteDatabaseTenantParams {
    /// The id of the database.
    pub id: String,
    /// The name of the tenant, as `list_database_tenants` returns it.
    pub tenant: String,
}

#[tool_router(router = databases_router, vis = "pub(super)")]
impl McpServer {
    /// List all managed database applications.
    #[tool(
        description = "List every managed database (a database server app of the `postgres`, `mariadb`, `mysql`, `mongodb` or `redis` engine) with its id, name, target, spec (engine image, host port, volume) and image update status. Use the ids with the other database and backup tools. Takes no arguments. Read-only; any account without a proxy list. The platform must be enabled in the settings."
    )]
    async fn list_databases(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let apps = platform.apps().await.map_err(any_error)?;
        json_result(crate::admin::databases::databases_of(apps))
    }

    /// List available database engines.
    #[tool(
        description = "List the database engines that `create_database` accepts (`postgres`, `mariadb`, `mysql`, `mongodb`, `redis` in the shipped catalog) with their label, container port, default user and database, and the version tags to choose from. Takes no arguments. Read-only; any account without a proxy list can call it."
    )]
    async fn list_database_engines(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let engines = crate::admin::databases::engines(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(engines.0)
    }

    /// Create and deploy a new managed database.
    #[tool(
        description = "Create a managed database and deploy it at once: a container of the chosen engine with a data volume, a fixed host port and a generated password. `request` holds `name`, `engine` and `version` (from `list_database_engines`), an optional `host_port`, `limits`, and `project_id`/`environment_id`. Returns the app, the host port, the user, the database name and the password; the password appears only in this answer (later only `get_database_credentials` shows it). Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_database(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateDatabaseParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request = params.request;
        let created = crate::admin::databases::create(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(created.0)
    }

    /// Read the passwords of the accounts of a database.
    #[tool(
        description = "Return the passwords of a managed database (`id`): the root account and every tenant, each with user, password and database name. The audit log records every call, without the passwords. Needs a token with the edit scope and an admin account."
    )]
    async fn get_database_credentials(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id = parse_id(&params.id)?;
        let credentials = crate::admin::databases::credentials(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(credentials.0)
    }

    /// List the tenants of a shared database server.
    #[tool(
        description = "List the tenants of a shared database server (`id`; a database without a project): one database and user per project environment that uses the server, with the ids of the apps that connect as each tenant. Passwords are not returned. Read-only; any account without a proxy list."
    )]
    async fn list_database_tenants(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id = parse_id(&params.id)?;
        let tenants = crate::admin::databases::tenants(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(tenants.0)
    }

    /// Give the root account or a tenant of a database a new password.
    #[tool(
        description = "Give the root account (omit `tenant`) or one tenant of a managed database (`id`) a new random password, and start a new deployment of every app that connects with that account, so they get the new password. Returns the new password; it appears only in this answer. Needs a token with the edit scope and an admin account."
    )]
    async fn reset_database_password(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ResetDatabasePasswordParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id = parse_id(&params.id)?;
        let request = r3v3rs3_api::platform::DatabasePasswordRequest {
            tenant: params.tenant,
        };
        let reset = crate::admin::databases::reset_password(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(reset.0)
    }

    /// Remove a tenant of a shared database server with its data.
    #[tool(
        description = "Remove one tenant (`tenant`, as `list_database_tenants` names it) of a shared database server (`id`) with its user, its database and all its data. A tenant that an app still connects as is refused. This cannot be undone. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_database_tenant(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteDatabaseTenantParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id = parse_id(&params.id)?;
        let axum::Json(()) = crate::admin::databases::delete_tenant(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path((id, params.tenant.clone())),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": params.tenant }))
    }

    /// List the read replicas of a database.
    #[tool(
        description = "List the read replicas of the database `id`. Read-only; any account can call it."
    )]
    async fn list_database_replicas(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let list = crate::admin::databases::list_replicas(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(list.0)
    }

    /// Create a read replica of a database.
    #[tool(
        description = "Create a read replica of the database `id`. `request` is the body of POST /api/databases/{id}/replicas: `name`, optional `host_port` and `limits`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_database_replica(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::platform::DatabaseReplicaRequest = json_arg(params.request)?;
        let created = crate::admin::databases::create_replica(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(created.0)
    }

    /// Clone a database into a new one.
    #[tool(
        description = "Clone the database `id` with its data into a new database. `request` is the body of POST /api/databases/{id}/clone: `name`, optional `host_port` and `limits`. The answer holds the new password once and comes before the data is restored: the deployment of the clone restores the data before the clone serves, and `list_app_deployments` with the id of the clone shows `running` after the restore, or `failed` with the reason. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn clone_database(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::platform::DatabaseCloneRequest = json_arg(params.request)?;
        let created = crate::admin::databases::clone(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(created.0)
    }

    /// Delete a database.
    #[tool(
        description = "Delete the database `id` with its container. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_database(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let _ = crate::admin::databases::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Download the database engine catalog again.
    #[tool(
        description = "Download the database engine catalog again from the catalog repository and return the engines. Takes no arguments. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn refresh_database_engines(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let engines = crate::admin::databases::refresh_engines(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(engines.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent copies the example of a tool description, so the example of `create_database`
    /// must pass the catalog check of the handler: the version is a full image tag of the engine.
    #[test]
    fn the_create_database_example_names_a_version_of_the_catalog() -> anyhow::Result<()> {
        use anyhow::Context as _;
        crate::engines::install_embedded();
        let schema = serde_json::to_value(schemars::schema_for!(CreateDatabaseParams))?;
        let text = schema["properties"]["request"]["description"]
            .as_str()
            .context("the request has no description")?;
        let example = text
            .split('`')
            .nth(1)
            .context("the description has no example")?;
        let request: r3v3rs3_api::platform::DatabaseRequest = serde_json::from_str(example)?;
        let info = r3v3rs3_api::platform::engine_info(&request.engine)
            .context("the example engine is not in the catalog")?;
        assert!(
            info.versions.contains(&request.version),
            "{} is not one of {:?}",
            request.version,
            info.versions
        );
        Ok(())
    }
}
