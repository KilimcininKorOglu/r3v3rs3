//! Accounts and API tokens.

use crate::admin::mcp::*;
use crate::server::rpc::accounts::{
    AddAccount, CreateApiToken, DeleteAccount, DeleteApiToken, GetAccountList, UpdateAccount,
};

/// The arguments of `create_account`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateAccountParams {
    /// Username for the account.
    pub username: String,
    /// Password for the account (minimum 8 characters).
    pub password: String,
    /// Role of the account: "admin", "editor", or "viewer" (default: "admin").
    pub role: Option<String>,
    /// Optional list of proxy IDs the account is restricted to.
    pub proxies: Option<Vec<String>>,
    /// Whether to enable TOTP two-factor authentication.
    pub totp: Option<bool>,
}

/// The arguments of `update_account`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateAccountParams {
    /// Username of the account to update.
    pub username: String,
    /// Role of the account: "admin", "editor", or "viewer".
    pub role: String,
    /// Optional new password. It also deletes the passkeys of the account. Omitted or empty keeps
    /// current password.
    pub password: Option<String>,
    /// Optional list of proxy IDs the account is restricted to.
    pub proxies: Option<Vec<String>>,
    /// The current password of your own account. Required when you change your own password.
    pub current_password: Option<String>,
    /// The TOTP code of your own account. Required with `current_password` when TOTP is on.
    pub totp_code: Option<String>,
}

/// The arguments of `delete_account`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DeleteAccountParams {
    /// Username of the account to delete.
    pub username: String,
}

/// The arguments of `create_token`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CreateAuthTokenParams {
    /// Descriptive label for the token (e.g. "CI Deploy Token").
    pub name: String,
    /// Token permission scope: "read" or "edit" (default: "read").
    pub scope: Option<String>,
}

#[tool_router(router = accounts_router, vis = "pub(super)")]
impl McpServer {
    /// List all configured user accounts and their roles.
    #[tool(
        description = "List the accounts of the panel with their user name, role (`admin`, `editor` or `viewer`), proxy list (an editor or viewer limited to some proxies), whether two-factor sign-in is on, and the names of its passkeys and API tokens (never the token values). Takes no arguments. Read-only; admin accounts only."
    )]
    async fn list_accounts(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let accounts = self
            .state
            .call(&caller, GetAccountList)
            .await
            .map_err(any_error)?;
        json_result(accounts)
    }

    /// Create a new user account. Needs the edit scope.
    #[tool(
        description = "Create a panel account: `username`, `password` (at least 8 characters), `role` (`admin`, `editor` or `viewer`; default `admin`), optional `proxies` (proxy ids that limit an editor or viewer to those proxies; not allowed for an admin) and `totp` (turn on two-factor sign-in). With `totp` the answer holds the TOTP secret for the authenticator app, shown only here. Needs a token with the edit scope and an admin account."
    )]
    async fn create_account(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateAccountParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let role = parse_optional_choice(
            "role",
            params.role.as_deref(),
            r3v3rs3_api::auth::Role::Admin,
        )?;
        let proxies = params.proxies.as_ref().map(parse_values).transpose()?;
        let username = params.username.clone();
        let account = r3v3rs3_api::auth::NewAccount {
            username: params.username,
            password: params.password,
            role,
            proxies,
            totp: params.totp.unwrap_or(false),
        };
        let res = self
            .state
            .call(&caller, AddAccount { account })
            .await
            .map_err(any_error)?;
        // Without TOTP the result has no fields, so the answer names the created account.
        let mut answer = serde_json::to_value(res)
            .map_err(|err| ErrorData::internal_error(err.to_string(), None))?;
        if let Some(fields) = answer.as_object_mut() {
            fields.insert("created".into(), username.into());
        }
        json_result(answer)
    }

    /// Update an existing user account. Needs the edit scope.
    #[tool(
        description = "Change an account (`username`): `role` (`admin`, `editor` or `viewer`) is required, `password` sets a new password (omitted or empty keeps it), `proxies` replaces the proxy list (omitted removes the limit; not allowed for an admin). A change of the role, the proxy list or the password ends the sessions of the account and disables its existing API and MCP tokens. A new password also deletes the passkeys of the account. A new password for your own account needs `current_password`, and `totp_code` when TOTP is on; ask the user for both and never guess them. You cannot take the admin role from your own account, and at least one admin must remain. Needs a token with the edit scope and an admin account."
    )]
    async fn update_account(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateAccountParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let role = parse_choice("role", &params.role)?;
        let proxies = params.proxies.as_ref().map(parse_values).transpose()?;
        let mut update = r3v3rs3_api::auth::AccountUpdate {
            role,
            proxies,
            password: params.password.filter(|password| !password.is_empty()),
            confirmation: r3v3rs3_api::auth::Reauthentication {
                current_password: params.current_password,
                totp_code: params.totp_code,
            },
        };
        let username = params.username;
        let reauthenticated =
            crate::admin::auth::reauthenticate_update(&self.state, &caller, &username, &mut update)
                .await
                .map_err(|refused| any_error(AppError::from(refused)))?;
        let method = UpdateAccount {
            actor: caller.username.clone(),
            username,
            update,
            reauthenticated,
        };
        self.state.call(&caller, method).await.map_err(any_error)?;
        json_result(json!({ "updated": true }))
    }

    /// Delete a user account. Needs the edit scope.
    #[tool(
        description = "Delete an account (`username`) with its API tokens; its sessions stop working. You cannot delete your own account, and at least one admin must remain. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_account(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DeleteAccountParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let method = DeleteAccount {
            actor: caller.username.clone(),
            username: params.username,
        };
        self.state.call(&caller, method).await.map_err(any_error)?;
        json_result(json!({ "deleted": true }))
    }

    /// List API tokens belonging to the current account.
    #[tool(
        description = "List the API tokens of the account that this MCP session signed in as, with their id, name, scope (`read` or `edit`) and creation time; the token values are never returned. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_tokens(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let accounts = self.state.accounts.borrow();
        let account = accounts.get(&caller.username).ok_or_else(|| {
            any_error(Error::AccountNotFound {
                username: caller.username.clone(),
            })
        })?;
        let tokens: Vec<r3v3rs3_api::auth::ApiTokenInfo> = account
            .tokens
            .iter()
            .map(|tok| r3v3rs3_api::auth::ApiTokenInfo {
                id: tok.id.clone(),
                name: tok.name.clone(),
                scope: tok.scope,
                created_at: tok.created_at,
            })
            .collect();
        json_result(tokens)
    }

    /// Create a persistent API token for the current account. Needs the edit scope.
    #[tool(
        description = "Create an API token for the account of this session, for scripts and the `r3` command line client: `name` labels it, `scope` is `read` (default; the token acts as a viewer) or `edit` (the token gets the role of the account). A viewer account can create only `read` tokens. The token value is returned once, in this answer only. Needs a token with the edit scope; any account can call it."
    )]
    async fn create_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CreateAuthTokenParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let scope = parse_optional_choice(
            "scope",
            params.scope.as_deref(),
            r3v3rs3_api::auth::TokenScope::Read,
        )?;
        if caller.role == r3v3rs3_api::auth::Role::Viewer
            && scope == r3v3rs3_api::auth::TokenScope::Edit
        {
            return Err(any_error(Error::Forbidden));
        }
        let result = self
            .state
            .call(
                &caller,
                CreateApiToken {
                    username: caller.username.clone(),
                    name: params.name,
                    scope,
                },
            )
            .await
            .map_err(any_error)?;
        json_result(result)
    }

    /// Delete an API token belonging to the current account. Needs the edit scope.
    #[tool(
        description = "Revoke one API token (`id` from `list_tokens`) of the account of this session; requests with it fail from now on. Needs a token with the edit scope; any account can call it."
    )]
    async fn delete_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        self.state
            .call(
                &caller,
                DeleteApiToken {
                    username: caller.username.clone(),
                    token_id: params.id,
                },
            )
            .await
            .map_err(any_error)?;
        json_result(json!({ "deleted": true }))
    }
}
