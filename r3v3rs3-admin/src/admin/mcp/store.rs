//! The app store catalog.

use crate::admin::mcp::*;

/// The arguments of `install_store_app`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct InstallStoreAppParams {
    /// The catalog ID of the app to install (e.g. "vaultwarden", "uptime-kuma", "plausible").
    pub app_id: String,
    /// Optional custom name for the deployed application. Defaults to the catalog id.
    pub name: Option<String>,
    /// Optional target node id where the app should be installed. Defaults to "local".
    pub target: Option<String>,
    /// Optional domains to route to this app.
    pub domains: Option<Vec<String>>,
    /// Optional listener port names or ids to expose the app on (e.g. ["http", "https"]).
    pub ports: Option<Vec<String>>,
}

/// Constructs an AppRequest from a catalog store app and user parameters.
fn build_store_app_request(
    store_app: &r3v3rs3_api::store::StoreApp,
    params: &InstallStoreAppParams,
) -> Result<r3v3rs3_api::platform::AppRequest, ErrorData> {
    use r3v3rs3_api::container::{AppName, ServiceName};
    use r3v3rs3_api::git::GitRef;
    use r3v3rs3_api::platform::{AppSource, AppSpec, LOCAL_TARGET};
    use r3v3rs3_api::subject_name::SubjectName;

    let name_str = params.name.as_deref().unwrap_or(&store_app.id);
    let name: AppName = name_str
        .parse()
        .map_err(|e: Error| ErrorData::invalid_params(e.to_string(), None))?;
    let target_str = params.target.as_deref().unwrap_or(LOCAL_TARGET);
    let target: ShortId = target_str
        .parse()
        .map_err(|e: Error| ErrorData::invalid_params(e.to_string(), None))?;

    let domains: Vec<SubjectName> = parse_values(params.domains.iter().flatten())?;

    let source = if store_app.is_compose() {
        let service: ServiceName = store_app
            .service
            .as_deref()
            .unwrap_or("web")
            .parse()
            .map_err(|e: Error| ErrorData::invalid_params(e.to_string(), None))?;
        AppSource::Compose {
            repository: parse_optional_value(store_app.repository.as_deref())?,
            branch: parse_optional_value(store_app.branch.as_deref())?.unwrap_or_else(GitRef::main),
            file: parse_optional_value(store_app.file.as_deref())?,
            service,
            connection: None,
            compose_yaml: None,
        }
    } else {
        let image = store_app
            .image
            .as_deref()
            .unwrap_or_default()
            .parse()
            .map_err(|e: Error| ErrorData::invalid_params(e.to_string(), None))?;
        AppSource::Image { image }
    };

    let spec = AppSpec {
        source,
        port: store_app.port,
        domains,
        canonical_domain: None,
        ports: params.ports.clone().unwrap_or_default(),
        health_check_path: store_app.health_check_path.clone(),
        volumes: Vec::new(),
        restart: Default::default(),
        limits: Default::default(),
        host_port: None,
        database: None,
        uses_database: None,
        replica_of: None,
        auto_deploy: false,
        require_approval: false,
        deploy_window: None,
        tag_trigger: None,
        watch_paths: Vec::new(),
        host_ports: Vec::new(),
        store_app_id: Some(store_app.id.clone()),
        targets: Vec::new(),
        load_balancing: None,
        alert_rules: None,
        sticky: None,
        git_config: None,
        env_groups: Vec::new(),
        preview: None,
        preview_of: None,
        buildkit: None,
        bot_blocker: false,
        grpc_web: false,
        frame_protection: true,
        compression: true,
        project_id: None,
        environment_id: None,
        lifecycle_hooks: None,
        request_timeout: None,
    };

    Ok(r3v3rs3_api::platform::AppRequest { name, target, spec })
}

#[tool_router(router = store_router, vis = "pub(super)")]
impl McpServer {
    /// View the App Store catalog.
    #[tool(
        description = "Show the App Store catalog: every one-click app with its catalog id, name, description, category, image or Compose source, container port and the environment template a Compose app asks for. Pass a catalog id to `install_store_app`. Takes no arguments. Read-only; an account with a proxy list gets no access."
    )]
    async fn get_store(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        caller_of(&parts)?
            .authorize_platform(crate::accounts::Permission::Read)
            .map_err(any_error)?;
        let response = crate::appstore::response();
        json_result(response)
    }

    /// Refresh the App Store catalog.
    #[tool(
        description = "Download the App Store catalog from the r3v3rs3-apps repository now and install it, instead of waiting for the daily refresh. Takes no arguments. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn refresh_store(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        // The admin handler checks the role and writes the audit record; the tool answers with a
        // short confirmation instead of the whole catalog.
        let _catalog = crate::admin::store::refresh(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "refreshed": true }))
    }

    /// Install and deploy an application directly from the App Store.
    #[tool(
        description = "Create an app from an App Store entry and start its first deployment in one step. `app_id` is the catalog id from `get_store`; `name` defaults to the catalog id, `target` to `local`; `domains` and `ports` (listener port names or ids) set the routing. A Compose app whose environment template needs values should instead be created, given its variables with `update_app_env` or `generate_app_env_secrets`, and then deployed. Returns the app and the queued deployment. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn install_store_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<InstallStoreAppParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let catalog = crate::appstore::state().catalog.clone();
        let store_app = catalog
            .apps
            .iter()
            .find(|a| a.id == params.app_id)
            .cloned()
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("app {} not found in store catalog", params.app_id),
                    None,
                )
            })?;
        let request = build_store_app_request(&store_app, &params)?;
        let axum::Json(app) = crate::admin::platform::add_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller.clone()),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        let axum::Json(deployment) = crate::admin::platform::deploy_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(app.id),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({
            "installed": true,
            "app": app,
            "deployment": deployment,
        }))
    }
}
