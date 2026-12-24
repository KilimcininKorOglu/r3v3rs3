//! Admin API endpoints for gRPC reflection and interactive method invocation.

use super::openapi::{ErrorResponses, NotFoundResponse};
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::server::rpc::proxies::GetGrpcTarget;
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use r3v3rs3_api::{
    error::Error,
    grpc::{
        GrpcHealthCheckRequest, GrpcHealthCheckResponse, GrpcInvokeRequest, GrpcInvokeResponse,
        GrpcReflectRequest, GrpcReflectResponse,
    },
    id::ShortId,
};

/// Discovers gRPC services and methods using Server Reflection on a proxy's upstream.
#[utoipa::path(
    post,
    path = "/{id}/grpc/reflect",
    tag = "proxies",
    operation_id = "reflect_proxy_grpc",
    params(("id" = ShortId, Path, description = "Proxy id.")),
    request_body(content = Option<GrpcReflectRequest>),
    responses(
        (status = 200, description = "Discovered gRPC services and schemas.", body = GrpcReflectResponse),
        NotFoundResponse,
        ErrorResponses
    )
)]
pub async fn reflect_proxy(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Json(body): Json<Option<GrpcReflectRequest>>,
) -> Result<Json<GrpcReflectResponse>, AppError> {
    let requested = body.and_then(|b| b.target_url);
    let target = state.call(&caller, GetGrpcTarget { id, requested }).await?;

    let res = crate::grpc::discover_grpc_services(&target.url)
        .await
        .map_err(|err| Error::GrpcError {
            reason: err.to_string(),
        })?;
    Ok(Json(res))
}

/// Invokes a gRPC unary method on a proxy's upstream.
#[utoipa::path(
    post,
    path = "/{id}/grpc/invoke",
    tag = "proxies",
    operation_id = "invoke_proxy_grpc",
    params(("id" = ShortId, Path, description = "Proxy id.")),
    request_body = GrpcInvokeRequest,
    responses(
        (status = 200, description = "gRPC call response and metadata.", body = GrpcInvokeResponse),
        NotFoundResponse,
        ErrorResponses
    )
)]
pub async fn invoke_proxy(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Json(mut req): Json<GrpcInvokeRequest>,
) -> Result<Json<GrpcInvokeResponse>, AppError> {
    caller.authorize(Permission::EditProxies)?;
    let requested = req.target_url.take();
    let target = state.call(&caller, GetGrpcTarget { id, requested }).await?;

    let res = crate::grpc::execute_grpc_call(&target.url, &req)
        .await
        .map_err(|err| Error::GrpcError {
            reason: err.to_string(),
        })?;
    Ok(Json(res))
}

/// Checks gRPC upstream health status using grpc.health.v1.Health/Check protocol.
#[utoipa::path(
    post,
    path = "/{id}/grpc/health",
    tag = "proxies",
    operation_id = "check_proxy_grpc_health",
    params(("id" = ShortId, Path, description = "Proxy id.")),
    request_body(content = Option<GrpcHealthCheckRequest>),
    responses(
        (status = 200, description = "gRPC health check response and serving status.", body = GrpcHealthCheckResponse),
        NotFoundResponse,
        ErrorResponses
    )
)]
pub async fn health_proxy(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Json(body): Json<Option<GrpcHealthCheckRequest>>,
) -> Result<Json<GrpcHealthCheckResponse>, AppError> {
    let (requested, service) = body.map_or((None, None), |b| (b.target_url, b.service));
    let target = state.call(&caller, GetGrpcTarget { id, requested }).await?;
    let service = service.or(target.service).unwrap_or_default();

    let is_plaintext = !target.url.starts_with("https://");
    let client = crate::grpc::health::build_grpc_health_client(
        is_plaintext,
        std::time::Duration::from_secs(5),
    )
    .map_err(|err| Error::GrpcError { reason: err })?;

    let res = crate::grpc::health::check_grpc_health(&client, &target.url, &service)
        .await
        .map_err(|err| Error::GrpcError { reason: err })?;

    Ok(Json(res))
}

/// Discovers gRPC services and methods directly from a target URL.
#[utoipa::path(
    post,
    path = "/reflect",
    tag = "grpc",
    operation_id = "reflect_grpc",
    request_body = GrpcReflectRequest,
    responses(
        (status = 200, description = "Discovered gRPC services and schemas.", body = GrpcReflectResponse),
        ErrorResponses
    )
)]
pub async fn reflect_standalone(
    State(_state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<GrpcReflectRequest>,
) -> Result<Json<GrpcReflectResponse>, AppError> {
    // Any address can be named here, so only an admin may send to it (OWASP A10:2021); an
    // editor uses the proxy endpoints, whose target is bound to the proxy's upstreams.
    caller.authorize(Permission::Admin)?;
    let target = req.target_url.ok_or_else(|| Error::GrpcError {
        reason: "target_url is required".to_string(),
    })?;

    let res = crate::grpc::discover_grpc_services(&target)
        .await
        .map_err(|err| Error::GrpcError {
            reason: err.to_string(),
        })?;
    Ok(Json(res))
}

/// Invokes a gRPC unary method directly on a target URL.
#[utoipa::path(
    post,
    path = "/invoke",
    tag = "grpc",
    operation_id = "invoke_grpc",
    request_body = GrpcInvokeRequest,
    responses(
        (status = 200, description = "gRPC call response and metadata.", body = GrpcInvokeResponse),
        ErrorResponses
    )
)]
pub async fn invoke_standalone(
    State(_state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<GrpcInvokeRequest>,
) -> Result<Json<GrpcInvokeResponse>, AppError> {
    // Any address can be named here, so only an admin may send to it (OWASP A10:2021); an
    // editor uses the proxy endpoints, whose target is bound to the proxy's upstreams.
    caller.authorize(Permission::Admin)?;
    let target = req.target_url.as_deref().ok_or_else(|| Error::GrpcError {
        reason: "target_url is required".to_string(),
    })?;

    let res = crate::grpc::execute_grpc_call(target, &req)
        .await
        .map_err(|err| Error::GrpcError {
            reason: err.to_string(),
        })?;
    Ok(Json(res))
}

/// Checks gRPC health status directly on a target URL using grpc.health.v1.Health/Check protocol.
#[utoipa::path(
    post,
    path = "/health",
    tag = "grpc",
    operation_id = "check_grpc_health",
    request_body = GrpcHealthCheckRequest,
    responses(
        (status = 200, description = "gRPC health check response and serving status.", body = GrpcHealthCheckResponse),
        ErrorResponses
    )
)]
pub async fn health_standalone(
    State(_state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<GrpcHealthCheckRequest>,
) -> Result<Json<GrpcHealthCheckResponse>, AppError> {
    // Any address can be named here, so only an admin may send to it (OWASP A10:2021); an
    // editor uses the proxy endpoints, whose target is bound to the proxy's upstreams.
    caller.authorize(Permission::Admin)?;
    let target = req.target_url.as_deref().ok_or_else(|| Error::GrpcError {
        reason: "target_url is required".to_string(),
    })?;
    let service = req.service.as_deref().unwrap_or_default();
    let is_plaintext = !target.starts_with("https://");
    let client = crate::grpc::health::build_grpc_health_client(
        is_plaintext,
        std::time::Duration::from_secs(5),
    )
    .map_err(|err| Error::GrpcError { reason: err })?;

    let res = crate::grpc::health::check_grpc_health(&client, target, service)
        .await
        .map_err(|err| Error::GrpcError { reason: err })?;

    Ok(Json(res))
}
