//! Projects, their environments and the shared environment variable groups.

use crate::admin::mcp::*;

/// The arguments of `update_project`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateProjectParams {
    /// The id of the project.
    pub id: String,
    /// The new name, description and default environments.
    pub spec: r3v3rs3_api::platform::ProjectSpec,
}

/// A project and one of its environments.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ProjectEnvironmentParams {
    /// The id of the project.
    pub project_id: String,
    /// The id of the environment.
    pub environment_id: String,
}

impl ProjectEnvironmentParams {
    fn ids(&self) -> Result<(ShortId, ShortId), ErrorData> {
        Ok((parse_id(&self.project_id)?, parse_id(&self.environment_id)?))
    }
}

/// The arguments of `update_environment`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateEnvironmentParams {
    /// The id of the project.
    pub project_id: String,
    /// The id of the environment.
    pub environment_id: String,
    /// The new `name` and optional `description`.
    pub request: serde_json::Map<String, serde_json::Value>,
}

/// The arguments of `diff_environments`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DiffEnvironmentsParams {
    /// The id of the project.
    pub project_id: String,
    /// The environment compared from.
    pub source_id: String,
    /// The environment compared to.
    pub target_id: String,
}

/// The arguments of `update_env_group`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateEnvGroupParams {
    /// The id of the group.
    pub id: String,
    /// The new name, description and variables.
    pub group: r3v3rs3_api::platform::EnvGroupSpec,
}

/// The `{ "spec": {...} }` argument of `create_project`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateProjectParams {
    /// Project specification (`{"name": "my-project", "description": "...",
    /// "default_environments": ["staging", "production"]}`); the default environments are created
    /// with the project, and without them a `production` environment is created.
    pub spec: r3v3rs3_api::platform::ProjectSpec,
}

/// The `{ "group": {...} }` argument of `create_env_group`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateEnvGroupParams {
    /// Environment group specification (`{"name": "shared-env", "description": "...",
    /// "variables": [{"key": "FOO", "value": "bar", "secret": false}]}`).
    pub group: r3v3rs3_api::platform::EnvGroupSpec,
}

/// The arguments of `create_environment`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateProjectEnvironmentParams {
    /// Project ID to create the environment in.
    pub project_id: String,
    /// Name of the environment (e.g. "staging", "production", "preview").
    pub name: String,
    /// Optional description for the environment.
    pub description: Option<String>,
}

/// The arguments of `update_environment_env`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateProjectEnvParams {
    /// Environment ID to update variables for.
    pub environment_id: String,
    /// Environment variables as an array of objects (`[{"key": "FOO", "value": "bar", "secret": false}]`).
    pub variables: Vec<r3v3rs3_api::platform::EnvEntry>,
}

/// The arguments of `sync_environment_env`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SyncProjectEnvParams {
    /// Project ID owning the environments.
    pub project_id: String,
    /// Source environment ID to copy variables from.
    pub source_env_id: String,
    /// Target environment ID to receive synchronized variables.
    pub target_env_id: String,
    /// Sync mode: "sync_missing" (default), "clone_all", or "selected_keys".
    pub mode: Option<String>,
    /// Optional list of specific variable keys when mode is "selected_keys".
    pub keys: Option<Vec<String>>,
}

/// The validated sync request of `sync_environment_env`.
fn sync_request(
    params: &SyncProjectEnvParams,
) -> Result<r3v3rs3_api::platform::EnvironmentSyncRequest, ErrorData> {
    let request = r3v3rs3_api::platform::EnvironmentSyncRequest {
        source_env_id: parse_id(&params.source_env_id)?,
        target_env_id: parse_id(&params.target_env_id)?,
        mode: parse_optional_choice(
            "mode",
            params.mode.as_deref(),
            r3v3rs3_api::platform::EnvironmentSyncMode::SyncMissing,
        )?,
        keys: parse_values(params.keys.iter().flatten())?,
    };
    request.validate().map_err(any_error)?;
    Ok(request)
}

fn parse_project_env_params(
    params: UpdateProjectEnvParams,
) -> Result<(ShortId, r3v3rs3_api::platform::EnvironmentEnvSpec), ErrorData> {
    let env_id: ShortId = parse_id(&params.environment_id)?;
    let spec = r3v3rs3_api::platform::EnvironmentEnvSpec {
        variables: params.variables,
    };
    spec.validate().map_err(any_error)?;
    Ok((env_id, spec))
}

#[tool_router(router = projects_router, vis = "pub(super)")]
impl McpServer {
    /// Read one project.
    #[tool(
        description = "Show the project `id` with its environments. Read-only; any account can call it."
    )]
    async fn get_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let project = crate::admin::platform::get_project(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(project.0)
    }

    /// Rename a project or change its description.
    #[tool(
        description = "Replace the `spec` of the project `id`: `name`, `description` and `default_environments`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateProjectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let project = crate::admin::platform::update_project(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(params.spec),
        )
        .await
        .map_err(any_error)?;
        json_result(project.0)
    }

    /// Read one environment of a project.
    #[tool(
        description = "Show the environment `environment_id` of the project `project_id`. Read-only; any account can call it."
    )]
    async fn get_environment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProjectEnvironmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let path = params.ids()?;
        let env = crate::admin::platform::get_environment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(env.0)
    }

    /// Rename an environment or change its description.
    #[tool(
        description = "Change the environment `environment_id` of the project `project_id`. `request` holds the new `name` and optional `description`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_environment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateEnvironmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let path = (
            parse_id(&params.project_id)?,
            parse_id(&params.environment_id)?,
        );
        let request: r3v3rs3_api::platform::EnvironmentSpec = json_arg(params.request)?;
        let env = crate::admin::platform::update_environment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(env.0)
    }

    /// Delete an environment of a project.
    #[tool(
        description = "Delete the environment `environment_id` of the project `project_id`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_environment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProjectEnvironmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let path = params.ids()?;
        let env = crate::admin::platform::delete_environment(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(env.0)
    }

    /// Read the variables of an environment.
    #[tool(
        description = "List the variables of the environment `environment_id` of the project `project_id`. Secret values are never returned. Read-only; any account can call it."
    )]
    async fn get_environment_env(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ProjectEnvironmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let path = params.ids()?;
        let vars = crate::admin::platform::get_environment_env(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(vars.0)
    }

    /// Compare the variables of two environments.
    #[tool(
        description = "Compare the variables of the environments `source_id` and `target_id` of the project `project_id`: keys only in one, and keys whose values differ. Secret values are never returned. Read-only; any account can call it."
    )]
    async fn diff_environments(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DiffEnvironmentsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let path = (
            parse_id(&params.project_id)?,
            parse_id(&params.source_id)?,
            parse_id(&params.target_id)?,
        );
        let report = crate::admin::platform::diff_environments(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(path),
        )
        .await
        .map_err(any_error)?;
        json_result(report.0)
    }

    /// Read one env group.
    #[tool(
        description = "Show the environment variable group `id` with its variables. Secret values are never returned. Read-only; any account can call it."
    )]
    async fn get_env_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let group = crate::admin::platform::get_env_group(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(group.0)
    }

    /// Replace an env group.
    #[tool(
        description = "Replace the environment variable group `id` with `group` (`name`, `description`, `variables`). A secret variable sent without a value keeps its stored value. Apps that use the group get the new variables at their next deployment. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_env_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateEnvGroupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let group = crate::admin::platform::update_env_group(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(params.group),
        )
        .await
        .map_err(any_error)?;
        json_result(group.0)
    }

    /// List all platform projects.
    #[tool(
        description = "List every project of the platform with its id, name, description, number of environments and number of apps; `list_project_environments` lists the environments of one project. A project groups apps; each of its environments (for example staging and production) holds its own variables and its own tenant on a shared database. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn list_projects(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let projects = platform.list_projects().await.map_err(any_error)?;
        json_result(projects)
    }

    /// Create a new project.
    #[tool(
        description = "Create a project from `spec`: `name`, an optional `description` and `default_environments` (names of environments to create with it; without them a `production` environment is created). Returns the new project with its id. Assign apps to it through `project_id` and `environment_id` in their spec. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateProjectParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let project = crate::admin::platform::create_project(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.spec),
        )
        .await
        .map_err(any_error)?;
        json_result(project.0)
    }

    /// Delete a project by id.
    #[tool(
        description = "Delete a project by its `id` with its environments and their variables. A project that apps still belong to is refused; move or delete those apps first. Returns the deleted project. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let project = crate::admin::platform::delete_project(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(project.0)
    }

    /// List all shared environment variable groups.
    #[tool(
        description = "List every shared environment variable group with its id, name, description and number of variables (the variables themselves are not listed). An app that names a group in its `env_groups` gets all of its variables at deployment. Takes no arguments. Read-only; any account without a proxy list."
    )]
    async fn list_env_groups(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let groups = platform.list_env_groups().await.map_err(any_error)?;
        json_result(groups)
    }

    /// Create a shared environment variable group.
    #[tool(
        description = "Create a shared environment variable group from `group`: `name`, an optional `description` and `variables` ([{key, value, secret}]). Returns the new group with its id; add the id to the `env_groups` of an app to use it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_env_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateEnvGroupParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let created = crate::admin::platform::create_env_group(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.group),
        )
        .await
        .map_err(any_error)?;
        json_result(created.0)
    }

    /// Delete an environment variable group by id.
    #[tool(
        description = "Delete a shared environment variable group by its `id`. A group that an app still lists in its `env_groups` is refused. Returns the deleted group. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_env_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let deleted = crate::admin::platform::delete_env_group(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(deleted.0)
    }

    /// List all environments belonging to a project.
    #[tool(
        description = "List the environments of a project (`id`) with their id, name, description, number of variables and number of apps (the variables themselves are not listed). Use an environment id for `update_environment_env`, `sync_environment_env` or the `environment_id` of an app. Read-only; any account without a proxy list."
    )]
    async fn list_project_environments(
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
        let project = platform.project(id).await.map_err(any_error)?;
        json_result(project.environments)
    }

    /// Create a new environment within a project. Needs the edit scope.
    #[tool(
        description = "Create an environment in a project (`project_id`, `name` such as `staging` or `preview`, optional `description`). It starts without variables; set them with `update_environment_env` or copy them with `sync_environment_env`. Returns the new environment with its id. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_environment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateProjectEnvironmentParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let project_id: ShortId = parse_id(&params.project_id)?;
        let spec = r3v3rs3_api::platform::EnvironmentSpec {
            name: params.name,
            description: params.description,
        };
        spec.validate().map_err(any_error)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let env = platform
            .create_environment(project_id, spec, crate::clock::unix_ms())
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateEnvironment)
            .id(env.id)
            .summary(env.name.clone());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(env)
    }

    /// Update environment variables for a project environment. Needs the edit scope.
    #[tool(
        description = "Replace the whole variable list of a project environment (`environment_id`) with `variables` ([{key, value, secret}]); a variable missing from the list is deleted. The apps of the environment get the new values at their next deployment. Returns the stored variables. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_environment_env(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateProjectEnvParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let (env_id, spec) = parse_project_env_params(params)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let stored = platform
            .store
            .environment(env_id)
            .await
            .map_err(any_error)?
            .ok_or_else(|| any_error(crate::platform::not_found(env_id)))?;
        let env = platform
            .set_environment_env(stored.project_id, env_id, spec)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdateEnvironmentEnv)
            .id(env_id)
            .summary(env.name.clone());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(env.variables)
    }

    /// Synchronize environment variables from source to target environment. Needs the edit scope.
    #[tool(
        description = "Copy variables from one environment of a project to another (`project_id`, `source_env_id`, `target_env_id`). `mode`: `sync_missing` (default) adds only the keys the target lacks; `clone_all` replaces all target variables with the source ones; `selected_keys` copies only the keys in `keys`. Returns how many variables were synced and which keys were added or updated. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn sync_environment_env(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<SyncProjectEnvParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let project_id: ShortId = parse_id(&params.project_id)?;
        let request = sync_request(&params)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let report = platform
            .sync_environment_env(project_id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::SyncEnvironmentEnv)
            .id(report.target_env_id)
            .summary(format!(
                "{} -> {} ({} synced)",
                report.source_env_id, report.target_env_id, report.synced_count
            ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(report)
    }
}
