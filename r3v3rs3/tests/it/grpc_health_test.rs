use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, post};
use r3v3rs3::admin::start_admin;
use r3v3rs3::config::new_appinfo;
use r3v3rs3::grpc::health::check_grpc_health;
use r3v3rs3::log::DatabaseLayer;
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::grpc::{GrpcHealthCheckRequest, GrpcHealthCheckResponse, GrpcServingStatus};
use r3v3rs3_api::proxy::{HttpProxy, ProxyEntry, ProxyKind, Server};
use r3v3rs3_api::upstream::HealthCheck;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{
    TestStorage, admin_session_cookie, alloc_tcp_port, http_port_entry, http_proxy_entry,
    http_route, serve_http_upstream, session_cookie, wait_for_listener, with_server,
};

fn init_crypto_provider() {
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn make_grpc_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(0x00);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

#[tokio::test]
async fn test_grpc_health_check_statuses() -> anyhow::Result<()> {
    init_crypto_provider();
    // Upstream 1: Returns SERVING (1)
    let app_serving = Router::new().route(
        "/grpc.health.v1.Health/Check",
        post(|headers: HeaderMap, _body: Bytes| async move {
            assert_eq!(
                headers.get("content-type").and_then(|v| v.to_str().ok()),
                Some("application/grpc")
            );
            let mut res_headers = HeaderMap::new();
            res_headers.insert("content-type", HeaderValue::from_static("application/grpc"));
            res_headers.insert("grpc-status", HeaderValue::from_static("0"));
            let body = make_grpc_frame(&[0x08, 0x01]);
            (res_headers, body).into_response()
        }),
    );

    // Upstream 2: Returns NOT_SERVING (2)
    let app_not_serving = Router::new().route(
        "/grpc.health.v1.Health/Check",
        post(|_headers: HeaderMap, _body: Bytes| async move {
            let mut res_headers = HeaderMap::new();
            res_headers.insert("content-type", HeaderValue::from_static("application/grpc"));
            res_headers.insert("grpc-status", HeaderValue::from_static("0"));
            let body = make_grpc_frame(&[0x08, 0x02]);
            (res_headers, body).into_response()
        }),
    );

    // Upstream 3: Returns gRPC UNIMPLEMENTED (12)
    let app_unimplemented = Router::new().route(
        "/grpc.health.v1.Health/Check",
        post(|_headers: HeaderMap, _body: Bytes| async move {
            let mut res_headers = HeaderMap::new();
            res_headers.insert("content-type", HeaderValue::from_static("application/grpc"));
            res_headers.insert("grpc-status", HeaderValue::from_static("12"));
            res_headers.insert(
                "grpc-message",
                HeaderValue::from_static("service not found"),
            );
            (res_headers, Bytes::new()).into_response()
        }),
    );

    let upstream1 = serve_http_upstream(app_serving).await?;
    let upstream2 = serve_http_upstream(app_not_serving).await?;
    let upstream3 = serve_http_upstream(app_unimplemented).await?;

    let client = reqwest::Client::builder().build()?;

    // 1. Check serving upstream
    let res1 = check_grpc_health(&client, upstream1.as_str(), "")
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    assert!(res1.healthy);
    assert_eq!(res1.status, GrpcServingStatus::Serving);
    assert_eq!(res1.grpc_status, 0);

    // 2. Check not serving upstream
    let res2 = check_grpc_health(&client, upstream2.as_str(), "my.service")
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    assert!(!res2.healthy);
    assert_eq!(res2.status, GrpcServingStatus::NotServing);
    assert_eq!(res2.grpc_status, 0);

    // 3. Check unimplemented upstream
    let res3 = check_grpc_health(&client, upstream3.as_str(), "")
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    assert!(!res3.healthy);
    assert_eq!(res3.status, GrpcServingStatus::Unknown);
    assert_eq!(res3.grpc_status, 12);
    assert_eq!(res3.grpc_status_name, "UNIMPLEMENTED");
    assert_eq!(res3.grpc_message.as_deref(), Some("service not found"));

    Ok(())
}

/// Builds a `Health/Check` handler that answers with grpc-status 0 and the serving status
/// `status` (1 SERVING, 2 NOT_SERVING).
fn grpc_health_check(status: u8) -> MethodRouter {
    post(move |_headers: HeaderMap, _body: Bytes| async move {
        let mut res_headers = HeaderMap::new();
        res_headers.insert("content-type", HeaderValue::from_static("application/grpc"));
        res_headers.insert("grpc-status", HeaderValue::from_static("0"));
        let body = make_grpc_frame(&[0x08, status]);
        (res_headers, body).into_response()
    })
}

#[tokio::test]
async fn test_admin_api_grpc_health_endpoints() -> anyhow::Result<()> {
    init_crypto_provider();
    let dir = std::env::temp_dir().join(format!("r3v3rs3-grpc-health-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let app_serving = Router::new().route("/grpc.health.v1.Health/Check", grpc_health_check(0x01));

    let upstream = serve_http_upstream(app_serving).await?;
    let proxy_port = alloc_tcp_port().await?;
    let admin_port = alloc_tcp_port().await?;
    let admin_addr = admin_port.socket_addr();

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream.as_str(), None)],
        health_check: HealthCheck {
            grpc_service: Some("helloworld.Greeter".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };

    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .account("editor", "editor-secret", Role::Editor, None)
        .ports(vec![http_port_entry("http", &proxy_port)])
        .proxies(vec![http_proxy_entry("grpcprox", "http", proxy)])
        .build();

    let app_info = new_appinfo(&dir, &dir);
    with_server(storage, |channels| async move {
        tokio::spawn(start_admin(
            app_info,
            admin_addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(admin_addr).await?;
        check_grpc_endpoints_by_role(admin_addr, &upstream).await
    })
    .await?;

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The admin reaches the standalone and the proxy endpoints; the editor only the proxy ones.
async fn check_grpc_endpoints_by_role(
    admin_addr: std::net::SocketAddr,
    upstream: &url::Url,
) -> anyhow::Result<()> {
    let cookie = admin_session_cookie(admin_addr).await?;
    let client = reqwest::Client::new();
    let base_url = format!("http://{admin_addr}");
    check_standalone_grpc_health(&client, &base_url, &cookie, upstream).await?;
    check_proxy_grpc_health(&client, &base_url, &cookie).await?;
    let editor = session_cookie(admin_addr, "editor", "editor-secret").await?;
    refuse_standalone_grpc_to_editor(&client, &base_url, &editor, upstream).await?;
    check_proxy_grpc_health(&client, &base_url, &editor).await
}

/// Checks that POST /api/grpc/health reports the upstream as serving.
async fn check_standalone_grpc_health(
    client: &reqwest::Client,
    base_url: &str,
    cookie: &str,
    upstream: &url::Url,
) -> anyhow::Result<()> {
    let standalone_req = GrpcHealthCheckRequest {
        target_url: Some(upstream.to_string()),
        service: Some("helloworld.Greeter".to_string()),
    };
    let res = client
        .post(format!("{base_url}/api/grpc/health"))
        .header("Cookie", cookie)
        .json(&standalone_req)
        .send()
        .await?;

    assert_eq!(res.status(), StatusCode::OK);
    let check_res: GrpcHealthCheckResponse = res.json().await?;
    assert!(check_res.healthy);
    assert_eq!(check_res.status, GrpcServingStatus::Serving);
    Ok(())
}

/// The standalone gRPC endpoints send a request to any address the caller names, so only an
/// admin may use them; an editor reaches gRPC only through a proxy, whose upstreams bound the
/// target (server-side request forgery, OWASP A10:2021).
async fn refuse_standalone_grpc_to_editor(
    client: &reqwest::Client,
    base_url: &str,
    cookie: &str,
    upstream: &url::Url,
) -> anyhow::Result<()> {
    let target = upstream.to_string();
    let bodies = [
        ("health", serde_json::json!({ "target_url": target })),
        ("reflect", serde_json::json!({ "target_url": target })),
        (
            "invoke",
            serde_json::json!({ "target_url": target, "service": "demo.Echo", "method": "Say",
                "payload": {}, "metadata": {} }),
        ),
    ];
    for (endpoint, body) in bodies {
        let res = client
            .post(format!("{base_url}/api/grpc/{endpoint}"))
            .header("Cookie", cookie)
            .json(&body)
            .send()
            .await?;
        assert_eq!(
            res.status(),
            StatusCode::FORBIDDEN,
            "editor reached /api/grpc/{endpoint}"
        );
    }
    Ok(())
}

/// Checks that POST /api/proxies/{id}/grpc/health reports the proxy upstream as serving.
async fn check_proxy_grpc_health(
    client: &reqwest::Client,
    base_url: &str,
    cookie: &str,
) -> anyhow::Result<()> {
    let res_proxy = client
        .post(format!("{base_url}/api/proxies/grpcprox/grpc/health"))
        .header("Cookie", cookie)
        .json(&serde_json::json!({}))
        .send()
        .await?;

    assert_eq!(res_proxy.status(), StatusCode::OK);
    let proxy_check_res: GrpcHealthCheckResponse = res_proxy.json().await?;
    assert!(proxy_check_res.healthy);
    assert_eq!(proxy_check_res.status, GrpcServingStatus::Serving);
    Ok(())
}

const SERVER_PASSWORD: &str = "server-password";

fn with_credentials(mut url: url::Url) -> anyhow::Result<url::Url> {
    url.set_username("svc")
        .and_then(|()| url.set_password(Some(SERVER_PASSWORD)))
        .map_err(|()| anyhow::anyhow!("the URL cannot hold credentials"))?;
    Ok(url)
}

/// An upstream server that answers SERVING only to the credentials of its URL (RFC 7617).
fn grpc_health_with_basic_auth() -> MethodRouter {
    use base64::Engine as _;
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("svc:{SERVER_PASSWORD}"));
    let expected = format!("Basic {credentials}");
    post(move |headers: HeaderMap, _body: Bytes| async move {
        let sent = headers.get("authorization").and_then(|v| v.to_str().ok());
        if sent != Some(expected.as_str()) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let body = make_grpc_frame(&[0x08, 0x01]);
        ([("content-type", "application/grpc")], body).into_response()
    })
}

/// Source: OWASP API3:2023. An account with Read permission may check the health of a server of a
/// proxy, but must not learn the password of its URL: not from the proxy, not from an error, and
/// not by a guess that the server confirms.
#[tokio::test]
async fn a_viewer_checks_a_server_with_credentials_and_never_sees_them() -> anyhow::Result<()> {
    init_crypto_provider();
    let dir = std::env::temp_dir().join(format!("r3v3rs3-grpc-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let (storage, live) = storage_with_server_credentials().await?;
    let admin_addr = alloc_tcp_port().await?.socket_addr();
    let app_info = new_appinfo(&dir, &dir);
    with_server(storage, |channels| async move {
        tokio::spawn(start_admin(
            app_info,
            admin_addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        check_viewer(admin_addr, &live).await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

async fn check_viewer(admin_addr: SocketAddr, live: &url::Url) -> anyhow::Result<()> {
    wait_for_listener(admin_addr).await?;
    let viewer = ViewerApi {
        cookie: session_cookie(admin_addr, "viewer", "viewer-secret").await?,
        base: format!("http://{admin_addr}/api/proxies"),
    };
    check_shown_server_url(&viewer, live).await?;
    check_grpc_errors(&viewer).await
}

/// A proxy with a server that answers, a proxy with a closed port, and the URL of the first server.
async fn storage_with_server_credentials() -> anyhow::Result<(TestStorage, url::Url)> {
    let app = Router::new().route(
        "/grpc.health.v1.Health/Check",
        grpc_health_with_basic_auth(),
    );
    let live = with_credentials(serve_http_upstream(app).await?)?;
    let closed = with_credentials(alloc_tcp_port().await?.http_url("/"))?;
    let port = alloc_tcp_port().await?;
    let proxy = |vhost: &str, url: &url::Url| HttpProxy {
        vhosts: vec![vhost.parse().unwrap()],
        routes: vec![http_route("/", url.as_str(), None)],
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .account("viewer", "viewer-secret", Role::Viewer, None)
        .ports(vec![http_port_entry("http", &port)])
        .proxies(vec![
            http_proxy_entry("live", "http", proxy("live.example.com", &live)),
            http_proxy_entry("closed", "http", proxy("closed.example.com", &closed)),
        ])
        .build();
    Ok((storage, live))
}

struct ViewerApi {
    cookie: String,
    base: String,
}

impl ViewerApi {
    /// Sends the gRPC request and returns the status and the text of the answer.
    async fn grpc(&self, path: &str, target: Option<&str>) -> anyhow::Result<(StatusCode, String)> {
        let res = reqwest::Client::new()
            .post(format!("{}/{path}", self.base))
            .header("Cookie", &self.cookie)
            .json(&serde_json::json!({ "target_url": target }))
            .send()
            .await?;
        Ok((res.status(), res.text().await?))
    }

    /// The URL of the first server of the proxy, as the API shows it.
    async fn shown_server(&self, id: &str) -> anyhow::Result<String> {
        let entry: ProxyEntry = reqwest::Client::new()
            .get(format!("{}/{id}", self.base))
            .header("Cookie", &self.cookie)
            .send()
            .await?
            .json()
            .await?;
        match entry.proxy.kind {
            ProxyKind::Http(http) => Ok(http.routes[0].servers[0].url.to_string()),
            _ => anyhow::bail!("expected an HTTP proxy"),
        }
    }
}

/// The shown URL reaches the server with its stored credentials. A wrong password gets the same
/// answer as the shown URL, so it tells nothing.
async fn check_shown_server_url(viewer: &ViewerApi, live: &url::Url) -> anyhow::Result<()> {
    let shown = viewer.shown_server("live").await?;
    assert!(!shown.contains(SERVER_PASSWORD), "{shown}");
    let guess = live.as_str().replace(SERVER_PASSWORD, "wrong-guess");
    for target in [None, Some(shown.as_str()), Some(guess.as_str())] {
        let (status, text) = viewer.grpc("live/grpc/health", target).await?;
        assert_eq!(status, StatusCode::OK, "{target:?}: {text}");
        let health: GrpcHealthCheckResponse = serde_json::from_str(&text)?;
        assert!(health.healthy, "{target:?}: {text}");
    }
    let other = "http://[REDACTED]@evil.example.com/";
    let (status, _) = viewer.grpc("live/grpc/health", Some(other)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

async fn check_grpc_errors(viewer: &ViewerApi) -> anyhow::Result<()> {
    for path in ["closed/grpc/health", "closed/grpc/reflect"] {
        let (status, text) = viewer.grpc(path, None).await?;
        assert!(!status.is_success(), "{path}: {text}");
        assert!(text.contains("localhost"), "{path}: {text}");
        assert!(!text.contains(SERVER_PASSWORD), "{path}: {text}");
    }
    Ok(())
}

#[tokio::test]
async fn test_proxy_grpc_active_health_check_failover() -> anyhow::Result<()> {
    init_crypto_provider();

    // Server 1 (first in list): Returns NOT_SERVING (2)
    let app_sick = Router::new()
        .route("/grpc.health.v1.Health/Check", grpc_health_check(0x02))
        .route("/", axum::routing::get(|| async { "sick" }));

    // Server 2: Returns SERVING (1)
    let app_live = Router::new()
        .route("/grpc.health.v1.Health/Check", grpc_health_check(0x01))
        .route("/", axum::routing::get(|| async { "live" }));

    let upstream_sick = serve_http_upstream(app_sick).await?;
    let upstream_live = serve_http_upstream(app_live).await?;
    let proxy_port = alloc_tcp_port().await?;

    let proxy = failover_proxy(&upstream_sick, &upstream_live)?;

    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("http", &proxy_port)])
        .proxies(vec![http_proxy_entry("grpc-fo", "http", proxy)])
        .build();

    with_server(storage, |_channels| async move {
        let body = wait_for_live_body(proxy_port.http_url("/")).await;
        assert_eq!(body, "live");
        Ok(())
    })
    .await
}

/// Builds a proxy with the sick server first and the live server second, with the `First`
/// load balancing and an active gRPC health check every 150 ms.
fn failover_proxy(upstream_sick: &url::Url, upstream_live: &url::Url) -> anyhow::Result<HttpProxy> {
    use r3v3rs3_api::upstream::LoadBalancing;

    let servers = vec![
        Server::new(upstream_sick.as_str().parse()?),
        Server::new(upstream_live.as_str().parse()?),
    ];

    let mut route = http_route("/", upstream_sick.as_str(), None);
    route.servers = servers;

    Ok(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![route],
        load_balancing: LoadBalancing::First,
        health_check: HealthCheck {
            max_fails: 0,
            fail_timeout: Duration::from_secs(30),
            interval: Duration::from_millis(150),
            timeout: Duration::from_secs(1),
            grpc_service: Some("".to_string()),
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Sends up to 50 requests, 100 ms apart, until the proxy answers "live". Returns the last body.
async fn wait_for_live_body(url: url::Url) -> String {
    let client = reqwest::Client::new();
    let mut body = String::new();
    for _ in 0..50 {
        if let Some(text) = fetch_text(&client, &url).await {
            body = text;
            if body == "live" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    body
}

/// Sends a GET with `Host: localhost` and returns the body, or `None` when the request fails.
async fn fetch_text(client: &reqwest::Client, url: &url::Url) -> Option<String> {
    let res = client
        .get(url.clone())
        .header("Host", "localhost")
        .send()
        .await
        .ok()?;
    res.text().await.ok()
}
