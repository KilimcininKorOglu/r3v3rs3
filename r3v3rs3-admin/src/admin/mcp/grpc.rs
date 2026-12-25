//! gRPC health checks, reflection and calls, direct or through a proxy.

use crate::admin::mcp::*;

/// The arguments of `check_proxy_grpc_health`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CheckGrpcHealthParams {
    /// The id of the proxy. Without it, target_url is required and the account must be an admin.
    pub proxy_id: Option<String>,
    /// Target URL (e.g. `http://127.0.0.1:50051`). With proxy_id it must be an upstream server of
    /// the proxy.
    pub target_url: Option<String>,
    /// Optional gRPC service name to check. Empty string checks overall server health.
    pub service: Option<String>,
}

#[tool_router(router = grpc_router, vis = "pub(super)")]
impl McpServer {
    /// Check upstream gRPC health using grpc.health.v1.Health/Check protocol.
    #[tool(
        description = "Call `grpc.health.v1.Health/Check` on a gRPC server now and report whether it serves, the gRPC status and the latency. With `proxy_id` it checks the first upstream server of the proxy, or the upstream server that `target_url` names; any other address is refused. Without `proxy_id`, `target_url` can name any address (for example `http://127.0.0.1:50051`; `https://` uses TLS, anything else plaintext HTTP/2), so the call needs a token with the edit scope and an admin account. `service` checks one service; without it the health check service of the proxy is used, else the whole server. The timeout is 5 seconds. Read-only."
    )]
    async fn check_proxy_grpc_health(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CheckGrpcHealthParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let state = axum::extract::State(self.state.clone());
        let request = r3v3rs3_api::grpc::GrpcHealthCheckRequest {
            target_url: params.target_url,
            service: params.service,
        };
        let answer = if let Some(proxy_id) = &params.proxy_id {
            let id: ShortId = parse_id(proxy_id)?;
            crate::admin::grpc::health_proxy(
                state,
                axum::Extension(caller),
                axum::extract::Path(id),
                axum::Json(Some(request)),
            )
            .await
        } else {
            require_edit(&parts)?;
            crate::admin::grpc::health_standalone(
                state,
                axum::Extension(caller),
                axum::Json(request),
            )
            .await
        }
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// Check the health of any gRPC server.
    #[tool(
        description = "Run grpc.health.v1.Health/Check against `request.target_url`, optionally for `request.service`. Any address can be named, so it needs a token with the edit scope and an admin account; editors use `check_proxy_grpc_health`."
    )]
    async fn check_grpc_health(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::grpc::GrpcHealthCheckRequest = json_arg(params.request)?;
        let answer = crate::admin::grpc::health_standalone(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// Call a method of any gRPC server.
    #[tool(
        description = "Call the unary gRPC method `request.service`/`request.method` on `request.target_url` with the JSON `request.payload` and `request.metadata` headers; the server must offer reflection. Any address can be named, so it needs a token with the edit scope and an admin account; editors use `invoke_proxy_grpc`."
    )]
    async fn invoke_grpc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::grpc::GrpcInvokeRequest = json_arg(params.request)?;
        let answer = crate::admin::grpc::invoke_standalone(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// List the services of any gRPC server.
    #[tool(
        description = "List the services and methods of the gRPC server `request.target_url` through server reflection, optionally only `request.service_name`. Any address can be named, so it needs a token with the edit scope and an admin account; editors use `reflect_proxy_grpc`."
    )]
    async fn reflect_grpc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::grpc::GrpcReflectRequest = json_arg(params.request)?;
        let answer = crate::admin::grpc::reflect_standalone(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// Call a gRPC method through the upstream of a proxy.
    #[tool(
        description = "Call a unary gRPC method on the first upstream server of the proxy `id`. `request` holds `service`, `method`, `payload`, `metadata` and an optional `target_url`. Needs a token with the edit scope and an account that may edit proxies."
    )]
    async fn invoke_proxy_grpc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::grpc::GrpcInvokeRequest = json_arg(params.request)?;
        let answer = crate::admin::grpc::invoke_proxy(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }

    /// List the gRPC services behind a proxy.
    #[tool(
        description = "List the services and methods of the first upstream server of the proxy `id` through gRPC server reflection; `request` may hold `service_name`. Needs a token with the edit scope."
    )]
    async fn reflect_proxy_grpc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let request: r3v3rs3_api::grpc::GrpcReflectRequest = json_arg(params.request)?;
        let answer = crate::admin::grpc::reflect_proxy(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(Some(request)),
        )
        .await
        .map_err(any_error)?;
        json_result(answer.0)
    }
}
