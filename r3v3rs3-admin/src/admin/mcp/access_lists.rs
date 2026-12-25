//! Access lists.

use crate::admin::mcp::*;
use crate::server::rpc::access_lists::{
    AddAccessList, DeleteAccessList, GetAccessLists, UpdateAccessList,
};

/// The `{ "list": {...} }` argument of `create_access_list`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddAccessListParams {
    /// The access control list configuration.
    pub list: r3v3rs3_api::access_list::AccessList,
}

/// The `{ "entry": {...} }` argument of `update_access_list`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateAccessListParams {
    /// The access list entry with its id and configuration.
    pub entry: r3v3rs3_api::access_list::AccessListEntry,
}

#[tool_router(router = access_lists_router, vis = "pub(super)")]
impl McpServer {
    /// List all access control lists.
    #[tool(
        description = "List every access list with its id, name, IP filter (`allow` and `deny` CIDR blocks, `allow_countries` and `deny_countries` ISO codes; deny wins) and authentication policy. An access list is a reusable rule set that HTTP proxies and routes reference by id through their `access_list` field. Secrets of its users and tokens are not returned. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_access_lists(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let lists: Vec<r3v3rs3_api::access_list::AccessListEntry> = *self
            .state
            .call(&caller, GetAccessLists)
            .await
            .map_err(tool_error)?;
        json_result(lists)
    }

    /// Get one access control list.
    #[tool(
        description = "Show one access list by `id` (from `list_access_lists`): its name, IP filter and authentication policy. Secrets of its users and tokens are not returned. An unknown id is not found. Read-only; any account can call it."
    )]
    async fn get_access_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let entry = crate::admin::access_lists::get(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(parse_id(&params.id)?),
        )
        .await
        .map_err(any_error)?;
        json_result(entry.0)
    }

    /// Create an access control list.
    #[tool(
        description = "Create an access list. `list` is the body of POST /api/access_lists: `name`, `ip_filter` and `auth`. Reference the new list from an HTTP proxy or route with its `access_list` field (read the id with `list_access_lists`). Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn create_access_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddAccessListParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let list: r3v3rs3_api::access_list::AccessList = params.list;
        self.state
            .call(&caller, AddAccessList { list })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "created": true }))
    }

    /// Update an access control list.
    #[tool(
        description = "Replace the whole content of an access list. `entry` is the list with its `id` and new `name`, `ip_filter` and `auth`; start from `list_access_lists`, because omitted fields fall back to their defaults. A user or a token sent without a new secret keeps its stored hash. Every proxy that references the list uses the new rules at once. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_access_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateAccessListParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let entry: r3v3rs3_api::access_list::AccessListEntry = params.entry;
        self.state
            .call(&caller, UpdateAccessList { entry })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "updated": true }))
    }

    /// Delete an access control list.
    #[tool(
        description = "Delete an access list by its `id`. It is refused with `access_list_in_use` while a proxy or route references it; remove the reference first. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_access_list(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, DeleteAccessList { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }
}
