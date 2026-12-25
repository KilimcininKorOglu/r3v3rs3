//! The credentials of the DNS providers.

use crate::admin::mcp::*;
use crate::server::rpc::dns_credential::GetDnsCredentialList;

/// The argument of `create_dns_credential`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DnsCredentialParams {
    /// The body of POST /api/dns_credentials.
    pub request: r3v3rs3_api::acme::DnsCredentialRequest,
}

/// The arguments of `update_dns_credential`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateDnsCredentialParams {
    /// The id of the DNS credential.
    pub id: String,
    /// The new name and, optionally, new secrets.
    pub request: r3v3rs3_api::acme::DnsCredentialRequest,
}

#[tool_router(router = dns_router, vis = "pub(super)")]
impl McpServer {
    /// List configured DNS provider credentials.
    #[tool(
        description = "List the stored DNS provider credentials that `dns-01` ACME requests reference, with their id, name and provider (for example `cloudflare`). The API keys themselves are never returned. Pass an id from here as `dns_credential` in `create_acme`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_dns_credentials(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let list = self
            .state
            .call(&caller, GetDnsCredentialList)
            .await
            .map_err(tool_error)?;
        json_result(list)
    }

    /// Read one named DNS credential.
    #[tool(
        description = "Show one named DNS credential (`id` from `list_dns_credentials`): its name, provider and which fields are set. Secrets such as API tokens are never returned. Read-only; any account can call it."
    )]
    async fn get_dns_credential(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let info = crate::admin::dns_credentials::get(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(info.0)
    }

    /// Create a named DNS credential.
    #[tool(
        description = "Create a named DNS credential that ACME `dns-01` requests reference by id. `request` is the body of POST /api/dns_credentials: `name` and `dns_provider` (for example {\"provider\": \"cloudflare\", \"api_token\": \"...\"}). The secret is sealed and never returned. Needs a token with the edit scope and an admin account or an editor without a proxy list. Only an admin account may name a provider address inside the network of the server."
    )]
    async fn create_dns_credential(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<DnsCredentialParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let info = crate::admin::dns_credentials::add(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(params.request),
        )
        .await
        .map_err(any_error)?;
        json_result(info.0)
    }

    /// Rename a named DNS credential or replace its secrets.
    #[tool(
        description = "Change a named DNS credential (`id`). `request` holds the new `name` and, only when the secrets change, a new `dns_provider`; without `dns_provider` the stored secrets stay. Needs a token with the edit scope and an admin account or an editor without a proxy list. Only an admin account may name a provider address inside the network of the server."
    )]
    async fn update_dns_credential(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateDnsCredentialParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let _ = crate::admin::dns_credentials::put(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(params.request),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "updated": id.to_string() }))
    }

    /// Delete a named DNS credential.
    #[tool(
        description = "Delete a named DNS credential (`id`). It is refused while an ACME request references it. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_dns_credential(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let _ = crate::admin::dns_credentials::delete(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
        )
        .await
        .map_err(any_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }
}
