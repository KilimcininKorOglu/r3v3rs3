//! Integration tests for the real-time access log and traffic streaming API.

use r3v3rs3::admin::start_admin;
use r3v3rs3::config::new_appinfo;
use r3v3rs3::log::DatabaseLayer;
use r3v3rs3::proxy::access_log::record;
use r3v3rs3::server::Server;
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::traffic::AccessLogEntry;
use reqwest::header::COOKIE;
use reqwest::{Client, StatusCode};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, alloc_tcp_port, login_when_allowed, wait_for_listener};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> anyhow::Result<Self> {
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let path = std::env::temp_dir().join(format!("r3v3rs3-{name}-{unique}"));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A random id. `ShortId::new()` is the zero id, the same in every test.
fn random_id() -> ShortId {
    ShortId::from(rand::random::<[u8; 7]>())
}

/// The accounts of the tests. `scoped` sees only a proxy that no entry of the tests belongs to;
/// `editor` sees every proxy but is no admin; `viewer` only reads.
fn accounts() -> common::TestStorageBuilder {
    TestStorage::builder()
        .account("admin", "password", Role::Admin, None)
        .account("editor", "password", Role::Editor, None)
        .account("viewer", "password", Role::Viewer, None)
        .account(
            "scoped",
            "password",
            Role::Editor,
            Some(std::collections::BTreeSet::from([random_id()])),
        )
}

async fn with_admin<F, O>(dir: &Path, func: F) -> anyhow::Result<()>
where
    F: FnOnce(SocketAddr) -> O,
    O: Future<Output = anyhow::Result<()>>,
{
    with_admin_storage(dir, accounts().build(), func).await
}

async fn with_admin_storage<F, O>(dir: &Path, storage: TestStorage, func: F) -> anyhow::Result<()>
where
    F: FnOnce(SocketAddr) -> O,
    O: Future<Output = anyhow::Result<()>>,
{
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let addr = alloc_tcp_port().await?.socket_addr();
    let (server, channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    tokio::spawn(start_admin(
        new_appinfo(dir, dir),
        addr,
        channels.command,
        channels.callback,
        channels.event.clone(),
        channels.accounts.clone(),
    ));
    wait_for_listener(addr).await?;
    let result = func(addr).await;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    result
}

/// The access log is one store for the whole process, and the proxy tests of the other files
/// write into it while this test runs. Every entry of this test carries its own resource id,
/// and every query filters on it.
fn sample_log(
    resource: ShortId,
    status: u16,
    uri: &str,
    method: &str,
    country: Option<&str>,
) -> AccessLogEntry {
    AccessLogEntry {
        id: 0,
        timestamp: OffsetDateTime::now_utc(),
        resource_id: Some(resource),
        client_ip: "10.0.0.42".to_string(),
        method: method.to_string(),
        host: "app.example.com".to_string(),
        uri: uri.to_string(),
        status,
        latency_ms: 15.2,
        proto: "HTTP/1.1".to_string(),
        error: None,
        country: country.map(ToString::to_string),
        request_headers: vec![r3v3rs3_api::traffic::HeaderEntry::new("X-Test", "value")],
        response_headers: vec![r3v3rs3_api::traffic::HeaderEntry::new(
            "Content-Type",
            "application/json",
        )],
        request_body: Some("{\"test\":true}".to_string()),
        response_body: None,
        content_type: Some("application/json".to_string()),
        is_websocket: Some(false),
    }
}

async fn verify_list(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    resource: ShortId,
) -> anyhow::Result<()> {
    let unauth = client
        .get(format!("http://{addr}/api/traffic"))
        .send()
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let resp = client
        .get(format!("http://{addr}/api/traffic?resource_id={resource}"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let items: Vec<AccessLogEntry> = resp.json().await?;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].status, 500);
    Ok(())
}

async fn verify_filters_and_sse(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    resource: ShortId,
) -> anyhow::Result<()> {
    let filtered_status: Vec<AccessLogEntry> = client
        .get(format!(
            "http://{addr}/api/traffic?resource_id={resource}&status=404"
        ))
        .header(COOKIE, cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(filtered_status.len(), 1);
    assert_eq!(filtered_status[0].uri, "/unknown/endpoint");

    let filtered_search: Vec<AccessLogEntry> = client
        .get(format!(
            "http://{addr}/api/traffic?resource_id={resource}&search=health"
        ))
        .header(COOKIE, cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(filtered_search.len(), 1);

    let sse = client
        .get(format!("http://{addr}/api/traffic/live"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(sse.status(), StatusCode::OK);
    Ok(())
}

async fn verify_geo(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    resource: ShortId,
) -> anyhow::Result<()> {
    let unauth = client
        .get(format!("http://{addr}/api/traffic/geo"))
        .send()
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let geo: r3v3rs3_api::traffic::TrafficGeoDistribution = client
        .get(format!(
            "http://{addr}/api/traffic/geo?resource_id={resource}"
        ))
        .header(COOKIE, cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(geo.total_resolved, 2);
    assert_eq!(geo.top_countries.len(), 1);
    assert_eq!(geo.top_countries[0].country, "TR");
    assert_eq!(geo.top_countries[0].count, 2);
    Ok(())
}

async fn verify_get_entry_and_replay(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    resource: ShortId,
) -> anyhow::Result<()> {
    let items: Vec<AccessLogEntry> = client
        .get(format!("http://{addr}/api/traffic?resource_id={resource}"))
        .header(COOKIE, cookie)
        .send()
        .await?
        .json()
        .await?;
    let first = &items[0];
    let single: AccessLogEntry = client
        .get(format!("http://{addr}/api/traffic/{}", first.id))
        .header(COOKIE, cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(single.id, first.id);
    assert_eq!(single.request_headers.len(), 1);
    assert_eq!(single.request_body.as_deref(), Some("{\"test\":true}"));

    let not_found = client
        .get(format!("http://{addr}/api/traffic/999999"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    let replay_req = r3v3rs3_api::traffic::RequestReplayRequest {
        method: "GET".to_string(),
        url: format!("http://{addr}/api/traffic?resource_id={resource}"),
        headers: vec![r3v3rs3_api::traffic::HeaderEntry::new("Cookie", cookie)],
        body: None,
        timeout_ms: Some(5000),
        allow_internal: true,
        insecure_skip_verify: false,
    };
    let replay_resp: r3v3rs3_api::traffic::RequestReplayResponse = client
        .post(format!("http://{addr}/api/traffic/replay"))
        .header(COOKIE, cookie)
        .json(&replay_req)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(replay_resp.status, 200);
    assert!(replay_resp.latency_ms > 0.0);
    assert!(replay_resp.body.contains("app.example.com"));
    Ok(())
}

/// A redirect names an address that the destination check never saw, so a replay that follows it
/// lets any public server send r3v3rs3 to an internal address (OWASP SSRF Prevention: disable the
/// support for redirects). The admin gets the answer of the target itself (RFC 9110, 15.4.3).
#[tokio::test]
async fn a_replay_does_not_follow_a_redirect() -> anyhow::Result<()> {
    use reqwest::header::LOCATION;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDir::new("traffic-redirect-test")?;
    with_admin(&dir.0, |addr| async move {
        let reached = Arc::new(AtomicUsize::new(0));
        let counter = reached.clone();
        let internal = common::serve_http_upstream(axum::Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { "internal" }
        }))
        .await?;
        let location = internal.to_string();
        let answer = (StatusCode::FOUND, [(LOCATION, location.clone())]);
        let target = common::serve_http_upstream(
            axum::Router::new().fallback(move || std::future::ready(answer.clone())),
        )
        .await?;

        let cookie = login_when_allowed(addr, "admin", "password").await?;
        let replayed: r3v3rs3_api::traffic::RequestReplayResponse = Client::new()
            .post(format!("http://{addr}/api/traffic/replay"))
            .header(COOKIE, cookie)
            .json(&serde_json::json!({
                "method": "GET", "url": target.to_string(), "headers": [], "allow_internal": true,
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(reached.load(Ordering::SeqCst), 0, "{replayed:?}");
        assert_eq!(replayed.status, 302, "{replayed:?}");
        let shown = replayed.headers.iter().find(|h| h.name == "location");
        assert_eq!(shown.map(|h| h.value.as_str()), Some(location.as_str()));
        Ok(())
    })
    .await
}

/// Sends a replay as the admin. `changes` replaces fields of a valid request to `target`.
async fn send_replay(
    addr: SocketAddr,
    cookie: &str,
    target: &str,
    changes: serde_json::Value,
) -> anyhow::Result<reqwest::Response> {
    let mut request = serde_json::json!({
        "method": "GET", "url": target, "headers": [], "allow_internal": true,
    });
    if let (Some(request), serde_json::Value::Object(changes)) = (request.as_object_mut(), changes)
    {
        request.extend(changes);
    }
    let sent = Client::new()
        .post(format!("http://{addr}/api/traffic/replay"))
        .header(COOKIE, cookie)
        .json(&request)
        .send();
    Ok(sent.await?)
}

/// Source: RFC 9110 section 15.5.1 (400 for a request that the client must correct) and section
/// 9.1 (the method is the semantics of the request, so another one must not take its place). The
/// admin must learn what to correct, and nothing reaches the target.
#[tokio::test]
async fn a_replay_names_what_is_wrong_with_the_request() -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDir::new("traffic-invalid-replay-test")?;
    with_admin(&dir.0, |addr| async move {
        let reached = Arc::new(AtomicUsize::new(0));
        let counter = reached.clone();
        let target = common::serve_http_upstream(axum::Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { "reached" }
        }))
        .await?;
        let cookie = login_when_allowed(addr, "admin", "password").await?;
        for (changes, reason) in [
            (serde_json::json!({"method": ""}), "method"),
            (serde_json::json!({"method": "G ET"}), "method"),
            (serde_json::json!({"url": "no url"}), "URL"),
            (serde_json::json!({"url": "ftp://example.com/"}), "scheme"),
            (
                serde_json::json!({"url": "http://169.254.169.254/"}),
                "metadata",
            ),
            (serde_json::json!({"allow_internal": false}), "internal"),
            (
                serde_json::json!({"headers": [{"name": "bad name", "value": "x"}]}),
                "header",
            ),
            (
                serde_json::json!({"headers": [{"name": "x-a", "value": "a\r\nx-b: c"}]}),
                "header",
            ),
        ] {
            let answer = send_replay(addr, &cookie, target.as_str(), changes.clone()).await?;
            assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "{changes}");
            let text = answer.text().await?;
            assert!(text.contains(reason), "{changes}: {text}");
        }
        assert_eq!(reached.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

/// Source: OWASP API4 (unrestricted resource consumption). The target chooses the size of its
/// response, so the server reads only a bounded part, and it says that the rest is missing.
#[tokio::test]
async fn a_replay_reads_a_bounded_part_of_the_response() -> anyhow::Result<()> {
    const SENT: usize = 8 * 1024 * 1024;
    const LIMIT: usize = 1024 * 1024;
    let dir = TempDir::new("traffic-large-replay-test")?;
    with_admin(&dir.0, |addr| async move {
        let app = axum::Router::new().fallback(|| async { "a".repeat(SENT) });
        let target = common::serve_http_upstream(app).await?;
        let cookie = login_when_allowed(addr, "admin", "password").await?;
        let answer = send_replay(addr, &cookie, target.as_str(), serde_json::json!({})).await?;
        let replayed: r3v3rs3_api::traffic::RequestReplayResponse =
            answer.error_for_status()?.json().await?;
        assert_eq!((replayed.status, replayed.body.len()), (200, LIMIT));
        assert!(replayed.error.is_some());
        Ok(())
    })
    .await
}

/// Answers one request with the start of a body and closes the connection.
async fn answer_cut_response(listener: tokio::net::TcpListener) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut stream, _) = listener.accept().await?;
    let mut request = [0u8; 4096];
    anyhow::ensure!(stream.read(&mut request).await? > 0, "no request");
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nabc")
        .await?;
    Ok(())
}

/// Source: RFC 9112 section 8. A body shorter than its `Content-Length` is an incomplete message,
/// and the admin must not take the received part for the whole response.
#[tokio::test]
async fn a_replay_reports_a_response_that_ends_early() -> anyhow::Result<()> {
    let dir = TempDir::new("traffic-cut-replay-test")?;
    with_admin(&dir.0, |addr| async move {
        let port = alloc_tcp_port().await?;
        let listener = tokio::net::TcpListener::bind(port.socket_addr()).await?;
        let server = tokio::spawn(answer_cut_response(listener));
        let cookie = login_when_allowed(addr, "admin", "password").await?;
        let target = port.http_url("/");
        let answer = send_replay(addr, &cookie, target.as_str(), serde_json::json!({})).await?;
        let replayed: r3v3rs3_api::traffic::RequestReplayResponse =
            answer.error_for_status()?.json().await?;
        server.await??;
        assert_eq!(
            (replayed.status, replayed.body.as_str()),
            (200, "abc"),
            "{replayed:?}"
        );
        assert!(replayed.error.is_some(), "{replayed:?}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn traffic_api_lists_and_filters_logs() -> anyhow::Result<()> {
    let dir = TempDir::new("traffic-test")?;
    with_admin(&dir.0, |addr| async move {
        let resource = random_id();
        record(sample_log(
            resource,
            200,
            "/api/v1/health",
            "GET",
            Some("TR"),
        ));
        record(sample_log(
            resource,
            404,
            "/unknown/endpoint",
            "GET",
            Some("TR"),
        ));
        record(sample_log(resource, 500, "/api/v1/crash", "POST", None));

        let client = Client::new();
        verify_as_admin(&client, addr, resource).await?;
        verify_other_accounts(&client, addr, resource).await
    })
    .await
}

/// Runs the checks of the admin, who sees every entry.
async fn verify_as_admin(
    client: &Client,
    addr: SocketAddr,
    resource: ShortId,
) -> anyhow::Result<()> {
    let cookie = login_when_allowed(addr, "admin", "password").await?;
    verify_list(client, addr, &cookie, resource).await?;
    verify_filters_and_sse(client, addr, &cookie, resource).await?;
    verify_geo(client, addr, &cookie, resource).await?;
    verify_get_entry_and_replay(client, addr, &cookie, resource).await?;
    verify_active_connections(client, addr, &cookie).await
}

/// Runs the checks of the accounts that are no admin.
async fn verify_other_accounts(
    client: &Client,
    addr: SocketAddr,
    resource: ShortId,
) -> anyhow::Result<()> {
    let scoped = login_when_allowed(addr, "scoped", "password").await?;
    verify_scoped_account(client, addr, &scoped, resource).await?;
    let editor = login_when_allowed(addr, "editor", "password").await?;
    verify_editor_cannot_replay(client, addr, &editor).await
}

/// An account with a proxy list must not read the requests of another proxy, and must not learn
/// that the proxy exists, so every way to its entries answers as for a missing resource.
async fn verify_scoped_account(
    client: &Client,
    addr: SocketAddr,
    scoped: &str,
    resource: ShortId,
) -> anyhow::Result<()> {
    let get = |path: String| {
        client
            .get(format!("http://{addr}{path}"))
            .header(COOKIE, scoped)
    };
    let items: Vec<AccessLogEntry> = get(format!("/api/traffic?resource_id={resource}"))
        .send()
        .await?
        .json()
        .await?;
    assert!(items.is_empty(), "{items:?}");

    let query = r3v3rs3_api::traffic::AccessLogQuery {
        resource_id: Some(resource),
        ..Default::default()
    };
    let entry = r3v3rs3::proxy::access_log::recent(&query)
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no entry of {resource}"))?;
    let status = get(format!("/api/traffic/{}", entry.id))
        .send()
        .await?
        .status();
    assert_eq!(status, StatusCode::NOT_FOUND);
    let status = get(format!("/api/traffic/geo?resource_id={resource}"))
        .send()
        .await?
        .status();
    assert_eq!(status, StatusCode::NOT_FOUND);
    verify_scoped_cannot_close(client, addr, scoped).await
}

/// Closing a connection needs the edit permission, which an editor with a proxy list does not
/// hold: the connection of another proxy, or of no proxy, stays open.
async fn verify_scoped_cannot_close(
    client: &Client,
    addr: SocketAddr,
    scoped: &str,
) -> anyhow::Result<()> {
    use r3v3rs3::proxy::connection_tracker;
    use r3v3rs3_api::traffic::ConnectionProtocol;
    for proxy_id in [Some(random_id()), None] {
        let (conn_id, _guard, cancel_rx, _, _) = connection_tracker::register(
            proxy_id,
            "test-ws",
            ConnectionProtocol::WebSocket,
            "192.168.1.51:54321",
            "10.0.0.6:8080",
        );
        let status = client
            .delete(format!("http://{addr}/api/traffic/connections/{conn_id}"))
            .header(COOKIE, scoped)
            .send()
            .await?
            .status();
        assert_eq!(status, StatusCode::FORBIDDEN, "{proxy_id:?}");
        assert!(!*cancel_rx.borrow(), "{proxy_id:?}");
    }
    Ok(())
}

/// Only an admin replays a request: the replay reaches internal addresses with the headers that
/// the caller chooses. An editor without a proxy list holds every other edit right.
async fn verify_editor_cannot_replay(
    client: &Client,
    addr: SocketAddr,
    editor: &str,
) -> anyhow::Result<()> {
    let replay = r3v3rs3_api::traffic::RequestReplayRequest {
        method: "GET".to_string(),
        url: format!("http://{addr}/healthz"),
        headers: Vec::new(),
        body: None,
        timeout_ms: Some(5000),
        allow_internal: true,
        insecure_skip_verify: false,
    };
    let status = client
        .post(format!("http://{addr}/api/traffic/replay"))
        .header(COOKIE, editor)
        .json(&replay)
        .send()
        .await?
        .status();
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

/// Lists the active connections, of one proxy when `proxy_id` is set.
async fn connections(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    proxy_id: Option<ShortId>,
) -> anyhow::Result<Vec<r3v3rs3_api::traffic::ActiveConnectionInfo>> {
    let query = proxy_id
        .map(|id| format!("?proxy_id={id}"))
        .unwrap_or_default();
    let resp = client
        .get(format!("http://{addr}/api/traffic/connections{query}"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(resp.json().await?)
}

async fn verify_active_connections(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
) -> anyhow::Result<()> {
    use r3v3rs3::proxy::connection_tracker;
    use r3v3rs3_api::traffic::ConnectionProtocol;

    let unauth = client
        .get(format!("http://{addr}/api/traffic/connections"))
        .send()
        .await?;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // The connection tracker is also one store for the whole process, so the checks filter
    // on the proxy id of this test.
    let proxy_id = random_id();
    assert!(
        connections(client, addr, cookie, Some(proxy_id))
            .await?
            .is_empty()
    );

    let (conn_id, guard, cancel_rx, sent, recv) = connection_tracker::register(
        Some(proxy_id),
        "test-ws",
        ConnectionProtocol::WebSocket,
        "192.168.1.50:54321",
        "10.0.0.5:8080",
    );
    sent.fetch_add(2048, std::sync::atomic::Ordering::Relaxed);
    recv.fetch_add(1024, std::sync::atomic::Ordering::Relaxed);

    // The list without a filter holds the connections of every test, so find this one by id.
    let items = connections(client, addr, cookie, None).await?;
    let item = items
        .iter()
        .find(|item| item.id == conn_id)
        .ok_or_else(|| anyhow::anyhow!("connection {conn_id} is not listed"))?;
    assert_eq!(item.protocol, ConnectionProtocol::WebSocket);
    assert_eq!(item.proxy_name, "test-ws");
    assert_eq!(item.bytes_sent, 2048);
    assert_eq!(item.bytes_received, 1024);
    assert_eq!(
        connections(client, addr, cookie, Some(proxy_id))
            .await?
            .len(),
        1
    );

    assert!(!*cancel_rx.borrow());
    let del_resp = client
        .delete(format!("http://{addr}/api/traffic/connections/{conn_id}"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(del_resp.status(), StatusCode::OK);
    assert!(*cancel_rx.borrow());

    drop(guard);
    let not_found_resp = client
        .delete(format!("http://{addr}/api/traffic/connections/{conn_id}"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(not_found_resp.status(), StatusCode::NOT_FOUND);

    Ok(())
}

/// Opens the live stream, records one entry of `resource`, and returns the stream text read
/// within `wait`.
async fn live_text(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    resource: ShortId,
    wait: std::time::Duration,
) -> anyhow::Result<String> {
    let mut resp = client
        .get(format!("http://{addr}/api/traffic/live"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    // The handler subscribes before it answers, so the entry is sent after the subscription.
    record(sample_log(resource, 200, "/live", "GET", None));
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + wait;
    while !text.contains(&resource.to_string()) {
        match tokio::time::timeout_at(deadline, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            _ => break,
        }
    }
    Ok(text)
}

/// The live stream follows the same scope as the list: an account with a proxy list gets no
/// entry of another proxy, while the admin gets it.
#[tokio::test]
async fn the_live_stream_keeps_the_scope_of_the_account() -> anyhow::Result<()> {
    let dir = TempDir::new("traffic-live")?;
    with_admin(&dir.0, |addr| async move {
        let client = Client::new();
        let resource = random_id();
        let admin = login_when_allowed(addr, "admin", "password").await?;
        let wait = std::time::Duration::from_secs(5);
        let seen = live_text(&client, addr, &admin, resource, wait).await?;
        assert!(seen.contains(&resource.to_string()), "{seen}");

        let scoped = login_when_allowed(addr, "scoped", "password").await?;
        let wait = std::time::Duration::from_secs(1);
        let seen = live_text(&client, addr, &scoped, resource, wait).await?;
        assert!(!seen.contains(&resource.to_string()), "{seen}");
        Ok(())
    })
    .await
}

/// A client for HTTP/1.1, which sends the host in `Host`, and one for HTTP/2, which sends it in
/// `:authority` (RFC 9113 section 8.3.1).
fn https_clients(root: &r3v3rs3::certs::Cert) -> anyhow::Result<[(Client, reqwest::Version); 2]> {
    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    let builder = || Client::builder().add_root_certificate(ca.clone());
    Ok([
        (builder().http1_only().build()?, reqwest::Version::HTTP_11),
        (
            builder().http2_prior_knowledge().build()?,
            reqwest::Version::HTTP_2,
        ),
    ])
}

/// The request URL of the newest access log entry of the proxy.
fn newest_request_url(proxy: &str) -> anyhow::Result<Option<url::Url>> {
    let query = r3v3rs3_api::traffic::AccessLogQuery {
        resource_id: Some(proxy.parse()?),
        ..Default::default()
    };
    let entries = r3v3rs3::proxy::access_log::recent(&query);
    let url = entries.first().and_then(AccessLogEntry::request_url);
    Ok(url.map(|url| url.parse()).transpose()?)
}

/// A replay sends the request to the address that the client requested, so the entry of a request to
/// a TLS port names `https` and the port (RFC 9110 sections 4.2.2 and 7.1), for every HTTP version.
#[tokio::test]
async fn an_access_log_entry_names_the_url_that_the_client_requested() -> anyhow::Result<()> {
    let pki = common::pki::Pki::new();
    let port = alloc_tcp_port().await?;
    let upstream = axum::Router::new().fallback(|| async { "ok" });
    let upstream = common::serve_http_upstream(upstream).await?;
    let proxy = r3v3rs3_api::proxy::HttpProxy {
        routes: vec![common::http_route("/", upstream.as_str(), None)],
        ..Default::default()
    };
    let off = r3v3rs3_api::tls::ClientAuthMode::Off;
    let entry = common::pki::tls_port("p", port.multiaddr_https(), off, vec![]);
    let storage = TestStorage::builder()
        .ports(vec![entry])
        .proxies(vec![common::http_proxy_entry("replays", "p", proxy)])
        .certs(pki.certs())
        .build();

    common::with_server(storage, |_| async move {
        wait_for_listener(port.socket_addr()).await?;
        for (client, version) in https_clients(&pki.root)? {
            let requested = port.https_url(&format!("/orders?version={version:?}"));
            let response = client.get(requested.clone()).send().await?;
            assert_eq!(response.version(), version);
            assert_eq!(newest_request_url("replays")?, Some(requested));
        }
        Ok(())
    })
    .await
}

/// Every value below is a secret of a client; each carries `s3cr3t`, so one search finds a leak.
const SECRET_QUERY: &str = "/search?q=public&token=s3cr3t-query&pass%77ord=s3cr3t-encoded&session=s3cr3t-session&page=2;passwd=s3cr3t-semicolon";
const SECRET_REFERER: &str = "https://app.example.com/cb?state=referer-kept&code=s3cr3t-referer";
const SECRET_LOCATION: &str = "https://user:s3cr3t-userinfo@app.example.com/home?code=s3cr3t-location#access_token=s3cr3t-fragment";

/// Bodies with their content type. The secrets of the first two can be found by name. The others
/// have another format, are broken or do not match their content type.
const SECRET_BODIES: [(Option<&str>, &str); 10] = [
    (
        Some("application/json"),
        r#"{"user":"alice","author":"json-kept","password":"s3cr3t-json","session":"s3cr3t-sid","otp":"s3cr3t-otp","accessKey":"s3cr3t-key"}"#,
    ),
    (
        Some("application/x-www-form-urlencoded"),
        "user=form-kept&pass%77ord=s3cr3t-form&pwd=s3cr3t-pwd",
    ),
    (
        Some("application/xml"),
        "<login><password>s3cr3t-xml</password></login>",
    ),
    (
        Some("multipart/form-data; boundary=b"),
        "--b\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\ns3cr3t-multipart\r\n--b--\r\n",
    ),
    (Some("text/plain"), "password: s3cr3t-text"),
    (Some("application/json"), r#"{"password":"s3cr3t-broken""#),
    (
        Some("application/x-www-form-urlencoded"),
        r#"{"x":"1=2","otp":"s3cr3t-json-as-form"}"#,
    ),
    (
        Some("application/x-www-form-urlencoded"),
        r#"<login type="a"><otp>s3cr3t-xml-as-form</otp></login>"#,
    ),
    (
        Some("application/x-www-form-urlencoded"),
        "s3cr3t-without-a-name",
    ),
    (None, "s3cr3t-without-a-type"),
];

/// Sends requests whose query string, headers and bodies carry secrets through the proxy.
async fn send_secrets(client: &Client, base: &url::Url) -> anyhow::Result<()> {
    client
        .get(base.join(SECRET_QUERY)?)
        .header("authorization", "Bearer s3cr3t-auth")
        .header(COOKIE, "session=s3cr3t-cookie")
        .header("x-upstream-token", "s3cr3t-header")
        .header("x-session-id", "s3cr3t-session-header")
        .header("referer", SECRET_REFERER)
        .send()
        .await?;
    for (content_type, body) in SECRET_BODIES {
        let mut request = client.post(base.join("/login")?).body(body);
        if let Some(content_type) = content_type {
            request = request.header("content-type", content_type);
        }
        request.send().await?;
    }
    Ok(())
}

/// The access log entries of the proxy `secrets`, read by an account with only Read permission.
async fn viewer_entries(client: &Client, addr: SocketAddr) -> anyhow::Result<String> {
    let viewer = login_when_allowed(addr, "viewer", "password").await?;
    let mut entries = String::new();
    for _ in 0..50 {
        let items: Vec<AccessLogEntry> = client
            .get(format!("http://{addr}/api/traffic?resource_id=secrets"))
            .header(COOKIE, &viewer)
            .send()
            .await?
            .json()
            .await?;
        entries = serde_json::to_string(&items)?;
        if items.len() == SECRET_BODIES.len() + 1 {
            return Ok(entries);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("the access log did not get every request: {entries}")
}

/// Every account with Read permission reads the access log, so a secret of a client must not
/// reach it: not in the query string, not in a header, not in a body of any format, also when the
/// name of the field is percent-encoded or the content type is false. The other values stay
/// readable.
#[tokio::test]
async fn the_access_log_hides_the_secrets_of_a_request() -> anyhow::Result<()> {
    let dir = TempDir::new("traffic-secrets")?;
    let mut upstream = mockito::Server::new_async().await;
    for method in ["GET", "POST"] {
        upstream
            .mock(method, mockito::Matcher::Any)
            .expect_at_least(0)
            .with_header("location", SECRET_LOCATION)
            .create_async()
            .await;
    }
    let port = alloc_tcp_port().await?;
    let proxy = r3v3rs3_api::proxy::HttpProxy {
        routes: vec![common::http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        ..Default::default()
    };
    let storage = accounts()
        .ports(vec![common::http_port_entry("p", &port)])
        .proxies(vec![common::http_proxy_entry("secrets", "p", proxy)])
        .build();

    with_admin_storage(&dir.0, storage, |addr| async move {
        let client = Client::new();
        send_secrets(&client, &port.http_url("/")).await?;
        let entries = viewer_entries(&client, addr).await?;
        assert!(!entries.contains("s3cr3t"), "{entries}");
        for kept in [
            "/search?q=public",
            "page=2",
            "referer-kept",
            "/home?code=",
            "alice",
            "json-kept",
            "form-kept",
        ] {
            assert!(entries.contains(kept), "{kept} is missing: {entries}");
        }
        Ok(())
    })
    .await
}

/// Checks that `shown` holds none of the test secrets and still holds every text of `kept`.
fn assert_hides_secrets(shown: &str, kept: &[&str]) {
    for text in kept {
        assert!(shown.contains(text), "{text} is missing: {shown}");
    }
    assert!(!shown.contains("s3cr3t"), "{shown}");
}

/// The URL of an upstream server with a user name and a secret password.
fn with_password(mut url: url::Url) -> anyhow::Result<String> {
    url.set_username("user")
        .map_err(|()| anyhow::anyhow!("no user name fits into {url}"))?;
    url.set_password(Some("s3cr3t-userinfo"))
        .map_err(|()| anyhow::anyhow!("no password fits into {url}"))?;
    Ok(url.into())
}

/// The first open connection of the proxy, read by an account with only Read permission.
async fn viewer_connection(
    client: &Client,
    addr: SocketAddr,
    proxy_id: ShortId,
) -> anyhow::Result<r3v3rs3_api::traffic::ActiveConnectionInfo> {
    let viewer = login_when_allowed(addr, "viewer", "password").await?;
    for _ in 0..50 {
        let open = connections(client, addr, &viewer, Some(proxy_id)).await?;
        if let Some(connection) = open.into_iter().next() {
            return Ok(connection);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("the open connection is not listed")
}

/// Every account with Read permission lists the open connections. A browser cannot set a header on
/// a WebSocket, so clients send the token in the URL, and the list must not show it. The password
/// of the upstream server must not reach the list either.
#[tokio::test]
async fn the_connection_list_hides_the_secrets_of_a_url() -> anyhow::Result<()> {
    use axum::extract::ws::{WebSocket, WebSocketUpgrade};

    let dir = TempDir::new("connection-secrets")?;
    let keep_open =
        |mut socket: WebSocket| async move { while let Some(Ok(_)) = socket.recv().await {} };
    let upstream = common::serve_http_upstream(axum::Router::new().route(
        "/ws",
        axum::routing::any(move |ws: WebSocketUpgrade| async move { ws.on_upgrade(keep_open) }),
    ))
    .await?;
    let upstream_port = upstream.port_or_known_default().unwrap_or_default();
    let port = alloc_tcp_port().await?;
    let proxy = r3v3rs3_api::proxy::HttpProxy {
        routes: vec![common::http_route("/", &with_password(upstream)?, None)],
        upgrade_insecure: false,
        ..Default::default()
    };
    let storage = accounts()
        .ports(vec![common::http_port_entry("p", &port)])
        .proxies(vec![common::http_proxy_entry("wsleak", "p", proxy)])
        .build();

    with_admin_storage(&dir.0, storage, |addr| async move {
        let url = format!(
            "ws://{}/ws?room=kept&access_token=s3cr3t-query",
            port.socket_addr()
        );
        let (socket, _) = tokio_tungstenite::connect_async(url).await?;
        let listed = viewer_connection(&Client::new(), addr, "wsleak".parse()?).await?;
        drop(socket);
        let shown = serde_json::to_string(&listed)?;
        assert_hides_secrets(&shown, &["/ws?room=kept", &format!(":{upstream_port}/")]);
        Ok(())
    })
    .await
}

/// Collects the log lines of a test.
#[derive(Clone, Default)]
struct LogLines(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl LogLines {
    fn text(&self) -> anyhow::Result<String> {
        let bytes = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("a writer of the log failed"))?;
        Ok(String::from_utf8(bytes.clone())?)
    }
}

impl std::io::Write for LogLines {
    fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("a writer of the log failed"))?
            .extend_from_slice(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sends the log lines of the current thread to `lines` until the guards are dropped. While
/// `tracing` knows only one subscriber, another test thread without one turns a log line off for
/// all threads when it reaches the line first, so a second subscriber lives next to it.
fn capture_log(lines: &LogLines) -> (tracing::Dispatch, tracing::subscriber::DefaultGuard) {
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(LevelFilter::INFO)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (second, tracing::subscriber::set_default(subscriber))
}

/// A proxy that tries a server that refuses the connection first, and then the live one. Both
/// server URLs hold a password.
async fn retrying_proxy() -> anyhow::Result<r3v3rs3_api::proxy::HttpProxy> {
    use r3v3rs3_api::upstream::{LoadBalancing, RetryOn, RetryPolicy};

    let closed = with_password(common::closed_tcp_port().http_url("/"))?;
    let mut route = common::http_route("/", &closed, None);
    let live = axum::Router::new().fallback(|| async { "live" });
    let live = with_password(common::serve_http_upstream(live).await?)?.parse()?;
    route.servers.push(r3v3rs3_api::proxy::Server::new(live));
    Ok(r3v3rs3_api::proxy::HttpProxy {
        routes: vec![route],
        upgrade_insecure: false,
        load_balancing: LoadBalancing::First,
        retry: RetryPolicy {
            attempts: 2,
            retry_on: vec![RetryOn::Connect],
            replay_body_limit: 0,
        },
        ..Default::default()
    })
}

/// The status of a proxy with the state of its upstream servers, read by an account with only Read
/// permission.
async fn viewer_status(client: &Client, addr: SocketAddr, id: &str) -> anyhow::Result<String> {
    let viewer = login_when_allowed(addr, "viewer", "password").await?;
    let url = format!("http://{addr}/api/proxies/{id}/status");
    let res = client.get(url).header(COOKIE, viewer).send().await?;
    Ok(res.error_for_status()?.text().await?)
}

/// The log goes into files and into the database that every account with Read permission reads, so
/// the secrets of a request URL and the password of an upstream server must not reach it. The
/// status of the proxy names the same upstream servers to the same accounts.
#[tokio::test]
async fn the_proxy_log_hides_the_secrets_of_a_url() -> anyhow::Result<()> {
    let dir = TempDir::new("log-secrets")?;
    let proxy = retrying_proxy().await?;
    let port = alloc_tcp_port().await?;
    let storage = accounts()
        .ports(vec![common::http_port_entry("p", &port)])
        .proxies(vec![common::http_proxy_entry("logleak", "p", proxy)])
        .build();

    // The server runs on the thread of the test, so the subscriber of the thread gets its lines.
    let lines = LogLines::default();
    let _capture = capture_log(&lines);
    with_admin_storage(&dir.0, storage, |addr| async move {
        let client = Client::new();
        let url = port.http_url("/search?q=kept&access_token=s3cr3t-query");
        assert_eq!(client.get(url).send().await?.text().await?, "live");
        let status = viewer_status(&client, addr, "logleak").await?;
        assert_hides_secrets(&status, &["localhost:1/"]);
        Ok(())
    })
    .await?;

    let kept = [
        "upstream server is unhealthy",
        "retrying the request",
        "action=",
        "target=",
        "q=kept",
    ];
    assert_hides_secrets(&lines.text()?, &kept);
    Ok(())
}

fn request_id_of(headers: &reqwest::header::HeaderMap) -> String {
    let id = headers.get("x-request-id").map(|id| id.as_bytes());
    String::from_utf8_lossy(id.unwrap_or_default()).into_owned()
}

/// A proxy whose `/live` route answers with the request id that its server received, and whose
/// `/down` route has a server that refuses the connection.
async fn request_id_proxy() -> anyhow::Result<r3v3rs3_api::proxy::HttpProxy> {
    let live = axum::Router::new()
        .fallback(|headers: axum::http::HeaderMap| async move { request_id_of(&headers) });
    let live = common::serve_http_upstream(live).await?;
    let down = common::closed_tcp_port().http_url("/");
    Ok(r3v3rs3_api::proxy::HttpProxy {
        routes: vec![
            common::http_route("/live", live.as_str(), None),
            common::http_route("/down", down.as_str(), None),
        ],
        upgrade_insecure: false,
        ..Default::default()
    })
}

/// Waits for a log line that holds both texts, because the line of a request is written when its
/// response body ends.
async fn wait_for_line(lines: &LogLines, path: &str, id: &str) -> anyhow::Result<()> {
    for _ in 0..100 {
        let text = lines.text()?;
        if text.lines().any(|l| l.contains(path) && l.contains(id)) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("no log line of {path} holds {id}: {}", lines.text()?)
}

/// The requirement: one id finds a request everywhere. The upstream server and the error page get
/// it, so the log line of the same request must name it too, also when no route matches.
#[tokio::test]
async fn the_proxy_log_names_the_id_of_the_request() -> anyhow::Result<()> {
    let dir = TempDir::new("log-request-id")?;
    let port = alloc_tcp_port().await?;
    let proxy = request_id_proxy().await?;
    let storage = accounts()
        .ports(vec![common::http_port_entry("p", &port)])
        .proxies(vec![common::http_proxy_entry("logid", "p", proxy)])
        .build();
    let lines = LogLines::default();
    let _capture = capture_log(&lines);
    with_admin_storage(&dir.0, storage, |_| async move {
        let client = Client::new();
        let live = client.get(port.http_url("/live")).send().await?;
        let mut ids = vec![("/live", live.text().await?)];
        for path in ["/down", "/nowhere"] {
            let page = client.get(port.http_url(path)).send().await?;
            assert!(!page.status().is_success(), "{path}: {}", page.status());
            ids.push((path, request_id_of(page.headers())));
        }
        for (path, id) in &ids {
            assert!(!id.is_empty(), "{path} has no request id");
            wait_for_line(&lines, path, &format!("request_id={id}")).await?;
        }
        Ok(())
    })
    .await
}

/// The attack: a client writes fields of its own, or thousands of characters, into the log with
/// its `X-Request-Id`. The upstream server still gets the header as the client sent it.
#[tokio::test]
async fn a_hostile_request_id_forges_no_field_of_the_proxy_log() -> anyhow::Result<()> {
    let dir = TempDir::new("log-hostile-id")?;
    let port = alloc_tcp_port().await?;
    let proxy = request_id_proxy().await?;
    let storage = accounts()
        .ports(vec![common::http_port_entry("p", &port)])
        .proxies(vec![common::http_proxy_entry("logbad", "p", proxy)])
        .build();
    let lines = LogLines::default();
    let _capture = capture_log(&lines);
    with_admin_storage(&dir.0, storage, |_| async move {
        let hostile = format!("a b=c\"level=ERROR {}", "x".repeat(4000));
        let request = Client::new().get(port.http_url("/live"));
        let request = request.header("x-request-id", &hostile);
        assert_eq!(request.send().await?.text().await?, hostile);

        wait_for_line(&lines, "/live", "request_id=a_b_c_level_ERROR_x").await?;
        let log = lines.text()?;
        assert!(!log.contains("level=ERROR"), "{log}");
        assert!(!log.contains(&"x".repeat(200)), "{log}");
        Ok(())
    })
    .await
}
