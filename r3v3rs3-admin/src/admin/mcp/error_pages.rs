//! The themes of the error pages.

use crate::admin::mcp::*;

/// The arguments of `create_error_page_theme`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddErrorPageThemeParams {
    /// Human-friendly display name of the theme.
    pub name: String,
    /// Optional description of the theme design or purpose.
    pub description: Option<String>,
    /// List of custom error pages mapped by HTTP status code (JSON array of {status, body}).
    pub pages: Option<Vec<r3v3rs3_api::proxy::CustomErrorPage>>,
}

/// The arguments of `update_error_page_theme`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateErrorPageThemeParams {
    /// Unique identifier of the error page theme.
    pub id: String,
    /// Human-friendly display name of the theme.
    pub name: Option<String>,
    /// Optional description of the theme design or purpose.
    pub description: Option<String>,
    /// List of custom error pages mapped by HTTP status code (JSON array of {status, body}).
    pub pages: Option<Vec<r3v3rs3_api::proxy::CustomErrorPage>>,
}

/// A theme without the HTML of its pages: each page gives its status code and body size.
fn theme_summary(theme: &r3v3rs3_api::error_page_theme::ErrorPageTheme) -> serde_json::Value {
    let pages: Vec<_> = theme
        .pages
        .iter()
        .map(|page| json!({ "status": page.status, "body_bytes": page.body.len() }))
        .collect();
    json!({
        "id": theme.id,
        "name": theme.name,
        "description": theme.description,
        "pages": pages,
    })
}

#[tool_router(router = error_pages_router, vis = "pub(super)")]
impl McpServer {
    /// List all error page themes.
    #[tool(
        description = "List every error page theme with its id, name, description and, for each custom page, its HTTP status code and the size of its body in bytes. The HTML of the pages is left out, because a built-in theme holds tens of KB of it; read it with `get_error_page_theme`. An HTTP proxy shows the pages of the theme set in its `error_page_theme` field instead of the built-in error pages. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_error_page_themes(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let themes: Vec<r3v3rs3_api::error_page_theme::ErrorPageTheme> = *self
            .state
            .call(
                &caller,
                crate::server::rpc::error_page_themes::GetErrorPageThemes,
            )
            .await
            .map_err(tool_error)?;
        json_result(themes.iter().map(theme_summary).collect::<Vec<_>>())
    }

    /// Get an error page theme by id.
    #[tool(
        description = "Show one error page theme by its `id`: name, description and every page with its HTTP status code and HTML body. Read-only; any account can call it."
    )]
    async fn get_error_page_theme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let theme: r3v3rs3_api::error_page_theme::ErrorPageTheme = *self
            .state
            .call(
                &caller,
                crate::server::rpc::error_page_themes::GetErrorPageTheme { id },
            )
            .await
            .map_err(tool_error)?;
        json_result(theme)
    }

    /// Add a new error page theme.
    #[tool(
        description = "Create an error page theme from `name`, an optional `description` and `pages`, a list of {\"status\": <HTTP status code>, \"body\": \"<HTML>\"}. Returns the id of the new theme; set it as `error_page_theme` of an HTTP proxy to use it. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_error_page_theme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddErrorPageThemeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let pages = params.pages.unwrap_or_default();
        let theme = r3v3rs3_api::error_page_theme::ErrorPageTheme {
            id: ShortId::new(),
            name: params.name,
            description: params.description.unwrap_or_default(),
            pages,
        };
        let id: ShortId = *self
            .state
            .call(
                &caller,
                crate::server::rpc::error_page_themes::AddErrorPageTheme { theme },
            )
            .await
            .map_err(tool_error)?;
        json_result(json!({ "id": id.to_string(), "created": true }))
    }

    /// Update an existing error page theme.
    #[tool(
        description = "Change an error page theme by its `id`. Pass only the fields to change: `name`, `description`, or `pages` (which replaces the whole page list). Proxies that use the theme show the new pages at once. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_error_page_theme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateErrorPageThemeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let patch = crate::server::rpc::error_page_themes::PatchErrorPageTheme {
            id,
            patch: Box::new(move |theme| {
                if let Some(name) = params.name {
                    theme.name = name;
                }
                if let Some(desc) = params.description {
                    theme.description = desc;
                }
                if let Some(pages_val) = params.pages {
                    theme.pages = pages_val;
                }
                Ok(())
            }),
        };
        self.state.call(&caller, patch).await.map_err(tool_error)?;
        json_result(json!({ "id": id.to_string(), "updated": true }))
    }

    /// Delete an error page theme.
    #[tool(
        description = "Delete an error page theme by its `id`. It is refused with `error_page_theme_in_use` while an HTTP proxy uses the theme; remove it from those proxies first. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_error_page_theme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(
                &caller,
                crate::server::rpc::error_page_themes::DeleteErrorPageTheme { id },
            )
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Reset error page themes to default templates.
    #[tool(
        description = "Replace all error page themes with the built-in default themes and return them. Every custom theme and every change to a built-in theme is lost. Takes no arguments. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn reset_error_page_themes(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let themes: Vec<r3v3rs3_api::error_page_theme::ErrorPageTheme> = *self
            .state
            .call(
                &caller,
                crate::server::rpc::error_page_themes::ResetErrorPageThemes,
            )
            .await
            .map_err(tool_error)?;
        json_result(themes)
    }
}
