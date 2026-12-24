use super::openapi::{ErrorResponses, NotFoundResponse};
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::certs::{acme::AcmeAccount, cname::verify_acme_cname_instruction};
use crate::server::rpc::acme::{
    AddAcme, CheckAcme, DeleteAcme, GetAcme, GetAcmeCnameInstructions, GetAcmeList, RequestAcme,
    UpdateAcme,
};
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use r3v3rs3_api::{
    acme::{AcmeCnameInstruction, AcmeConfig, AcmeInfo, AcmeRequest},
    error::Error,
    id::ShortId,
    webhook::{is_restricted_host, is_restricted_ip},
};
use std::time::Duration;

/// Lists the ACME requests.
#[utoipa::path(
    get,
    path = "/",
    tag = "acme",
    operation_id = "list_acme",
    responses((status = 200, description = "The ACME requests.", body = Vec<AcmeInfo>), ErrorResponses)
)]
pub async fn list(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Box<Vec<AcmeInfo>>>, AppError> {
    Ok(Json(state.call(&caller, GetAcmeList).await?))
}

/// Returns one ACME request.
#[utoipa::path(
    get,
    path = "/{id}",
    tag = "acme",
    operation_id = "get_acme",
    params(("id" = ShortId, Path, description = "ACME request id.")),
    responses((status = 200, description = "The ACME request.", body = AcmeInfo), NotFoundResponse, ErrorResponses)
)]
pub async fn get(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
) -> Result<Json<Box<AcmeInfo>>, AppError> {
    Ok(Json(state.call(&caller, GetAcme { id }).await?))
}

/// Creates an ACME account and adds the request.
#[utoipa::path(
    post,
    path = "/",
    tag = "acme",
    operation_id = "create_acme",
    request_body = AcmeRequest,
    responses((status = 200, description = "The ACME request is added."), ErrorResponses)
)]
pub async fn add(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(request): Json<AcmeRequest>,
) -> Result<Json<Box<()>>, AppError> {
    Ok(Json(create_entry(&state, &caller, request).await?))
}

/// Creates the ACME account and adds the entry. Only this request waits for the ACME server, not
/// the server loop.
pub(super) async fn create_entry(
    state: &AppState,
    caller: &Caller,
    request: AcmeRequest,
) -> Result<Box<()>, Error> {
    let acme = request.acme.clone();
    let mut addresses = vec![request.server_url.clone()];
    addresses.extend(acme.dns_provider.iter().flat_map(|p| p.custom_addresses()));
    ensure_public_addresses(caller, &addresses).await?;
    state.call(caller, CheckAcme { acme }).await?;
    let account = AcmeAccount::create(request).await?;
    state.call(caller, AddAcme { account }).await
}

/// Longest wait for the addresses of a host name that an account sets.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Refuses an address inside the network of the server to an account that is no admin, because
/// the server sends requests to it. An admin runs an ACME server or a DNS webhook there.
pub(super) async fn ensure_public_addresses(
    caller: &Caller,
    addresses: &[String],
) -> Result<(), Error> {
    if caller.authorize(Permission::Admin).is_ok() {
        return Ok(());
    }
    caller.authorize(Permission::Edit)?;
    for address in addresses {
        if is_internal_address(address).await {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

/// Whether a URL leads into the network of the server. A URL that has no readable host counts too.
async fn is_internal_address(address: &str) -> bool {
    let Ok(url) = url::Url::parse(address.trim()) else {
        return true;
    };
    let name = match url.host() {
        Some(host) if is_restricted_host(&host) => return true,
        Some(url::Host::Domain(name)) => name,
        host => return host.is_none(),
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup = tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((name, port)));
    // A name without an address leads nowhere, and the request to it fails on its own.
    match lookup.await {
        Ok(Ok(mut addrs)) => addrs.any(|addr| is_restricted_ip(addr.ip())),
        _ => false,
    }
}

/// The CNAME records of an ACME entry with the result of their DNS check. Only this request waits
/// for the DNS server, not the server loop.
pub(super) async fn checked_cname_instructions(
    state: &AppState,
    caller: &Caller,
    id: ShortId,
) -> Result<Vec<AcmeCnameInstruction>, Error> {
    let instructions = state.call(caller, GetAcmeCnameInstructions { id }).await?;
    let checks = instructions.into_iter().map(verify_acme_cname_instruction);
    Ok(futures::future::join_all(checks).await)
}

/// Replaces the config of an ACME request.
#[utoipa::path(
    put,
    path = "/{id}",
    tag = "acme",
    operation_id = "update_acme",
    params(("id" = ShortId, Path, description = "ACME request id.")),
    request_body = AcmeConfig,
    responses((status = 200, description = "The ACME request is updated."), NotFoundResponse, ErrorResponses)
)]
pub async fn put(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
    Json(config): Json<AcmeConfig>,
) -> Result<Json<Box<()>>, AppError> {
    Ok(Json(state.call(&caller, UpdateAcme { id, config }).await?))
}

/// Deletes an ACME request.
#[utoipa::path(
    delete,
    path = "/{id}",
    tag = "acme",
    operation_id = "delete_acme",
    params(("id" = ShortId, Path, description = "ACME request id.")),
    responses((status = 200, description = "The ACME request is deleted."), NotFoundResponse, ErrorResponses)
)]
pub async fn delete(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
) -> Result<Json<Box<()>>, AppError> {
    Ok(Json(state.call(&caller, DeleteAcme { id }).await?))
}

/// Orders the certificates of an ACME request again, without waiting for the renewal time.
#[utoipa::path(
    post,
    path = "/{id}/order",
    tag = "acme",
    operation_id = "request_acme",
    params(("id" = ShortId, Path, description = "ACME request id.")),
    responses((status = 200, description = "The order started."), NotFoundResponse, ErrorResponses)
)]
pub async fn order(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
) -> Result<Json<Box<()>>, AppError> {
    Ok(Json(state.call(&caller, RequestAcme { id }).await?))
}

/// Returns CNAME delegation instructions and verification status for an ACME request.
#[utoipa::path(
    get,
    path = "/{id}/cname_instructions",
    tag = "acme",
    operation_id = "get_acme_cname_instructions",
    params(("id" = ShortId, Path, description = "ACME request id.")),
    responses((status = 200, description = "The ACME CNAME instructions.", body = Vec<AcmeCnameInstruction>), NotFoundResponse, ErrorResponses)
)]
pub async fn cname_instructions(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
) -> Result<Json<Vec<AcmeCnameInstruction>>, AppError> {
    Ok(Json(checked_cname_instructions(&state, &caller, id).await?))
}
