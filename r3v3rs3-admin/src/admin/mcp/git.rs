//! Git connections, GitHub Apps and the repositories that they reach.

use crate::admin::mcp::*;

/// The arguments of `create_git_connection`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddGitConnectionParams {
    /// Distinct identifier name for the connection (e.g. "github-org", "company-gitlab").
    pub name: String,
    /// Git provider type: "gitlab" or "gitea". A GitHub connection is created as a GitHub App in the panel.
    pub provider: String,
    /// Base URL of a self-hosted provider (e.g. "https://gitlab.example.com"). Required for Gitea; GitLab defaults to https://gitlab.com.
    pub url: Option<String>,
    /// Client ID of the OAuth application.
    pub client_id: String,
    /// Client secret of the OAuth application.
    pub client_secret: String,
}

/// The arguments of `list_git_repositories`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListGitRepositoriesParams {
    /// Connection ID to query repositories from.
    pub id: String,
    /// Optional search substring to filter repository names.
    pub search: Option<String>,
    /// Optional page number starting from 1.
    pub page: Option<u32>,
}

/// The arguments of `list_git_branches`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListGitBranchesParams {
    /// Connection ID that has access to the repository.
    pub id: String,
    /// Full repository name in "owner/repo" format.
    pub repository: String,
}

#[tool_router(router = git_router, vis = "pub(super)")]
impl McpServer {
    /// Replace a Git connection.
    #[tool(
        description = "Replace the Git connection `id`. `request` is the body of PUT /api/git/connections/{id}: `name`, `provider` (`gitlab` or `gitea`), `url`, `client_id` and, only when it changes, `client_secret`. The secret is never returned. Needs a token with the edit scope and an admin account."
    )]
    async fn update_git_connection(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::git_connection::GitConnectionRequest = json_arg(params.request)?;
        let entry = crate::admin::git::update_connection(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Start the OAuth authorization of a Git connection.
    #[tool(
        description = "Start the OAuth authorization of the Git connection `id`: returns the provider URL that an account opens in a browser to grant access. `request` holds `redirect_uri`, the `/oauth/git/callback` URL of this panel. Needs a token with the edit scope and an admin account."
    )]
    async fn authorize_git_connection(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::git_connection::AuthorizeRequest = json_arg(params.request)?;
        let answer = crate::admin::git::authorize_connection(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// Create the manifest form of a private GitHub App.
    #[tool(
        description = "Create the manifest form that registers a private GitHub App for this panel. `request` holds `name`, `redirect_uri` (the `/oauth/git/callback` URL of this panel), optional `organization` and, for GitHub Enterprise, `url`. Open the returned form in a browser to finish the registration on GitHub. Needs a token with the edit scope and an admin account."
    )]
    async fn create_github_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::git_connection::GithubAppRequest = json_arg(params.request)?;
        let form = crate::admin::git::create_github_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(form.0)
    }

    /// Read the installation of a GitHub App connection.
    #[tool(
        description = "Read the installation of the GitHub App connection `id` from GitHub after the app was installed on an account or organization, and store it. Refused for GitLab and Gitea connections. Needs a token with the edit scope and an admin account."
    )]
    async fn install_github_app(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let entry = crate::admin::git::install_github_app(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// List all configured Git provider connections.
    #[tool(
        description = "List the Git provider connections (GitHub App, GitLab and Gitea OAuth apps) with their id, name, provider, URL, client id, status (`not_connected`, `connected` or `expired`) and the connected account. Secrets and tokens are never returned. An app clones private repositories through its `connection`. Takes no arguments. Read-only, but it needs an admin account or an editor without a proxy list."
    )]
    async fn list_git_connections(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let connections = platform.git_connections().await.map_err(any_error)?;
        json_result(connections)
    }

    /// Get details of a Git provider connection by id.
    #[tool(
        description = "Show one Git provider connection by its `id`: name, provider, URL, client id, status and connected account, without secrets or tokens. Read-only, but it needs an admin account or an editor without a proxy list."
    )]
    async fn get_git_connection(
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
        let entry = platform.git_connection(id).await.map_err(any_error)?;
        json_result(entry)
    }

    /// Add a new Git provider connection (GitHub, GitLab, Gitea). Needs the edit scope.
    #[tool(
        description = "Add a GitLab or Gitea connection from an OAuth application that you registered at the provider: `name`, `provider` (`gitlab` or `gitea`), `url` (required for Gitea and for a self-hosted GitLab; gitlab.com without it), `client_id` and `client_secret`. A GitHub connection cannot be added here; it is created as a GitHub App from the panel. The new connection has the status `not_connected` until an account authorizes it in the panel. Needs a token with the edit scope and an admin account."
    )]
    async fn create_git_connection(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddGitConnectionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let name: r3v3rs3_api::container::AppName = params.name.parse().map_err(any_error)?;
        let provider: r3v3rs3_api::git_connection::GitProvider =
            params.provider.parse().map_err(any_error)?;
        let url = match params.url {
            Some(u) => Some(
                u.parse::<r3v3rs3_api::git_connection::ProviderUrl>()
                    .map_err(any_error)?,
            ),
            None => None,
        };
        let request = r3v3rs3_api::git_connection::GitConnectionRequest {
            name,
            provider,
            url,
            client_id: params.client_id,
            client_secret: Some(params.client_secret),
        };
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform
            .add_git_connection(request, crate::clock::unix_ms())
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateGitConnection)
            .id(entry.id)
            .summary(format!("{} ({})", entry.name, entry.provider.as_str()));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(entry)
    }

    /// Delete a Git provider connection with its saved tokens. Needs the edit scope.
    #[tool(
        description = "Delete a Git provider connection by its `id` with its stored secret and tokens. It is refused while an app clones through it (`git_connection_in_use`); move or delete those apps first. A GitHub App stays registered on GitHub. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_git_connection(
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
        let entry = platform
            .delete_git_connection(id)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::DeleteGitConnection)
            .id(id)
            .summary(format!("{} ({})", entry.name, entry.provider.as_str()));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(json!({ "deleted": true }))
    }

    /// List repositories accessible via a Git provider connection.
    #[tool(
        description = "List the repositories that a connected Git provider connection (`id`) can read, as the provider returns them. `search` filters by name, `page` (from 1) pages through long lists. Use a result as the repository of a Git app. Read-only, but it needs an admin account or an editor without a proxy list."
    )]
    async fn list_git_repositories(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ListGitRepositoriesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let query = r3v3rs3_api::git_connection::RepositoryQuery {
            search: params.search,
            page: params.page,
        };
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let repos = platform
            .git_repositories(id, &query)
            .await
            .map_err(any_error)?;
        json_result(repos)
    }

    /// List branches of a repository accessible via a Git provider connection.
    #[tool(
        description = "List the branches of one repository (`repository` as `owner/name`) through a connected Git provider connection (`id`). Use a result as the `branch` of a Git app. Read-only, but it needs an admin account or an editor without a proxy list."
    )]
    async fn list_git_branches(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<ListGitBranchesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let repo: r3v3rs3_api::git_connection::RepoName =
            params.repository.parse().map_err(any_error)?;
        let platform = self
            .state
            .platform(&caller, Permission::Edit)
            .await
            .map_err(any_error)?;
        let branches = platform.git_branches(id, &repo).await.map_err(any_error)?;
        json_result(branches)
    }
}
