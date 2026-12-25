//! The Model Context Protocol server of the admin API.
//!
//! Every tool runs through the same RPC methods that the admin API handlers use, so the
//! permission checks, the proxy scopes and the audit log of the server apply unchanged. The
//! tools answer with pretty-printed JSON, because the schemas of the API types are larger than
//! a tool argument needs to be.
//!
//! Each topic has its own file with its tools and their arguments. This file holds the server
//! and what the topics share. A new topic adds its router to `McpServer::tool_router`.

mod access_lists;
mod accounts;
mod apps;
mod backups;
mod certs;
mod databases;
mod deployments;
mod disaster_recovery;
mod dns;
mod error_pages;
mod git;
mod grpc;
mod monitoring;
mod ports;
mod projects;
mod proxies;
mod registries;
mod security;
mod server;
mod store;
mod targets;
mod traffic;
mod webhooks;

use super::{AppError, AppState, McpScope};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use http::request::Parts;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use rmcp::ErrorData;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ErrorCode};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{tool, tool_handler, tool_router};
use serde_json::json;
use tracing::error;

pub use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
pub use rmcp::transport::streamable_http_server::tower::{
    StreamableHttpServerConfig, StreamableHttpService,
};

/// The tools that the MCP endpoint serves.
#[derive(Clone)]
pub struct McpServer {
    state: AppState,
    tool_router: rmcp::handler::server::router::tool::ToolRouter<McpServer>,
}

/// The `{ "id": "..." }` argument of the tools that address one resource.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct IdParams {
    /// The id of the resource (port, proxy, certificate, app, etc.).
    pub id: String,
}

/// A request body whose API type has no JSON schema; the tool checks it against the type.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct JsonRequestParams {
    /// The request body, as the matching REST endpoint takes it.
    pub request: serde_json::Map<String, serde_json::Value>,
}

/// The id of a resource and a request body whose API type has no JSON schema.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct IdJsonRequestParams {
    /// The id of the resource.
    pub id: String,
    /// The request body, as the matching REST endpoint takes it.
    pub request: serde_json::Map<String, serde_json::Value>,
}

/// Turns a JSON object argument into its API type; a mismatch is an invalid argument.
fn json_arg<T: serde::de::DeserializeOwned>(
    object: serde_json::Map<String, serde_json::Value>,
) -> Result<T, ErrorData> {
    serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|err| ErrorData::invalid_params(err.to_string(), None))
}

/// The caller of the request, which the Bearer middleware inserted.
fn caller_of(parts: &Parts) -> Result<Caller, ErrorData> {
    parts
        .extensions
        .get::<Caller>()
        .cloned()
        .ok_or_else(|| ErrorData::internal_error("the caller is missing", None))
}

/// The scope of the access token.
fn scope_of(parts: &Parts) -> Result<&str, ErrorData> {
    parts
        .extensions
        .get::<McpScope>()
        .map(|scope| scope.0.as_str())
        .ok_or_else(|| ErrorData::internal_error("the scope is missing", None))
}

/// Rejects a call whose token has no `edit` scope.
fn require_edit(parts: &Parts) -> Result<(), ErrorData> {
    if scope_of(parts)?
        .split_whitespace()
        .any(|scope| scope == "edit")
    {
        Ok(())
    } else {
        Err(ErrorData::invalid_params(
            "the access token has no edit scope, approve the client with the edit scope again",
            None,
        ))
    }
}

/// A failure of an operation as the answer of its tool.
trait ToolFailure {
    fn into_tool_error(self) -> ErrorData;
}

/// The text of the API errors is public. `data` carries the status and the error of the REST
/// API, so a client can tell the failures apart.
impl ToolFailure for Error {
    fn into_tool_error(self) -> ErrorData {
        let status = self.status_code();
        let code = match status {
            400 | 404 | 413 => ErrorCode::INVALID_PARAMS,
            401..=499 => ErrorCode::INVALID_REQUEST,
            _ => ErrorCode::INTERNAL_ERROR,
        };
        let data = json!({ "status": status, "error": self });
        ErrorData::new(code, self.to_string(), Some(data))
    }
}

/// An error without an API type goes to the log only, because its text can hold file paths,
/// database errors or the output of a program.
impl ToolFailure for anyhow::Error {
    fn into_tool_error(self) -> ErrorData {
        match self.downcast::<Error>() {
            Ok(err) => err.into_tool_error(),
            Err(err) => {
                error!("an MCP tool failed: {err:#}");
                ErrorData::internal_error("Internal server error", Some(json!({ "status": 500 })))
            }
        }
    }
}

impl ToolFailure for AppError {
    fn into_tool_error(self) -> ErrorData {
        match self {
            AppError::NotFound => {
                ErrorData::invalid_params("not found", Some(json!({ "status": 404 })))
            }
            AppError::BadRequest(reason) => {
                ErrorData::invalid_params(reason, Some(json!({ "status": 400 })))
            }
            AppError::Anyhow(err) => err.into_tool_error(),
            AppError::R3v3rs3(err) | AppError::RetryAfter(err, _) => err.into_tool_error(),
        }
    }
}

/// The error of an RPC method as a tool error.
fn tool_error(err: Error) -> ErrorData {
    err.into_tool_error()
}

/// The largest response body a tool reads from a handler that answers with raw bytes.
const MAX_TOOL_BODY: usize = 16 * 1024 * 1024;

/// The body of a raw handler response as text.
async fn response_text(response: axum::response::Response) -> Result<String, ErrorData> {
    small_text(response, MAX_TOOL_BODY).await
}

/// The body of a raw handler response as UTF-8 text of at most `limit` bytes.
async fn small_text(response: axum::response::Response, limit: usize) -> Result<String, ErrorData> {
    let bytes = axum::body::to_bytes(response.into_body(), limit)
        .await
        .map_err(|_| too_large(limit))?;
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        ErrorData::invalid_params(
            "the content is not UTF-8 text; use the CLI to download it",
            None,
        )
    })
}

fn too_large(limit: usize) -> ErrorData {
    ErrorData::invalid_params(
        format!("the content is larger than {limit} bytes; use the CLI to download it"),
        None,
    )
}

/// Parses an id string into a typed ShortId.
fn parse_id(id: &str) -> Result<ShortId, ErrorData> {
    id.parse()
        .map_err(|err: Error| ErrorData::invalid_params(err.to_string(), None))
}

/// Parses a snake_case choice of a tool argument, such as a role or a mode. An unknown value is
/// an error, never a fallback to another choice.
fn parse_choice<T: serde::de::DeserializeOwned>(field: &str, value: &str) -> Result<T, ErrorData> {
    serde_json::from_value(serde_json::Value::String(value.to_string()))
        .map_err(|_| ErrorData::invalid_params(format!("unknown {field} `{value}`"), None))
}

/// Parses an optional choice; an omitted argument takes `default`.
fn parse_optional_choice<T: serde::de::DeserializeOwned>(
    field: &str,
    value: Option<&str>,
    default: T,
) -> Result<T, ErrorData> {
    value.map_or(Ok(default), |value| parse_choice(field, value))
}

/// Parses every value of a tool argument; an invalid value is an error, never dropped.
fn parse_values<T, C>(values: impl IntoIterator<Item = impl AsRef<str>>) -> Result<C, ErrorData>
where
    T: std::str::FromStr<Err = Error>,
    C: FromIterator<T>,
{
    values
        .into_iter()
        .map(|value| {
            value
                .as_ref()
                .parse()
                .map_err(|err: Error| ErrorData::invalid_params(err.to_string(), None))
        })
        .collect()
}

/// Parses an optional value; an invalid value is an error, never `None`.
fn parse_optional_value<T: std::str::FromStr<Err = Error>>(
    value: Option<&str>,
) -> Result<Option<T>, ErrorData> {
    value
        .map(|value| {
            value
                .parse()
                .map_err(|err: Error| ErrorData::invalid_params(err.to_string(), None))
        })
        .transpose()
}

/// The error of a platform call or of an API handler as a tool error.
fn any_error(err: impl ToolFailure) -> ErrorData {
    err.into_tool_error()
}

/// The text result of a tool, as pretty JSON.
fn json_result(value: impl serde::Serialize) -> Result<CallToolResult, ErrorData> {
    let text = serde_json::to_string_pretty(&value)
        .map_err(|err| ErrorData::internal_error(err.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

impl McpServer {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            tool_router: Self::tool_router(),
        }
    }

    /// The tools of every topic.
    fn tool_router() -> rmcp::handler::server::router::tool::ToolRouter<Self> {
        Self::access_lists_router()
            + Self::accounts_router()
            + Self::apps_router()
            + Self::backups_router()
            + Self::certs_router()
            + Self::databases_router()
            + Self::deployments_router()
            + Self::disaster_recovery_router()
            + Self::dns_router()
            + Self::error_pages_router()
            + Self::git_router()
            + Self::grpc_router()
            + Self::monitoring_router()
            + Self::ports_router()
            + Self::projects_router()
            + Self::proxies_router()
            + Self::registries_router()
            + Self::security_router()
            + Self::server_router()
            + Self::store_router()
            + Self::targets_router()
            + Self::traffic_router()
            + Self::webhooks_router()
    }
}

#[tool_handler(router = self.tool_router)]
impl rmcp::ServerHandler for McpServer {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::from_build_env())
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        announce_call(&request.name, &context).await;
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }
}

/// Sends one notification before a tool runs. A stateless MCP request sends its response
/// headers only with the first message of the handler, and a deployment, a backup or a PITR
/// restore runs for minutes: a reverse proxy in front of the panel ends such a request once its
/// request timeout passes without headers (60 s by default). The notification starts the event
/// stream at once, and the transport then keeps it open with its keep-alive. The notification is
/// a progress one, so it goes only to a client that sent a progress token (MCP clients such as
/// Claude Code send one with every call); log messages are deprecated by the protocol. A
/// notification that cannot be sent only loses the early start, so the tool runs anyway.
async fn announce_call(tool: &str, context: &RequestContext<RoleServer>) {
    let Some(token) = context.meta.get_progress_token() else {
        return;
    };
    let param = rmcp::model::ProgressNotificationParam::new(token, 0.0)
        .with_message(format!("{tool} started"));
    if let Err(err) = context.peer.notify_progress(param).await {
        tracing::warn!(tool, %err, "the start notification of an MCP tool was not sent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The requirement: the client of a tool learns as little about an internal failure as a REST
    /// client does. The text can name files, tables or the output of a program.
    #[test]
    fn a_tool_hides_the_text_of_an_internal_failure() -> anyhow::Result<()> {
        let internal = || anyhow::anyhow!("no such table: apps").context("/etc/r3v3rs3/r3v3rs3.db");
        for err in [any_error(internal()), any_error(AppError::from(internal()))] {
            let answer = serde_json::to_value(err)?;
            assert_eq!(answer["code"], -32603, "{answer}");
            let text = answer.to_string();
            assert!(!text.contains("apps") && !text.contains("/etc"), "{text}");
        }
        Ok(())
    }

    /// JSON-RPC 2.0 section 5.1: -32603 is an internal error of the server, -32602 names invalid
    /// parameters and -32600 an invalid request. The caller of a tool can correct the last two.
    #[test]
    fn a_tool_error_tells_whose_fault_it_is_and_keeps_its_name() -> anyhow::Result<()> {
        let missing = || Error::IdNotFound { id: "abc".into() };
        let cases = [
            (any_error(missing()), -32602, "id_not_found", 404),
            (
                any_error(AppError::from(missing())),
                -32602,
                "id_not_found",
                404,
            ),
            (
                any_error(anyhow::Error::from(missing())),
                -32602,
                "id_not_found",
                404,
            ),
            (tool_error(Error::Forbidden), -32600, "forbidden", 403),
            (
                tool_error(Error::FailedToSaveConfig),
                -32603,
                "failed_to_save_config",
                500,
            ),
        ];
        for (err, code, name, status) in cases {
            let answer = serde_json::to_value(err)?;
            assert_eq!(answer["code"], code, "{answer}");
            assert_eq!(answer["data"]["error"]["message"], name, "{answer}");
            assert_eq!(answer["data"]["status"], status, "{answer}");
        }
        Ok(())
    }
}
