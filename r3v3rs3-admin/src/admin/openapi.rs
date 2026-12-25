//! OpenAPI document of the admin API. Every handler has a `#[utoipa::path]` attribute, and the
//! `routes!` macro adds each handler to the router and to the document together.

use super::health::ProbeResponse;
use r3v3rs3_api::error::ErrorMessage;
use std::collections::BTreeMap;
use utoipa::openapi::response::{Response, ResponseBuilder};
use utoipa::openapi::security::{ApiKey, ApiKeyValue, SecurityScheme};
use utoipa::openapi::{Components, ContentBuilder, Ref, RefOr};
use utoipa::{IntoResponses, Modify, OpenApi};

/// Path of the OpenAPI document.
pub const OPENAPI_PATH: &str = "/api/openapi.json";

/// Path of the Swagger UI.
pub const DOCS_PATH: &str = "/api/docs";

/// Name of the security scheme. The `security` attribute of [`ApiDoc`] repeats it.
const SESSION_SCHEME: &str = "session";

/// Name of the cookie that `POST /api/login` sets.
const SESSION_COOKIE: &str = super::auth::ADMIN_SESSION_COOKIE;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "r3v3rs3 admin API",
        description = "The API that the r3v3rs3 WebUI uses. Sign in with `POST /api/login`. The response sets the `r3v3rs3_token` session cookie, and every other endpoint requires it.",
        contact(name = "r3v3rs3", url = "https://github.com/KilimcininKorOglu/r3v3rs3")
    ),
    modifiers(&SessionCookie),
    security(("session" = [])),
    components(schemas(ErrorMessage, ProbeResponse)),
    tags(
        (name = "auth", description = "Sign in, sign out and the account of the session."),
        (name = "health", description = "Liveness and readiness probes for orchestrators."),
        (name = "accounts", description = "Panel accounts with their roles and proxy lists."),
        (name = "audit", description = "The changes and the sign-ins of the accounts."),
        (name = "events", description = "Server events."),
        (name = "config", description = "Application settings."),
        (name = "ports", description = "Listening ports."),
        (name = "proxies", description = "Proxies that route traffic from ports to upstream servers."),
        (name = "access_lists", description = "IP filters and authentication policies that proxies and routes share."),
        (name = "certs", description = "Server and root certificates."),
        (name = "acme", description = "ACME certificate requests."),
        (name = "dns_credentials", description = "Named DNS credentials that ACME requests reference."),
        (name = "logs", description = "Logs of ports, proxies and certificates."),
        (name = "app_info", description = "Build and path information of the server."),
        (name = "cdn", description = "CDN IP ranges for the client IP resolution."),
        (name = "discovery", description = "Service discovery providers."),
        (name = "cluster", description = "The cluster store that the nodes share."),
    )
)]
pub struct ApiDoc;

struct SessionCookie;

impl Modify for SessionCookie {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi
            .components
            .get_or_insert_with(Components::new)
            .add_security_scheme(
                SESSION_SCHEME,
                SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(SESSION_COOKIE))),
            );
    }
}

/// Error responses that every endpoint can return.
pub struct ErrorResponses;

impl IntoResponses for ErrorResponses {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        let entries = r3v3rs3_api::error::ERROR_STATUSES
            .iter()
            .chain(&REJECTED_BODY_STATUSES)
            .map(|status| (status.to_string(), status_description(*status)))
            .collect::<Vec<_>>();
        let entries = entries
            .iter()
            .map(|(status, description)| (status.as_str(), *description))
            .collect::<Vec<_>>();
        error_responses(&entries)
    }
}

/// The statuses of a request body that the server could not read. No `Error` carries them: the
/// extractors answer, and `map_extractor_rejections` gives the answer the error schema.
pub const REJECTED_BODY_STATUSES: [u16; 2] = [415, 422];

/// What an error status of the API means.
fn status_description(status: u16) -> &'static str {
    match status {
        415 => "The content type of the request body is not the expected one.",
        422 => "The request body does not have the expected fields.",
        400 => "The request is not valid.",
        401 => "The session cookie is missing or expired.",
        403 => "The role of the account does not allow the request.",
        404 => "No resource has this id.",
        409 => "The request conflicts with the state of the resource.",
        413 => "The request body is larger than the operation accepts.",
        429 => "The address sent too many requests or sign-in attempts.",
        502 => "A service that the server called failed.",
        503 => "The server or the deployment platform is not available.",
        507 => "The server has no disk space for the request.",
        _ => "The server failed to handle the request.",
    }
}

/// Error response of the endpoints that address one resource by its id.
pub struct NotFoundResponse;

impl IntoResponses for NotFoundResponse {
    fn responses() -> BTreeMap<String, RefOr<Response>> {
        error_responses(&[("404", "No resource has this id.")])
    }
}

fn error_responses(entries: &[(&str, &str)]) -> BTreeMap<String, RefOr<Response>> {
    entries
        .iter()
        .map(|(status, description)| {
            let content = ContentBuilder::new()
                .schema(Some(Ref::from_schema_name("ErrorMessage")))
                .build();
            let response = ResponseBuilder::new()
                .description(*description)
                .content("application/json", content)
                .build();
            (status.to_string(), response.into())
        })
        .collect()
}
