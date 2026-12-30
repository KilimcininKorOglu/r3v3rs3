use r3v3rs3::{admin::start_admin, config::new_appinfo, log::DatabaseLayer};
use r3v3rs3_api::error::ErrorMessage;
use reqwest::header::{CONTENT_TYPE, COOKIE};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, admin_session_cookie, alloc_tcp_port, wait_for_listener, with_server};

/// Every route of the admin API. The OpenAPI document must list exactly these operations.
pub(crate) const OPERATIONS: [(&str, &str); 291] = [
    ("get", "/.well-known/oauth-authorization-server"),
    ("get", "/.well-known/oauth-protected-resource"),
    ("get", "/.well-known/oauth-protected-resource/api/mcp"),
    ("get", "/healthz"),
    ("get", "/readyz"),
    ("post", "/api/login"),
    ("post", "/api/logout"),
    ("get", "/api/events"),
    ("get", "/api/session"),
    ("get", "/api/auth/passkey/challenge"),
    ("post", "/api/auth/passkey/register"),
    ("post", "/api/auth/passkey/{id}/delete"),
    ("get", "/api/auth/tokens"),
    ("post", "/api/auth/tokens"),
    ("delete", "/api/auth/tokens/{id}"),
    ("get", "/api/mcp/sessions"),
    ("delete", "/api/mcp/sessions/{id}"),
    ("get", "/api/accounts"),
    ("post", "/api/accounts"),
    ("put", "/api/accounts/{username}"),
    ("delete", "/api/accounts/{username}"),
    ("get", "/api/banned-ips"),
    ("delete", "/api/banned-ips/{ip}"),
    ("get", "/api/audit"),
    ("get", "/api/config"),
    ("put", "/api/config"),
    ("get", "/api/config/backup"),
    ("post", "/api/config/restore"),
    ("get", "/api/metrics"),
    ("get", "/api/metrics/grafana"),
    ("post", "/api/config/notifications/test"),
    ("get", "/api/ports"),
    ("post", "/api/ports"),
    ("get", "/api/ports/{id}"),
    ("put", "/api/ports/{id}"),
    ("delete", "/api/ports/{id}"),
    ("get", "/api/ports/{id}/status"),
    ("post", "/api/ports/{id}/reset"),
    ("put", "/api/ports/{id}/early_data"),
    ("put", "/api/ports/{id}/transparent"),
    ("get", "/api/ports/interfaces"),
    ("get", "/api/proxies"),
    ("post", "/api/proxies"),
    ("post", "/api/proxies/dry-run"),
    ("post", "/api/proxies/{id}/grpc/reflect"),
    ("post", "/api/proxies/{id}/grpc/invoke"),
    ("post", "/api/proxies/{id}/grpc/health"),
    ("get", "/api/proxies/{id}/security-headers"),
    ("post", "/api/proxies/{id}/security-headers/apply-profile"),
    ("get", "/api/proxies/{id}/priority"),
    ("put", "/api/proxies/{id}/priority"),
    ("get", "/api/proxies/{id}/dictionaries"),
    ("post", "/api/proxies/{id}/dictionaries"),
    ("get", "/api/proxies/{id}/dictionaries/{dict_id}"),
    ("delete", "/api/proxies/{id}/dictionaries/{dict_id}"),
    ("get", "/api/proxies/{id}"),
    ("put", "/api/proxies/{id}"),
    ("delete", "/api/proxies/{id}"),
    ("get", "/api/proxies/{id}/status"),
    ("delete", "/api/proxies/{id}/cache"),
    ("post", "/api/proxies/{id}/cache/purge"),
    ("get", "/api/access_lists"),
    ("post", "/api/access_lists"),
    ("get", "/api/access_lists/{id}"),
    ("put", "/api/access_lists/{id}"),
    ("delete", "/api/access_lists/{id}"),
    ("get", "/api/error-page-themes"),
    ("post", "/api/error-page-themes"),
    ("post", "/api/error-page-themes/reset-defaults"),
    ("get", "/api/error-page-themes/{id}"),
    ("put", "/api/error-page-themes/{id}"),
    ("delete", "/api/error-page-themes/{id}"),
    ("get", "/api/traffic"),
    ("get", "/api/traffic/live"),
    ("get", "/api/traffic/geo"),
    ("get", "/api/traffic/connections"),
    ("delete", "/api/traffic/connections/{id}"),
    ("get", "/api/traffic/priority"),
    ("get", "/api/traffic/{id}"),
    ("post", "/api/traffic/replay"),
    ("post", "/api/grpc/reflect"),
    ("post", "/api/grpc/invoke"),
    ("post", "/api/grpc/health"),
    ("get", "/api/certs"),
    ("post", "/api/certs/self_sign"),
    ("post", "/api/certs/upload"),
    ("post", "/api/certs/delete"),
    ("post", "/api/certs/coverage"),
    ("get", "/api/certs/verify_cname"),
    ("get", "/api/certs/ct/config"),
    ("put", "/api/certs/ct/config"),
    ("get", "/api/certs/ct/status"),
    ("get", "/api/certs/ct/entries"),
    ("post", "/api/certs/ct/check"),
    ("post", "/api/certs/ct/dismiss"),
    ("get", "/api/certs/{id}"),
    ("delete", "/api/certs/{id}"),
    ("get", "/api/certs/{id}/download"),
    ("get", "/api/acme"),
    ("post", "/api/acme"),
    ("get", "/api/acme/{id}"),
    ("put", "/api/acme/{id}"),
    ("delete", "/api/acme/{id}"),
    ("post", "/api/acme/{id}/order"),
    ("get", "/api/acme/{id}/cname_instructions"),
    ("get", "/api/dns_credentials"),
    ("post", "/api/dns_credentials"),
    ("get", "/api/dns_credentials/{id}"),
    ("put", "/api/dns_credentials/{id}"),
    ("delete", "/api/dns_credentials/{id}"),
    ("get", "/api/upgrade/status"),
    ("get", "/api/logs/{id}"),
    ("get", "/api/app_info"),
    ("get", "/api/dashboard"),
    ("get", "/api/cdn"),
    ("post", "/api/cdn/refresh"),
    ("get", "/api/store"),
    ("post", "/api/store/refresh"),
    ("post", "/api/upgrade"),
    ("get", "/api/discovery"),
    ("get", "/api/workers"),
    ("get", "/api/firewall"),
    ("get", "/oauth/authorize"),
    ("post", "/oauth/authorize"),
    ("post", "/oauth/token"),
    ("post", "/oauth/register"),
    ("get", "/api/targets"),
    ("post", "/api/targets"),
    ("post", "/api/targets/upgrade"),
    ("post", "/api/targets/{id}/token"),
    ("get", "/api/targets/{id}"),
    ("delete", "/api/targets/{id}"),
    ("post", "/api/targets/{id}/upgrade"),
    ("post", "/api/targets/{id}/drain"),
    ("post", "/api/targets/{id}/undrain"),
    ("put", "/api/targets/{id}/region"),
    ("get", "/api/registries"),
    ("post", "/api/registries"),
    ("put", "/api/registries/{id}"),
    ("delete", "/api/registries/{id}"),
    ("get", "/api/env-groups"),
    ("post", "/api/env-groups"),
    ("get", "/api/env-groups/{id}"),
    ("put", "/api/env-groups/{id}"),
    ("delete", "/api/env-groups/{id}"),
    ("get", "/api/webhooks"),
    ("post", "/api/webhooks"),
    ("post", "/api/webhooks/test"),
    ("get", "/api/webhooks/{id}"),
    ("put", "/api/webhooks/{id}"),
    ("delete", "/api/webhooks/{id}"),
    ("get", "/api/projects"),
    ("post", "/api/projects"),
    ("get", "/api/projects/{id}"),
    ("put", "/api/projects/{id}"),
    ("delete", "/api/projects/{id}"),
    ("post", "/api/projects/{id}/environments"),
    ("get", "/api/projects/{id}/environments/{env_id}"),
    ("put", "/api/projects/{id}/environments/{env_id}"),
    ("delete", "/api/projects/{id}/environments/{env_id}"),
    ("get", "/api/projects/{id}/environments/{env_id}/env"),
    ("put", "/api/projects/{id}/environments/{env_id}/env"),
    (
        "get",
        "/api/projects/{id}/environments/{source_id}/diff/{target_id}",
    ),
    ("post", "/api/projects/{id}/environments/sync"),
    ("post", "/api/platform/key/rotate"),
    ("get", "/api/platform/prune"),
    ("put", "/api/platform/prune"),
    ("post", "/api/platform/prune/run"),
    ("post", "/api/platform/logs/vacuum"),
    ("get", "/api/platform/node_alerts"),
    ("put", "/api/platform/node_alerts"),
    ("post", "/api/compose/env/generate"),
    ("get", "/api/apps"),
    ("post", "/api/apps"),
    ("get", "/api/apps/{id}"),
    ("put", "/api/apps/{id}"),
    ("delete", "/api/apps/{id}"),
    ("get", "/api/apps/{id}/hooks"),
    ("put", "/api/apps/{id}/hooks"),
    ("get", "/api/apps/{id}/env"),
    ("put", "/api/apps/{id}/env"),
    ("post", "/api/apps/{id}/env/generate"),
    ("put", "/api/apps/{id}/git_token"),
    ("delete", "/api/apps/{id}/git_token"),
    ("post", "/api/apps/{id}/webhook_secret"),
    ("delete", "/api/apps/{id}/webhook_secret"),
    ("post", "/api/apps/{id}/hook"),
    ("post", "/hooks/apps/{id}"),
    ("get", "/api/apps/{id}/deployments"),
    ("get", "/api/apps/{id}/logs"),
    ("get", "/api/apps/{id}/logs/live"),
    ("get", "/api/apps/{id}/logs/size"),
    ("post", "/api/apps/{id}/logs/vacuum"),
    ("get", "/api/apps/{id}/services"),
    ("get", "/api/apps/{id}/topology"),
    ("get", "/api/apps/{id}/dashboard"),
    ("get", "/api/apps/{id}/metrics"),
    ("get", "/api/apps/{id}/diagnostics"),
    ("post", "/api/apps/{id}/deploy"),
    ("post", "/api/apps/{id}/stop"),
    ("post", "/api/apps/{id}/start"),
    ("post", "/api/apps/{id}/restart"),
    ("post", "/api/apps/{id}/check_update"),
    ("post", "/api/apps/{id}/upgrade-catalog"),
    ("get", "/api/apps/{id}/commands"),
    ("post", "/api/apps/{id}/commands"),
    ("put", "/api/apps/{id}/commands/{cmd_id}"),
    ("delete", "/api/apps/{id}/commands/{cmd_id}"),
    ("post", "/api/apps/{id}/commands/{cmd_id}/run"),
    ("get", "/api/apps/{id}/terminal"),
    ("get", "/api/apps/{id}/files"),
    ("get", "/api/apps/{id}/files/download"),
    ("put", "/api/apps/{id}/files"),
    ("delete", "/api/apps/{id}/files"),
    ("get", "/api/apps/{id}/volumes/{volume}/backups"),
    ("post", "/api/apps/{id}/volumes/{volume}/backups"),
    (
        "get",
        "/api/apps/{id}/volumes/{volume}/backups/{backup_id}/download",
    ),
    (
        "post",
        "/api/apps/{id}/volumes/{volume}/backups/{backup_id}/restore",
    ),
    (
        "delete",
        "/api/apps/{id}/volumes/{volume}/backups/{backup_id}",
    ),
    ("get", "/api/apps/{id}/volumes/{volume}/archive"),
    ("post", "/api/apps/{id}/volumes/{volume}/archive"),
    ("get", "/api/databases/engines"),
    ("post", "/api/databases/engines/refresh"),
    ("get", "/api/databases"),
    ("post", "/api/databases"),
    ("get", "/api/databases/s3/backups"),
    ("get", "/api/databases/s3/download"),
    ("post", "/api/databases/s3/restore"),
    ("delete", "/api/databases/{id}"),
    ("post", "/api/databases/{id}/clone"),
    ("get", "/api/databases/{id}/replicas"),
    ("post", "/api/databases/{id}/replicas"),
    ("get", "/api/databases/{id}/credentials"),
    ("get", "/api/databases/{id}/tenants"),
    ("post", "/api/databases/{id}/password"),
    ("delete", "/api/databases/{id}/tenants/{tenant}"),
    ("get", "/api/databases/{id}/backups"),
    ("post", "/api/databases/{id}/backups"),
    ("get", "/api/databases/{id}/backups/{backup_id}/download"),
    ("delete", "/api/databases/{id}/backups/{backup_id}"),
    ("post", "/api/databases/{id}/backups/{backup_id}/restore"),
    ("post", "/api/databases/{id}/backups/{backup_id}/test"),
    ("get", "/api/databases/{id}/pitr"),
    ("post", "/api/databases/{id}/pitr/restore"),
    ("post", "/api/databases/{id}/wal/archive"),
    ("get", "/api/databases/{id}/wal/segments"),
    ("get", "/api/backup-config"),
    ("put", "/api/backup-config"),
    ("get", "/api/backups"),
    ("get", "/api/backups/overview"),
    ("post", "/api/backups/run"),
    ("get", "/api/disaster-recovery/backups"),
    ("post", "/api/disaster-recovery/backups"),
    ("get", "/api/disaster-recovery/backups/{id}/download"),
    ("delete", "/api/disaster-recovery/backups/{id}"),
    ("post", "/api/disaster-recovery/backups/{id}/restore"),
    ("post", "/api/disaster-recovery/restore-upload"),
    ("get", "/api/disaster-recovery/s3/backups"),
    ("get", "/api/disaster-recovery/s3/backups/{id}/download"),
    ("delete", "/api/disaster-recovery/s3/backups/{id}"),
    ("post", "/api/disaster-recovery/s3/backups/{id}/restore"),
    ("get", "/api/deployments/{id}"),
    ("post", "/api/deployments/{id}/rollback"),
    ("post", "/api/deployments/{id}/approve"),
    ("post", "/api/deployments/{id}/reject"),
    ("post", "/api/deployments/{id}/cancel"),
    ("get", "/api/git/connections"),
    ("post", "/api/git/connections"),
    ("get", "/api/git/connections/{id}"),
    ("put", "/api/git/connections/{id}"),
    ("delete", "/api/git/connections/{id}"),
    ("post", "/api/git/connections/{id}/authorize"),
    ("post", "/api/git/connections/{id}/installation"),
    ("post", "/api/git/github_apps"),
    ("get", "/api/git/connections/{id}/repositories"),
    ("get", "/api/git/connections/{id}/branches"),
    ("get", "/oauth/git/callback"),
    ("get", "/api/system/anomalies"),
    ("get", "/api/system/anomalies/rules"),
    ("put", "/api/system/anomalies/rules"),
    ("post", "/api/system/anomalies/dismiss"),
    ("get", "/api/security/quarantine"),
    ("post", "/api/security/quarantine"),
    ("delete", "/api/security/quarantine/{ip}"),
    ("get", "/api/security/quarantine/config"),
    ("put", "/api/security/quarantine/config"),
    ("get", "/api/security/geoip/status"),
    ("put", "/api/security/geoip/config"),
    ("post", "/api/security/geoip/update"),
    ("get", "/api/security/headers/profiles"),
    ("post", "/api/security/headers/analyze"),
];

const HTTP_METHODS: [&str; 5] = ["get", "put", "post", "delete", "patch"];

#[tokio::test]
async fn openapi_document_and_swagger_ui_require_a_session() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-openapi-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let addr = alloc_tcp_port().await?.socket_addr();
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .build();

    let app_info = new_appinfo(&dir, &dir);
    with_server(storage, |channels| async move {
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(addr).await?;
        check_the_admin_routes(addr).await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Runs every check of the document, the docs page and the health routes in order.
async fn check_the_admin_routes(addr: SocketAddr) -> anyhow::Result<()> {
    let client = Client::new();
    check_unauthenticated_requests(&client, addr).await?;

    let cookie = admin_session_cookie(addr).await?;
    check_compressed_documents(addr, &cookie).await?;
    check_document(&fetch_document(&client, addr, &cookie).await?);
    check_docs_page(&client, addr, &cookie).await?;
    check_health_routes(&client, addr).await?;
    check_no_sniffing(addr, &cookie).await?;
    check_error_answers(&client, addr, &cookie).await?;
    check_routes_still_answer(&client, addr, &cookie).await
}

/// The document gives every error answer of the API the `ErrorMessage` schema, so a client
/// reads the name of the error and the request id from JSON. A body over the limit of its
/// route (RFC 9110 section 15.5.14, 413) must answer that way too, not with the plain text of
/// the framework. An address in the path that is no IP address is named as such: the caller
/// did not send a CIDR block or a quarantine configuration.
async fn check_error_answers(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
) -> anyhow::Result<()> {
    // One byte over the 2 MiB that a route without its own limit reads, so the server has no
    // unread bytes left when it answers and closes the connection.
    let oversized = format!("\"{}\"", "a".repeat(2 * 1024 * 1024 - 1));
    let too_large = client
        .post(format!("http://{addr}/api/proxies"))
        .header(COOKIE, cookie)
        .header(CONTENT_TYPE, "application/json")
        .body(oversized)
        .send()
        .await?;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(content_type(&too_large).starts_with("application/json"));
    let body: Value = too_large.json().await?;
    assert_eq!(body["error"]["message"], "request_body_too_large", "{body}");
    let request_id = body["request_id"].as_str().unwrap_or_default();
    assert!(!request_id.is_empty(), "{body}");

    for path in [
        "/api/security/quarantine/not-an-ip",
        "/api/banned-ips/not-an-ip",
    ] {
        let refused = client
            .delete(format!("http://{addr}{path}"))
            .header(COOKIE, cookie)
            .send()
            .await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{path}");
        let body: Value = refused.json().await?;
        assert_eq!(
            body["error"]["message"], "invalid_ip_address",
            "{path}: {body}"
        );
        assert_eq!(body["error"]["ip"], "not-an-ip", "{path}: {body}");
    }
    Ok(())
}

/// Reads the OpenAPI document with the session cookie.
async fn fetch_document(client: &Client, addr: SocketAddr, cookie: &str) -> anyhow::Result<Value> {
    Ok(client
        .get(format!("http://{addr}/api/openapi.json"))
        .header(COOKIE, cookie)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// The value of a response header as a string, if it is present and valid.
fn header_value<'a>(response: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    response.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Checks that the document and the docs page need a session, and that the error carries the
/// request id of the response header.
async fn check_unauthenticated_requests(client: &Client, addr: SocketAddr) -> anyhow::Result<()> {
    let unauth_res = client
        .get(format!("http://{addr}/api/openapi.json"))
        .send()
        .await?;
    assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);
    let req_id_header = header_value(&unauth_res, "x-request-id").map(|s| s.to_string());
    assert!(req_id_header.is_some());
    let err_json: ErrorMessage = unauth_res.json().await?;
    assert_eq!(err_json.request_id, req_id_header);

    assert_eq!(status(client, addr, "/api/docs/", None).await?, 401);
    Ok(())
}

async fn check_compressed_documents(addr: SocketAddr, cookie: &str) -> anyhow::Result<()> {
    let raw_client = Client::builder().no_gzip().no_brotli().no_zstd().build()?;
    for encoding in ["gzip", "br", "zstd"] {
        check_compressed_document(&raw_client, addr, cookie, encoding).await?;
    }
    Ok(())
}

/// Checks that the document is sent with the requested content encoding.
async fn check_compressed_document(
    raw_client: &Client,
    addr: SocketAddr,
    cookie: &str,
    encoding: &str,
) -> anyhow::Result<()> {
    let compressed = raw_client
        .get(format!("http://{addr}/api/openapi.json"))
        .header(COOKIE, cookie)
        .header("accept-encoding", encoding)
        .send()
        .await?;
    assert_eq!(compressed.status(), StatusCode::OK);
    assert_eq!(
        header_value(&compressed, "content-encoding"),
        Some(encoding)
    );
    Ok(())
}

/// Checks that the docs page is HTML and cannot be framed.
async fn check_docs_page(client: &Client, addr: SocketAddr, cookie: &str) -> anyhow::Result<()> {
    let docs = client
        .get(format!("http://{addr}/api/docs/"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(docs.status(), StatusCode::OK);
    assert!(content_type(&docs).starts_with("text/html"));
    assert_eq!(header_value(&docs, "x-frame-options"), Some("DENY"));
    assert_eq!(
        header_value(&docs, "content-security-policy"),
        Some("frame-ancestors 'none'")
    );
    Ok(())
}

/// Source: the OWASP HTTP Headers Cheat Sheet: every response sends
/// `X-Content-Type-Options: nosniff`, so a browser never runs a download or an error text as a
/// page of the panel. The paths cover the API, a refused request, a download, an unknown API
/// path and the redirect of a signed-out WebUI route.
async fn check_no_sniffing(addr: SocketAddr, cookie: &str) -> anyhow::Result<()> {
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    for (path, cookie, expected) in [
        ("/api/ports", cookie, StatusCode::OK),
        ("/api/ports", "", StatusCode::UNAUTHORIZED),
        ("/api/config/backup", cookie, StatusCode::OK),
        ("/api/no-such-route", cookie, StatusCode::NOT_FOUND),
        ("/ports", "", StatusCode::SEE_OTHER),
    ] {
        let response = client
            .get(format!("http://{addr}{path}"))
            .header(COOKIE, cookie)
            .send()
            .await?;
        assert_eq!(response.status(), expected, "{path}");
        assert_eq!(
            header_value(&response, "x-content-type-options"),
            Some("nosniff"),
            "{path}"
        );
    }
    Ok(())
}

/// Checks that the health and readiness routes answer without a session.
async fn check_health_routes(client: &Client, addr: SocketAddr) -> anyhow::Result<()> {
    let healthz = client.get(format!("http://{addr}/healthz")).send().await?;
    assert_eq!(healthz.status(), StatusCode::OK);
    let healthz_body: Value = healthz.json().await?;
    assert_eq!(healthz_body["status"], "ok");

    let readyz = client.get(format!("http://{addr}/readyz")).send().await?;
    assert_eq!(readyz.status(), StatusCode::OK);
    let readyz_body: Value = readyz.json().await?;
    assert_eq!(readyz_body["status"], "ready");
    Ok(())
}

/// Checks that the routes still answer after the router records them in the document.
async fn check_routes_still_answer(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
) -> anyhow::Result<()> {
    // The routes still answer after the router records them in the document.
    assert_eq!(status(client, addr, "/api/ports", Some(cookie)).await?, 200);
    let events = client
        .get(format!("http://{addr}/api/events"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(events.status(), StatusCode::OK);
    assert!(content_type(&events).starts_with("text/event-stream"));
    Ok(())
}

/// The health and readiness routes answer without a session, so the document must say so: an
/// operation without its own `security` takes the requirement of the document, and only an
/// empty requirement (`{}`) makes it public (OpenAPI 3.1, Operation Object, `security`). A
/// generated client would else send the session of the user to a probe, or refuse to call it.
fn check_probes_are_public(document: &Value) {
    assert!(
        document["security"]
            .as_array()
            .is_some_and(|all| !all.is_empty()),
        "the document has no default security requirement"
    );
    for path in ["/healthz", "/readyz"] {
        let security = &document["paths"][path]["get"]["security"];
        assert_eq!(security, &serde_json::json!([{}]), "{path}");
    }
}

/// A client reads the answers of an operation from its `responses` (OpenAPI 3.1, Responses
/// Object: the document should cover the known errors). An operation that asks for a session
/// can answer with every status of an API error: a conflict is 409, a body over the limit 413,
/// a banned address 429, a failed service 502 or 503. Each must be there with the error schema.
fn check_error_statuses(document: &Value) {
    let paths = document["paths"].as_object().expect("paths is an object");
    let operations = paths.iter().flat_map(|(path, item)| {
        HTTP_METHODS
            .iter()
            .filter_map(move |method| Some((path, *method, item.get(*method)?)))
    });
    let mut checked = 0;
    let mut missing = Vec::new();
    for (path, method, operation) in operations {
        if operation["security"] == serde_json::json!([{}]) {
            continue;
        }
        checked += 1;
        // 415 and 422 are the answers of a request body that the server could not read.
        for status in r3v3rs3_api::error::ERROR_STATUSES
            .into_iter()
            .chain([415, 422])
        {
            let schema = &operation["responses"][status.to_string()]["content"]["application/json"]
                ["schema"]["$ref"];
            if schema != "#/components/schemas/ErrorMessage" {
                missing.push(format!("{method} {path} {status}"));
            }
        }
    }
    assert!(checked > 250, "checked only {checked} operations");
    assert!(missing.is_empty(), "undocumented: {missing:#?}");
}

/// The connection decides whether the session cookie is `Secure`, never the request body. A
/// field that claims to switch it off must not be part of the sign-in request.
fn check_login_request(document: &Value) {
    let schema = &document["components"]["schemas"]["LoginRequest"];
    assert!(schema.is_object(), "no LoginRequest schema");
    let text = schema.to_string();
    assert!(text.contains("username"), "{text}");
    assert!(!text.contains("insecure"), "{text}");
}

fn check_document(document: &Value) {
    let expected = OPERATIONS
        .iter()
        .map(|(method, path)| (method.to_string(), path.to_string()))
        .collect::<BTreeSet<_>>();
    let operations = operations(document);
    let listed = operations
        .iter()
        .map(|(method, path, _)| (method.clone(), path.clone()))
        .collect::<BTreeSet<_>>();
    assert_eq!(listed, expected);

    let operation_ids = operations
        .iter()
        .map(|(_, _, id)| id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        operation_ids.len(),
        OPERATIONS.len(),
        "operation ids repeat"
    );
    check_operation_verbs(&operation_ids);
    check_audit_action_names(&operation_ids);

    assert_eq!(document["info"]["version"], env!("CARGO_PKG_VERSION"));
    let session = &document["components"]["securitySchemes"]["session"];
    assert_eq!(session["in"], "cookie");
    // The name is the panel's own, so the proxy can keep it away from the apps.
    assert_eq!(session["name"], "r3v3rs3_token");
    check_probes_are_public(document);
    check_error_statuses(document);
    check_login_request(document);

    let mut references = Vec::new();
    collect_references(document, &mut references);
    assert!(!references.is_empty());
    for reference in references {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .unwrap_or_else(|| panic!("unexpected reference {reference}"));
        assert!(
            document["components"]["schemas"].get(name).is_some(),
            "missing schema {name}"
        );
    }
}

/// The verbs an operation id may start with. Project naming rule: one verb per action, so
/// synonyms such as `add`, `put`, `new` and `set` are not on the list, and an id without a verb
/// (`app_logs_live`) fails. MCP tool names and CLI commands derive from these ids.
const OPERATION_VERBS: &[&str] = &[
    "analyze",
    "apply",
    "approve",
    "archive",
    "authorize",
    "backup",
    "cancel",
    "check",
    "clone",
    "complete",
    "create",
    "delete",
    "deploy",
    "diff",
    "dismiss",
    "download",
    "drain",
    "export",
    "generate",
    "get",
    "import",
    "install",
    "invoke",
    "issue",
    "list",
    "login",
    "logout",
    "open",
    "preview",
    "purge",
    "quarantine",
    "receive",
    "refresh",
    "reflect",
    "register",
    "reject",
    "replay",
    "request",
    "reset",
    "resolve",
    "restart",
    "restore",
    "revoke",
    "rollback",
    "rotate",
    "run",
    "start",
    "stop",
    "stream",
    "subscribe",
    "sync",
    "terminate",
    "test",
    "unban",
    "undrain",
    "unquarantine",
    "update",
    "upgrade",
    "upload",
    "vacuum",
    "verify",
];

/// Operation ids outside the verb rule: the Kubernetes probe names that load balancers expect.
const VERB_EXCEPTIONS: &[&str] = &["healthz", "readyz"];

fn check_operation_verbs(operation_ids: &BTreeSet<String>) {
    let wrong = operation_ids
        .iter()
        .filter(|id| !VERB_EXCEPTIONS.contains(&id.as_str()))
        .filter(|id| !OPERATION_VERBS.contains(&id.split('_').next().unwrap_or_default()))
        .collect::<Vec<_>>();
    assert!(
        wrong.is_empty(),
        "operation ids without an allowed verb: {wrong:?}"
    );
}

/// Audit actions that no API operation records, each with its reason.
const AUDIT_EVENTS: &[(&str, &str)] = &[
    (
        "login_failed",
        "a refused sign-in, recorded by the login operation",
    ),
    (
        "enroll_agent",
        "an agent enrolling itself over its mTLS link",
    ),
    (
        "skip_stopped_app",
        "the platform skipping an automatic job of a stopped app",
    ),
];

/// Project naming rule: an audit action carries the operation id of the API operation that
/// records it, the same name its MCP tool and CLI command derive from.
fn check_audit_action_names(operation_ids: &BTreeSet<String>) {
    let events = AUDIT_EVENTS
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>();
    let wrong = r3v3rs3_api::audit::AuditAction::ALL
        .iter()
        .filter_map(|action| {
            serde_json::to_value(action)
                .ok()?
                .as_str()
                .map(str::to_string)
        })
        .filter(|name| !operation_ids.contains(name) && !events.contains(&name.as_str()))
        .collect::<Vec<_>>();
    assert!(
        wrong.is_empty(),
        "audit actions without an operation: {wrong:?}"
    );
}

/// Returns the method, the path and the operation id of every operation in the document.
fn operations(document: &Value) -> Vec<(String, String, String)> {
    let paths = document["paths"].as_object().expect("paths is an object");
    paths
        .iter()
        .flat_map(|(path, item)| {
            HTTP_METHODS.iter().filter_map(move |method| {
                let operation = item.get(*method)?;
                let id = operation["operationId"].as_str()?.to_string();
                Some((method.to_string(), path.clone(), id))
            })
        })
        .collect()
}

fn collect_references(value: &Value, references: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("$ref") {
                references.push(reference.clone());
            }
            map.values()
                .for_each(|child| collect_references(child, references));
        }
        Value::Array(items) => items
            .iter()
            .for_each(|child| collect_references(child, references)),
        _ => {}
    }
}

async fn status(
    client: &Client,
    addr: SocketAddr,
    path: &str,
    cookie: Option<&str>,
) -> anyhow::Result<u16> {
    let mut request = client.get(format!("http://{addr}{path}"));
    if let Some(cookie) = cookie {
        request = request.header(COOKIE, cookie);
    }
    Ok(request.send().await?.status().as_u16())
}

fn content_type(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}
