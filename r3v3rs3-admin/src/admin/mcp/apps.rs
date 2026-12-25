//! Apps of the deployment platform: settings, environment, logs, files and scheduled commands.

use crate::admin::mcp::*;

/// The arguments of `update_app_hooks`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppHooksParams {
    /// The id of the app.
    pub id: String,
    /// The new hooks; a hook left out is removed.
    pub hooks: r3v3rs3_api::platform::DeploymentLifecycleHooks,
}

/// The arguments of `get_app_metrics`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppMetricsParams {
    /// The id of the app.
    pub id: String,
    /// How far back the history goes, from 1 to 24 hours. The default is 6.
    pub hours: Option<u32>,
}

/// The arguments of `update_app_git_token`.
#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct GitTokenParams {
    /// The id of the app.
    pub id: String,
    /// The access token that clones the private repository.
    pub token: String,
}

/// The token stays out of debug output and logs.
impl std::fmt::Debug for GitTokenParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitTokenParams")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// The `{ "app": {...} }` argument of `create_app`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddAppParams {
    /// The application specification, in the same form as the body of POST /api/apps.
    pub app: r3v3rs3_api::platform::AppRequest,
}

/// The `{ "id": "...", "app": {...} }` argument of `update_app`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateAppParams {
    /// The id of the application.
    pub id: String,
    /// The updated application specification.
    pub app: r3v3rs3_api::platform::AppRequest,
}

/// The arguments of `get_app_logs`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppLogsParams {
    /// The id of the application.
    pub id: String,
    /// Number of lines to return from the end of the container log, 1 to 1000 (default: 200).
    pub tail: Option<u32>,
    /// Optional service name for multi-service Compose applications.
    pub service: Option<String>,
}

/// The `{ "id": "...", "entries": [...] }` argument of `update_app_env`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateAppEnvParams {
    /// The id of the application.
    pub id: String,
    /// The list of environment variables (`[{"key": "FOO", "value": "bar", "secret": false}]`).
    pub entries: Vec<r3v3rs3_api::platform::EnvEntry>,
}

/// The arguments of `generate_app_env_secrets`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct GenerateAppEnvSecretsParams {
    /// The id of the application.
    pub id: String,
    /// Whether to save the generated secrets to the application (default: true).
    pub save: Option<bool>,
    /// Whether to overwrite existing non-empty values (default: false).
    pub overwrite: Option<bool>,
}

/// The arguments of `resolve_compose_env_template`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ResolveComposeEnvParams {
    /// Optional raw .env template string.
    pub template: Option<String>,
    /// Optional list of environment entries (`[{"key": "FOO", "value": "bar", "secret": true}]`).
    pub entries: Option<Vec<r3v3rs3_api::platform::EnvEntry>>,
    /// Whether to overwrite existing non-empty values (default: false).
    pub overwrite: Option<bool>,
}

/// The arguments of `create_app_scheduled_command`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddAppScheduledCommandParams {
    /// The id of the application.
    pub app_id: String,
    /// Human-friendly name for this scheduled command.
    pub name: String,
    /// Cron expression (e.g. "0 3 * * *", "@hourly", "@daily").
    pub schedule: String,
    /// Shell command string to execute in the container.
    pub command: String,
    /// Whether the scheduled command is active (default: true).
    pub enabled: Option<bool>,
}

/// The arguments of `update_app_scheduled_command`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateAppScheduledCommandParams {
    /// The id of the application.
    pub app_id: String,
    /// The id of the scheduled command.
    pub command_id: String,
    /// Human-friendly name for this scheduled command.
    pub name: String,
    /// Cron expression (e.g. "0 3 * * *", "@hourly", "@daily").
    pub schedule: String,
    /// Shell command string to execute in the container.
    pub command: String,
    /// Whether the scheduled command is active.
    pub enabled: Option<bool>,
}

/// The arguments of `delete_app_scheduled_command` and `run_app_scheduled_command`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppCommandTargetParams {
    /// The id of the application.
    pub app_id: String,
    /// The id of the scheduled command.
    pub command_id: String,
}

/// The largest app file that the file tools read or write as text.
const MAX_TOOL_FILE: usize = 1024 * 1024;

/// An app and a path inside one of its volumes.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AppFileParams {
    /// The id of the app.
    pub id: String,
    /// The absolute path inside the container, for example `/data/app.db`.
    pub path: String,
}

impl AppFileParams {
    fn query(self) -> Result<(ShortId, r3v3rs3_api::platform::FilePathQuery), ErrorData> {
        let id = parse_id(&self.id)?;
        Ok((id, r3v3rs3_api::platform::FilePathQuery { path: self.path }))
    }
}

/// The arguments of `upload_app_file`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UploadAppFileParams {
    /// The id of the app.
    pub id: String,
    /// The absolute path inside the container.
    pub path: String,
    /// The new content of the file, as UTF-8 text.
    pub content: String,
}

#[tool_router(router = apps_router, vis = "pub(super)")]
impl McpServer {
    /// List all PaaS applications. Database servers are listed by `list_databases`.
    #[tool(
        description = "List every app of the deployment platform with its id, name, target, spec (image, Git or Compose source, domains, ports), the image update status, the Git push webhook and, for App Store apps, whether the catalog has a newer version. `deploy_needed` is true when saved container settings or environment variables differ from those of the running deployment, and `running_rollback` is true when that deployment is a rollback. The state of the deployments comes from `list_app_deployments`. Managed databases are not included; `list_databases` lists them. Takes no arguments. Read-only; any account without a proxy list. The platform must be enabled in the settings."
    )]
    async fn list_apps(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let mut apps =
            crate::admin::platform::without_databases(platform.apps().await.map_err(any_error)?);
        let catalog = crate::appstore::state().catalog.clone();
        for app in &mut apps {
            app.catalog_update = crate::admin::platform::check_catalog_update(app, &catalog);
        }
        json_result(apps)
    }

    /// Get detailed configuration and status of an application.
    #[tool(
        description = "Show one app by its `id` (from `list_apps`): name, target, the full spec, the image update status, the Git push webhook and whether a Git token and a webhook secret are set (never their values), plus the catalog update status of App Store apps. `deploy_needed` is true when saved container settings or environment variables differ from those of the running deployment, so only `deploy_app` applies them; when `running_rollback` is also true, a deployment ends the rollback and runs the saved settings again. Use the output as the starting point of `update_app`, because that tool replaces the whole spec. Read-only; any account without a proxy list."
    )]
    async fn get_app(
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
        let mut app = platform.app(id).await.map_err(any_error)?;
        let catalog = crate::appstore::state().catalog.clone();
        app.catalog_update = crate::admin::platform::check_catalog_update(&app, &catalog);
        json_result(app)
    }

    /// Get the deploy hooks of an application.
    #[tool(
        description = "Show the deploy hooks of one app by `id`: `pre_deploy` (a command run in a one-off container of the new image before traffic moves; a non-zero exit stops the deployment) and `post_deploy` (a command run in the new container after its health check). An app without hooks answers {}. Read-only; any account without a proxy list."
    )]
    async fn get_app_hooks(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let hooks = crate::admin::platform::get_app_hooks(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(parse_id(&params.id)?),
        )
        .await
        .map_err(any_error)?;
        json_result(hooks.0)
    }

    /// Replace the deploy hooks of an application.
    #[tool(
        description = "Replace the deploy hooks of one app (`id`, `hooks`: {\"pre_deploy\": \"...\", \"post_deploy\": \"...\"}). A hook left out is removed, and {} removes both. The next deployment runs the new hooks. Returns the updated app. Needs a token with the edit scope and an editor or admin account without a proxy list."
    )]
    async fn update_app_hooks(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppHooksParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let app = crate::admin::platform::update_app_hooks(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(parse_id(&params.id)?),
            axum::Json(params.hooks),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Create a new PaaS application.
    #[tool(
        description = "Create an app on the deployment platform without starting it. `app` is the body of POST /api/apps: `name`, `target` (`local` for the Docker engine of this server, or an agent target id from `list_targets`) and `spec` with `source` ({\"type\": \"image\", \"image\": \"nginx:1.27\"}, {\"type\": \"git\", \"repository\": \"https://...\", \"branch\": \"main\"} or {\"type\": \"compose\", ...}), the container `port`, `domains` and the listener `ports` that route to it. The optional `canonical_domain`, one of `domains`, redirects the other domains with 301 to it. `compression` (default true) makes the proxy compress text responses with zstd, br or gzip; set it to false to pass the responses of the app unchanged. `request_timeout` (a duration such as \"5m\"; default 60s, \"0s\" for no limit) sets how long the proxy waits for the response headers after the request body ends, and how long the request body or a WebSocket may stay idle. Returns the new app with its id. Set environment variables with `update_app_env`, then start it with `deploy_app`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddAppParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let app = crate::admin::platform::add_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.app),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Update an application's specification.
    #[tool(
        description = "Replace the name, the target and the whole spec of an app (`id`, `app` in the form of POST /api/apps). Start from `get_app`, because fields you leave out fall back to their defaults; `canonical_domain` must stay one of `domains`. The proxy settings of the spec (`domains`, `canonical_domain`, `ports`, `load_balancing`, `sticky`, `bot_blocker`, `grpc_web`, `compression`, `request_timeout`, `frame_protection`) apply at once, and a value the proxy cannot run with is refused. The settings of the container (such as the image, `port`, `health_check_path` and `volumes`) change only at the next deployment; call `deploy_app` to apply them. Returns the updated app, whose `deploy_needed` says whether a deployment is necessary. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateAppParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::update_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(params.app),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Delete an application.
    #[tool(
        description = "Delete an app by its `id` with its containers on every target, its environment variables, its deployment history and its Git push webhook; its domains stop being served. A database that apps still connect to is refused. This cannot be undone. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let axum::Json(()) = crate::admin::platform::delete_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Stop the containers of an app.
    #[tool(
        description = "Stop the containers of the running deployment of an app (`id`) without deleting them. The domains of the app answer 503 with the error page theme, and webhook deployments, image auto-updates, window deployments, scheduled commands and scheduled backups are skipped until `start_app`. A manual deployment runs the app again. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn stop_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::stop_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Start the stopped containers of an app.
    #[tool(
        description = "Start the stopped containers of an app (`id`) again, without a build, a pull or a new container, and route its domains to them. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn start_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::start_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Restart the containers of an app.
    #[tool(
        description = "Stop and start the containers of the running deployment of an app (`id`); a stopped app only starts. No build, no pull and no new container. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn restart_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::restart_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Retrieve container execution logs.
    #[tool(
        description = "Return the last lines of the container log of an app (`id`). `tail` sets the number of lines (1 to 1000, default 200); `service` selects one service of a Compose app. Use it to find why a deployment or a container fails. Read-only; any account without a proxy list."
    )]
    async fn get_app_logs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppLogsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Read)
            .await
            .map_err(any_error)?;
        let tail = params.tail.unwrap_or(crate::platform::DEFAULT_LOG_TAIL);
        let logs = platform
            .app_log(id, tail, params.service.as_deref())
            .await
            .map_err(any_error)?;
        json_result(logs)
    }

    /// Inspect container log file sizes and overview for an application.
    #[tool(
        description = "Show the total disk size of the container log files of an app (`id`) and the size per container, to decide whether `vacuum_app_logs` is needed. Read-only; any account without a proxy list."
    )]
    async fn get_app_log_size(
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
        let overview = platform.app_log_size(id).await.map_err(any_error)?;
        json_result(overview)
    }

    /// Get container resource throttling, CFS quota, and OOM diagnostic status for an application.
    #[tool(
        description = "Show live resource diagnostics of an app (`id`): whether it runs, a health verdict, CPU use and how much of the time the CPU quota throttled it, memory use against the memory limit with the failed allocation count, and whether the kernel killed it for running out of memory (OOM). Use it when an app is slow or restarts. Read-only; any account without a proxy list."
    )]
    async fn get_app_resource_diagnostics(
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
        let diagnostics = platform
            .app_resource_diagnostics(id)
            .await
            .map_err(any_error)?;
        json_result(diagnostics)
    }

    /// Get unified dashboard summary for an application.
    #[tool(
        description = "Return everything about one app (`id`) in one call, as the app page of the panel shows it: the app, its latest and its running deployment, the state of its Compose services, resource diagnostics, metric points, a preview of the latest log lines, the log size and the uptime. Use it as the first look at an app. Read-only; any account without a proxy list."
    )]
    async fn get_app_dashboard(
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
        let summary = platform.app_dashboard(id).await.map_err(any_error)?;
        json_result(summary)
    }

    /// Delete the rotated container log files of an application.
    #[tool(
        description = "Delete the rotated container log files (`<id>-json.log.N`) of an app (`id`) to free disk space at once, and return the number of deleted files and bytes freed. The active log file stays, because Docker Engine stops serving `docker logs --tail` for a file emptied from outside; `max-size` caps it. The deleted lines are lost. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn vacuum_app_logs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let res = platform.vacuum_app_logs(id).await.map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::VacuumAppLogs)
            .id(id)
            .summary(format!(
                "Vacuumed container logs, freed {} bytes",
                res.freed_bytes
            ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(res)
    }

    /// Get environment variables of an application.
    #[tool(
        description = "List the environment variables of an app (`id`) as {key, value, secret}. A secret variable is returned without its value. Read-only, but it needs an admin account or an editor without a proxy list."
    )]
    async fn get_app_env(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let env = platform.env(id).await.map_err(any_error)?;
        json_result(env)
    }

    /// Update environment variables of an application.
    #[tool(
        description = "Replace the whole list of environment variables of an app (`id`) with `entries`, a list of {\"key\": \"FOO\", \"value\": \"bar\", \"secret\": false}. A variable missing from the list is deleted, so start from `get_app_env`. A secret variable sent without a value keeps its stored value. The containers get the new values only at the next deployment; call `deploy_app`. Until then `get_app` shows `deploy_needed: true`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_app_env(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateAppEnvParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let axum::Json(()) = crate::admin::platform::put_env(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(params.entries),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "updated": true }))
    }

    /// Generate cryptographically secure secrets for missing or placeholder environment variables of an application.
    #[tool(
        description = "Fill the empty or placeholder environment variables of an app (`id`) with random secrets (for example passwords and keys that a Compose template asks for). `save` (default true) stores them on the app; `overwrite` (default false) also replaces variables that already have a value. Returns the generated keys. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn generate_app_env_secrets(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<GenerateAppEnvSecretsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request = r3v3rs3_api::compose_env::GenerateAppEnvSecretsRequest {
            save: params.save.unwrap_or(true),
            overwrite: params.overwrite.unwrap_or(false),
        };
        let generated = crate::admin::platform::generate_app_env(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(generated.0)
    }

    /// Resolve an environment variable template (.env text or entries) and generate cryptographically secure secrets.
    #[tool(
        description = "Fill the empty or placeholder values of an environment template with random secrets and return the result; nothing is stored. Give either `template` (the text of a .env file; the result comes back as text and as entries) or `entries` (a list of {key, value, secret}). `overwrite` (default false) also replaces values that are already set. Returns the filled template or entries and the names of the generated keys. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn resolve_compose_env_template(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ResolveComposeEnvParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let _ = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let overwrite = params.overwrite.unwrap_or(false);
        if let Some(template) = params.template {
            let (resolved, entries, generated_keys) =
                r3v3rs3_api::compose_env::resolve_env_template(
                    &template,
                    overwrite,
                    crate::admin::platform::generate_secret_for_key,
                );
            return json_result(r3v3rs3_api::compose_env::ResolveEnvTemplateResponse {
                template: resolved,
                generated_count: generated_keys.len(),
                generated_keys,
                entries,
            });
        }
        let mut entries: Vec<r3v3rs3_api::platform::EnvEntry> = params.entries.unwrap_or_default();
        let generated_keys = r3v3rs3_api::compose_env::resolve_env_entries(
            &mut entries,
            overwrite,
            crate::admin::platform::generate_secret_for_key,
        );
        json_result(r3v3rs3_api::compose_env::ResolveEnvTemplateResponse {
            template: String::new(),
            generated_count: generated_keys.len(),
            generated_keys,
            entries,
        })
    }

    /// Check registry for updated container image.
    #[tool(
        description = "Ask the container registry whether the image tag of an image app (`id`) points to a newer digest than the running one. When the app has auto-deploy on and an update is found, a deployment starts. Returns the result of the check. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn check_app_update(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let status = crate::admin::platform::check_app_update(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(status.0)
    }

    /// List scheduled commands and cron tasks configured for an application.
    #[tool(
        description = "List the scheduled commands of an app (`id`) with their id, name, cron schedule, shell command, enabled flag, and the time, status and output of the last run. Read-only; any account without a proxy list."
    )]
    async fn list_app_scheduled_commands(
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
        let list = platform.scheduled_commands(id).await.map_err(any_error)?;
        json_result(list)
    }

    /// Add a new scheduled cron command to an application.
    #[tool(
        description = "Add a command that runs on a schedule inside the running container of an app: `app_id`, `name`, `schedule` (cron syntax, for example `0 3 * * *` or `@daily`), `command` (a shell command) and `enabled` (default true). Returns the new command with its id. Needs a token with the edit scope and an admin account."
    )]
    async fn create_app_scheduled_command(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddAppScheduledCommandParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.app_id)?;
        let request = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: params.name,
            schedule: params.schedule,
            command: params.command,
            enabled: params.enabled.unwrap_or(true),
        };
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let cmd = platform
            .add_scheduled_command(id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateAppScheduledCommand)
            .id(id)
            .summary(&cmd.name);
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(cmd)
    }

    /// Update an existing scheduled cron command of an application.
    #[tool(
        description = "Replace a scheduled command (`app_id`, `command_id`) with a new `name`, `schedule`, `command` and `enabled`; all of `name`, `schedule` and `command` are required, and an omitted `enabled` turns the command on. Returns the updated command. Needs a token with the edit scope and an admin account."
    )]
    async fn update_app_scheduled_command(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateAppScheduledCommandParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.app_id)?;
        let cmd_id: ShortId = parse_id(&params.command_id)?;
        let request = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: params.name,
            schedule: params.schedule,
            command: params.command,
            enabled: params.enabled.unwrap_or(true),
        };
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let cmd = platform
            .update_scheduled_command(id, cmd_id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdateAppScheduledCommand)
            .id(id)
            .summary(&cmd.name);
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(cmd)
    }

    /// Delete a scheduled command from an application.
    #[tool(
        description = "Delete a scheduled command (`app_id`, `command_id`); it no longer runs. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_app_scheduled_command(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppCommandTargetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.app_id)?;
        let cmd_id: ShortId = parse_id(&params.command_id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        platform
            .delete_scheduled_command(id, cmd_id)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::DeleteAppScheduledCommand)
            .id(id)
            .summary(cmd_id.to_string());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(json!({ "deleted": true }))
    }

    /// Run a scheduled command immediately inside the running container of an application.
    #[tool(
        description = "Run a scheduled command (`app_id`, `command_id`) once, now, inside the running container of the app, and return whether it succeeded, its status, its output and its duration. Its schedule does not change. Needs a token with the edit scope and an admin account."
    )]
    async fn run_app_scheduled_command(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppCommandTargetParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.app_id)?;
        let cmd_id: ShortId = parse_id(&params.command_id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let result = platform
            .execute_scheduled_command(id, cmd_id)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::RunAppScheduledCommand)
            .id(id)
            .summary(cmd_id.to_string());
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(result)
    }

    /// List a directory inside a volume of an app.
    #[tool(
        description = "List the entries of the directory `path` inside a volume of the running app `id`: name, kind, size and modification time. Needs an admin account."
    )]
    async fn list_app_files(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let (id, query) = params.query()?;
        let entries = crate::admin::app_files::list(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(entries.0)
    }

    /// Read a small text file inside a volume of an app.
    #[tool(
        description = "Return the content of the text file `path` inside a volume of the running app `id`. Only UTF-8 files up to 1 MiB are returned; the CLI command `r3 app files download` saves any file. Needs an admin account."
    )]
    async fn download_app_file(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let (id, query) = params.query()?;
        let file = crate::admin::app_files::open(&self.state, &caller, id, &query)
            .await
            .map_err(any_error)?;
        if file.size > MAX_TOOL_FILE as u64 {
            return Err(too_large(MAX_TOOL_FILE));
        }
        let response = crate::admin::app_files::respond(file, &query.path)
            .await
            .map_err(any_error)?;
        let text = small_text(response, MAX_TOOL_FILE).await?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    /// Write a small text file inside a volume of an app.
    #[tool(
        description = "Write `content` (UTF-8 text, at most 1 MiB) into the file `path` inside a writable volume of the running app `id`, replacing the file. The CLI command `r3 app files upload` writes any file. Needs a token with the edit scope and an admin account."
    )]
    async fn upload_app_file(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UploadAppFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        if params.content.len() > MAX_TOOL_FILE {
            return Err(ErrorData::invalid_params(
                "content is larger than 1 MiB; use `r3 app files upload`",
                None,
            ));
        }
        let id: ShortId = parse_id(&params.id)?;
        let query = r3v3rs3_api::platform::FilePathQuery { path: params.path };
        let axum::Json(()) = crate::admin::app_files::upload(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::extract::Query(query),
            axum::body::Body::from(params.content),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "written": true }))
    }

    /// Delete a file or directory inside a volume of an app.
    #[tool(
        description = "Delete the file or directory `path` inside a writable volume of the running app `id`. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_app_file(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppFileParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let (id, query) = params.query()?;
        let axum::Json(()) = crate::admin::app_files::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(serde_json::json!({ "deleted": true }))
    }

    /// Read the CPU and memory history of an app.
    #[tool(
        description = "Show the CPU, memory and network history of the app `id` over the last `hours` (1 to 24, default 6). Read-only; any account can call it."
    )]
    async fn get_app_metrics(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AppMetricsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let query = r3v3rs3_api::platform::MetricsQuery {
            hours: params.hours,
        };
        let points = crate::admin::platform::get_app_metrics(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(points.0)
    }

    /// Read the state of each service of a Compose app.
    #[tool(
        description = "Show the state, health and ports of each service of the Compose app `id`. Read-only; any account can call it."
    )]
    async fn get_app_services(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let services = crate::admin::platform::get_services(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(services.0)
    }

    /// Read the service graph of a Compose app.
    #[tool(
        description = "Show the services of the Compose app `id` with their dependencies, networks and volumes. Read-only; any account can call it."
    )]
    async fn get_app_topology(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let topology = crate::admin::platform::get_topology(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(topology.0)
    }

    /// Move an App Store app to the newer catalog entry.
    #[tool(
        description = "Update the app `id`, installed from the App Store, to the image of its newer catalog entry (see `catalog_update` in `list_apps`), and return the app. Deploy it afterwards with `deploy_app`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn upgrade_app_catalog(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::upgrade_app_catalog(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Set the Git token that clones a private repository.
    #[tool(
        description = "Set the access `token` that clones the private repository of the Git or Compose app `id` without a Git connection. The token is sealed and never returned. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_app_git_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<GitTokenParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request = r3v3rs3_api::platform::GitTokenRequest {
            token: params.token,
        };
        let app = crate::admin::platform::put_git_token(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Remove the Git token of an app.
    #[tool(
        description = "Remove the stored Git access token of the app `id`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_app_git_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::delete_git_token(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Create a new push webhook secret for an app.
    #[tool(
        description = "Create a new push webhook secret for the app `id` and return it with the webhook URL. The secret is shown only in this answer; the old one stops working. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_app_webhook_secret(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let secret = crate::admin::platform::new_webhook_secret(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(secret.0)
    }

    /// Remove the push webhook secret of an app.
    #[tool(
        description = "Remove the push webhook secret of the app `id`; pushes no longer deploy it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_app_webhook_secret(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::delete_webhook_secret(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }

    /// Install the push webhook in the Git provider.
    #[tool(
        description = "Install the push webhook of the app `id` in its repository through the app's Git connection, so a push deploys it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn install_app_hook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let app = crate::admin::platform::install_hook(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(app.0)
    }
}
