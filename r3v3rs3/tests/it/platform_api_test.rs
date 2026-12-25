//! The apps and the targets of the deployment platform through the admin API.

use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage;
use r3v3rs3::platform::Platform;
use r3v3rs3::server::rpc::auth::GetPlatform;
use r3v3rs3::server::upgrade::ProcessRequest;
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3::{admin::start_admin_on, config::new_appinfo, log::DatabaseLayer};
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::auth::Role;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::process::{
    PASSWORD, SERVER_EXE, ServerDir, ServerProcess, USERNAME, localhost_url, panel_proxy,
    start_command, wait_for_panel,
};
use common::{
    TestPort, TestStorage, alloc_tcp_port, login_when_allowed, send, session_cookie,
    wait_for_listener, wait_until,
};

const APPS: &str = "/api/apps";
const TARGETS: &str = "/api/targets";
const SECRET: &str = "s3cr3t-token-value";
const GIT_TOKEN: &str = "ghp_g1tT0kenValue";

/// A config directory that is removed after the test.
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

/// Runs a server and its admin API with the config directory `dir`.
async fn with_admin<S, F, O>(dir: &Path, storage: S, func: F) -> anyhow::Result<()>
where
    S: Storage,
    F: FnOnce(SocketAddr) -> O,
    O: Future<Output = anyhow::Result<()>>,
{
    with_admin_requests(dir, storage, func).await.map(drop)
}

/// Like `with_admin`. Also returns what the admin API asked the server process to do.
async fn with_admin_requests<S, F, O>(
    dir: &Path,
    storage: S,
    func: F,
) -> anyhow::Result<Vec<ProcessRequest>>
where
    S: Storage,
    F: FnOnce(SocketAddr) -> O,
    O: Future<Output = anyhow::Result<()>>,
{
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let (server, channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    let (addr, mut requests) = start_panel(dir, channels).await?;
    let result = func(addr).await;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    result?;
    Ok(std::iter::from_fn(|| requests.try_recv().ok()).collect())
}

/// Starts the admin API of a server. Returns its address and its requests to the server process.
async fn start_panel(
    dir: &Path,
    channels: ServerChannels,
) -> anyhow::Result<(SocketAddr, mpsc::Receiver<ProcessRequest>)> {
    let addr = alloc_tcp_port().await?.socket_addr();
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // Room for two requests, so a request that is sent twice is seen.
    let (process, requests) = mpsc::channel(2);
    tokio::spawn(start_admin_on(
        new_appinfo(dir, dir),
        listener,
        channels.command,
        channels.callback,
        channels.event,
        channels.accounts,
        process,
    ));
    wait_for_listener(addr).await?;
    Ok((addr, requests))
}

fn app(name: &str, target: &str) -> Value {
    json!({
        "name": name,
        "target": target,
        "spec": {
            "source": {"type": "image", "image": "nginx:1.27"},
            "port": 80,
            "domains": ["shop.example.com"],
        },
    })
}

/// An app with two domains and the main domain `main`.
fn app_with_main_domain(main: &str) -> Value {
    let mut body = app("shop", "local");
    body["spec"]["domains"] = json!(["shop.example.com", "www.shop.example.com"]);
    body["spec"]["canonical_domain"] = json!(main);
    body
}

/// The requirement: the main domain must be one of the domains of the app, or the redirect
/// would send the visitors to a host the app does not serve. A refused request stores nothing.
#[tokio::test]
async fn the_main_domain_of_an_app_must_be_one_of_its_domains() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-main-domain")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, check_main_domain).await
}

async fn check_main_domain(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    for hostile in ["evil.example.com", "*.shop.example.com", "192.0.2.1"] {
        let body = Some(app_with_main_domain(hostile));
        let (status, text) = send(addr, Method::POST, APPS, &admin, body).await?;
        assert_eq!(status, 400, "{hostile}: {text}");
        assert!(
            text.contains("invalid_canonical_domain"),
            "{hostile}: {text}"
        );
    }
    assert_eq!(get(addr, APPS, &admin).await?, json!([]));

    // A domain matches without regard to case (RFC 4343).
    let body = Some(app_with_main_domain("WWW.shop.example.com"));
    let (status, text) = send(addr, Method::POST, APPS, &admin, body).await?;
    assert_eq!(status, 200, "{text}");
    let created: Value = serde_json::from_str(&text)?;
    let item = format!("{APPS}/{}", created["id"].as_str().unwrap_or_default());

    let body = Some(app_with_main_domain("evil.example.com"));
    let (status, text) = send(addr, Method::PUT, &item, &admin, body).await?;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("invalid_canonical_domain"), "{text}");
    let stored = get(addr, &item, &admin).await?;
    assert_eq!(stored["spec"], created["spec"]);
    Ok(())
}

/// The requirement: the proxy of an app follows a saved port at once, and the server drops a
/// proxy whose port it does not know, so the domains would stop answering. The server refuses
/// such a save with the name of the port, and the stored app stays as it was.
#[tokio::test]
async fn an_app_cannot_be_saved_with_a_port_the_server_does_not_have() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-unknown-port")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, check_unknown_port).await
}

async fn check_unknown_port(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let body = Some(app("shop", "local"));
    let (status, text) = send(addr, Method::POST, APPS, &admin, body).await?;
    assert_eq!(status, 200, "{text}");
    let created: Value = serde_json::from_str(&text)?;
    let id = created["id"].as_str().expect("the id of the new app");
    let item = format!("{APPS}/{id}");

    let mut unknown = app("shop", "local");
    unknown["spec"]["ports"] = json!(["nowhere"]);
    let (status, text) = send(addr, Method::PUT, &item, &admin, Some(unknown)).await?;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("nowhere"), "{text}");
    assert_eq!(get(addr, &item, &admin).await?["spec"], created["spec"]);

    // The server accepts a valid change of the same kind.
    let mut valid = app("shop", "local");
    valid["spec"]["domains"] = json!(["new.example.com"]);
    let (status, text) = send(addr, Method::PUT, &item, &admin, Some(valid)).await?;
    assert_eq!(status, 200, "{text}");
    let stored = get(addr, &item, &admin).await?;
    assert_eq!(stored["spec"]["domains"], json!(["new.example.com"]));
    Ok(())
}

async fn get(addr: SocketAddr, path: &str, cookie: &str) -> anyhow::Result<Value> {
    let (status, body) = send(addr, Method::GET, path, cookie, None).await?;
    anyhow::ensure!(status == 200, "{path}: {status} {body}");
    Ok(serde_json::from_str(&body)?)
}

#[tokio::test]
async fn an_editor_manages_apps_and_their_secrets_stay_hidden() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-api")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .account(
            "scoped",
            "scoped-secret",
            Role::Editor,
            Some(BTreeSet::new()),
        )
        .account("viewer", "viewer-secret", Role::Viewer, None)
        .build();

    with_admin(&dir.0, storage, manage_apps).await?;

    // The key of the environment values is readable only by its owner.
    let mode = std::fs::metadata(dir.0.join("r3v3rs3.key"))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    Ok(())
}

/// Signs in the three accounts and checks what each may do with an app.
async fn manage_apps(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let scoped = session_cookie(addr, "scoped", "scoped-secret").await?;
    // The third sign-in waits for the login rate limit.
    let viewer = login_when_allowed(addr, "viewer", "viewer-secret").await?;

    check_read_access(addr, &viewer, &scoped).await?;
    let id = check_app_writes(addr, &admin).await?;
    let item = format!("{APPS}/{id}");
    check_env(addr, &admin, &viewer, &item).await?;
    check_secrets(addr, &admin, &viewer, &id).await?;
    check_app_actions(addr, &[&admin, &viewer, &scoped], &item).await?;
    check_delete(addr, &admin, &viewer, &item).await?;
    check_audit(addr, &admin, &id).await
}

/// A viewer reads the targets but adds no app, and an account with a proxy list gets no access.
async fn check_read_access(addr: SocketAddr, viewer: &str, scoped: &str) -> anyhow::Result<()> {
    let targets = get(addr, "/api/targets", viewer).await?;
    assert_eq!(
        targets,
        json!([{"id": "local", "name": "local", "kind": "local", "enrolled": true, "online": true, "drained": false}])
    );
    let (status, _) = send(addr, Method::GET, APPS, scoped, None).await?;
    assert_eq!(status, 403);
    // The app store is a platform route (the reference names it among them), so the same
    // refusal holds for its catalog.
    let (status, _) = send(addr, Method::GET, "/api/store", scoped, None).await?;
    assert_eq!(status, 403);
    get(addr, "/api/store", viewer).await?;
    // The engine catalog belongs to the databases of the platform.
    let engines = "/api/databases/engines";
    let (status, _) = send(addr, Method::GET, engines, scoped, None).await?;
    assert_eq!(status, 403);
    get(addr, engines, viewer).await?;
    let body = Some(app("shop", "local"));
    let (status, _) = send(addr, Method::POST, APPS, viewer, body).await?;
    assert_eq!(status, 403);
    Ok(())
}

/// The platform runs without the agent port, so it adds no agent target.
async fn check_no_agent_port(addr: SocketAddr, admin: &str) -> anyhow::Result<()> {
    let body = Some(json!({"name": "edge"}));
    let (status, text) = send(addr, Method::POST, TARGETS, admin, body).await?;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("agent_port_missing"), "{text}");
    Ok(())
}

/// Only an editor deletes the app, and a second deletion finds no app.
async fn check_delete(
    addr: SocketAddr,
    admin: &str,
    viewer: &str,
    item: &str,
) -> anyhow::Result<()> {
    let (status, _) = send(addr, Method::DELETE, item, viewer, None).await?;
    assert_eq!(status, 403);
    let (status, _) = send(addr, Method::DELETE, item, admin, None).await?;
    assert_eq!(status, 200);
    let (status, _) = send(addr, Method::DELETE, item, admin, None).await?;
    assert_eq!(status, 404);
    assert_eq!(get(addr, APPS, admin).await?, json!([]));
    Ok(())
}

/// Adds the app `shop` after the rejected requests, and returns its id.
async fn check_app_writes(addr: SocketAddr, admin: &str) -> anyhow::Result<String> {
    check_no_agent_port(addr, admin).await?;
    let mut invalid = app("shop", "local");
    invalid["spec"]["port"] = json!(0);
    let (status, body) = send(addr, Method::POST, APPS, admin, Some(invalid)).await?;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("invalid_container_spec"), "{body}");
    let body = Some(app("shop", "nowhere"));
    let (status, _) = send(addr, Method::POST, APPS, admin, body).await?;
    assert_eq!(status, 404);

    let (status, body) = send(addr, Method::POST, APPS, admin, Some(app("shop", "local"))).await?;
    assert_eq!(status, 200, "{body}");
    let created: Value = serde_json::from_str(&body)?;
    let id = created["id"].as_str().unwrap_or_default().to_string();

    let (status, body) = send(addr, Method::POST, APPS, admin, Some(app("shop", "local"))).await?;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("app_name_exists"), "{body}");

    let item = format!("{APPS}/{id}");
    let mut changed = app("shop", "local");
    changed["spec"]["port"] = json!(8080);
    let (status, body) = send(addr, Method::PUT, &item, admin, Some(changed)).await?;
    assert_eq!(status, 200, "{body}");
    let updated: Value = serde_json::from_str(&body)?;
    assert_eq!(updated["spec"]["port"], 8080);
    assert_eq!(updated["created_at"], created["created_at"]);
    Ok(id)
}

async fn check_env(addr: SocketAddr, admin: &str, viewer: &str, item: &str) -> anyhow::Result<()> {
    let env = format!("{item}/env");
    let body = json!([
        {"key": "MODE", "value": "production"},
        {"key": "TOKEN", "value": SECRET, "secret": true},
    ]);
    let (status, _) = send(addr, Method::PUT, &env, viewer, Some(body.clone())).await?;
    assert_eq!(status, 403);
    let (status, body) = send(addr, Method::PUT, &env, admin, Some(body)).await?;
    assert_eq!(status, 200, "{body}");

    let (status, _) = send(addr, Method::GET, &env, viewer, None).await?;
    assert_eq!(status, 403);
    let listed = get(addr, &env, admin).await?;
    assert_eq!(
        listed,
        json!([
            {"key": "MODE", "value": "production", "secret": false},
            {"key": "TOKEN", "secret": true},
        ])
    );
    Ok(())
}

/// The Git token and the webhook secret of the app.
async fn check_secrets(
    addr: SocketAddr,
    admin: &str,
    viewer: &str,
    id: &str,
) -> anyhow::Result<()> {
    check_git_token(addr, admin, viewer, &format!("{APPS}/{id}")).await?;
    let secret = create_webhook_secret(addr, admin, viewer, id).await?;
    check_hook_requests(addr, admin, id, &secret).await
}

/// The Git token needs the Edit permission, and no response returns it.
async fn check_git_token(
    addr: SocketAddr,
    admin: &str,
    viewer: &str,
    item: &str,
) -> anyhow::Result<()> {
    let path = format!("{item}/git_token");
    let body = json!({"token": GIT_TOKEN});
    let (status, _) = send(addr, Method::PUT, &path, viewer, Some(body.clone())).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::PUT, &path, admin, Some(body)).await?;
    assert_eq!(status, 200, "{text}");
    assert!(!text.contains(GIT_TOKEN), "{text}");
    assert_eq!(get(addr, item, viewer).await?["git_token_set"], true);

    let spaced = Some(json!({"token": "two words"}));
    let (status, _) = send(addr, Method::PUT, &path, admin, spaced).await?;
    assert_eq!(status, 400);
    let (status, text) = send(addr, Method::DELETE, &path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    assert_eq!(get(addr, item, viewer).await?["git_token_set"], false);
    Ok(())
}

/// Sends a webhook request without a session. `secret` signs the body like GitHub does.
async fn hook(
    addr: SocketAddr,
    id: &str,
    event: &str,
    secret: Option<&str>,
) -> anyhow::Result<(u16, String)> {
    use hmac::{Hmac, KeyInit, Mac};
    let body = r#"{"zen":"Keep it logically awesome."}"#;
    let mut request = reqwest::Client::new()
        .post(format!("http://{addr}/hooks/apps/{id}"))
        .header("x-github-event", event)
        .header("content-type", "application/json")
        .body(body);
    if let Some(secret) = secret {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())?;
        mac.update(body.as_bytes());
        let signature = hex::encode(mac.finalize().into_bytes());
        request = request.header("x-hub-signature-256", format!("sha256={signature}"));
    }
    let response = request.send().await?;
    Ok((response.status().as_u16(), response.text().await?))
}

/// The webhook secret needs the Edit permission, and only its own response returns it.
async fn create_webhook_secret(
    addr: SocketAddr,
    admin: &str,
    viewer: &str,
    id: &str,
) -> anyhow::Result<String> {
    let item = format!("{APPS}/{id}");
    let path = format!("{item}/webhook_secret");
    let (status, _) = hook(addr, id, "ping", None).await?;
    assert_eq!(status, 404, "an app without a secret has no webhook");
    let (status, _) = send(addr, Method::POST, &path, viewer, None).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::POST, &path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let created: Value = serde_json::from_str(&text)?;
    let secret = created["secret"].as_str().unwrap_or_default().to_string();
    assert_eq!(secret.len(), 64, "{text}");
    let entry = get(addr, &item, viewer).await?;
    assert_eq!(entry["webhook_secret_set"], true);
    assert!(!entry.to_string().contains(&secret), "{entry}");
    Ok(secret)
}

/// A hook request needs its signature instead of a session, and a deleted secret turns the
/// webhook off.
async fn check_hook_requests(
    addr: SocketAddr,
    admin: &str,
    id: &str,
    secret: &str,
) -> anyhow::Result<()> {
    let path = format!("{APPS}/{id}/webhook_secret");
    let (status, text) = hook(addr, id, "ping", None).await?;
    assert_eq!(status, 401, "{text}");
    let (status, text) = hook(addr, id, "ping", Some("wrong")).await?;
    assert_eq!(status, 401, "{text}");
    let (status, text) = hook(addr, id, "ping", Some(secret)).await?;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text)?,
        json!({"outcome": "ignored"})
    );

    let query_resp = reqwest::Client::new()
        .post(format!("http://{addr}/hooks/apps/{id}?secret={secret}"))
        .header("content-type", "application/json")
        .body(r#"{"zen":"Keep it logically awesome."}"#)
        .send()
        .await?;
    assert_eq!(query_resp.status().as_u16(), 400);

    let (status, text) = send(addr, Method::DELETE, &path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text)?["webhook_secret_set"],
        false
    );
    let (status, _) = hook(addr, id, "ping", Some(secret)).await?;
    assert_eq!(status, 404);
    Ok(())
}

/// A viewer reads the app and its deployments, a deployment needs the Edit permission, and an
/// unknown deployment is not found.
async fn check_deploy_access(
    addr: SocketAddr,
    viewer: &str,
    scoped: &str,
    item: &str,
) -> anyhow::Result<()> {
    let deploy = format!("{item}/deploy");
    for cookie in [viewer, scoped] {
        let (status, _) = send(addr, Method::POST, &deploy, cookie, None).await?;
        assert_eq!(status, 403);
    }
    let (status, body) = send(addr, Method::GET, "/api/deployments/bcd-fgh", viewer, None).await?;
    assert_eq!(status, 404, "{body}");
    let rollback = "/api/deployments/bcd-fgh/rollback";
    let (status, _) = send(addr, Method::POST, rollback, viewer, None).await?;
    assert_eq!(status, 403);
    assert_eq!(get(addr, item, viewer).await?["name"], "shop");
    let deployments = get(addr, &format!("{item}/deployments"), viewer).await?;
    assert_eq!(deployments, json!([]));
    check_logs(addr, viewer, scoped, item).await
}

/// Deployments, stops, starts and restarts of the app.
async fn check_app_actions(
    addr: SocketAddr,
    accounts: &[&str; 3],
    item: &str,
) -> anyhow::Result<()> {
    check_deploy_access(addr, accounts[1], accounts[2], item).await?;
    check_lifecycle_access(addr, accounts, item).await
}

/// Stop, start and restart need the Edit permission without a proxy list. An app without a
/// running deployment has no container to stop or start: the request conflicts with the state of the
/// app (RFC 9110 section 15.5.10), and the editor learns why.
async fn check_lifecycle_access(
    addr: SocketAddr,
    [admin, viewer, scoped]: &[&str; 3],
    item: &str,
) -> anyhow::Result<()> {
    for action in ["stop", "start", "restart"] {
        let path = format!("{item}/{action}");
        for cookie in [viewer, scoped] {
            let (status, _) = send(addr, Method::POST, &path, cookie, None).await?;
            assert_eq!(status, 403, "{action}");
        }
        let (status, text) = send(addr, Method::POST, &path, admin, None).await?;
        assert_eq!(status, 409, "{action}: {text}");
        assert!(text.contains("app_not_deployed"), "{action}: {text}");
    }
    assert_eq!(get(addr, item, admin).await?["stopped"], false);
    Ok(())
}

/// A viewer reads the log of an app without a running deployment, and an account with a proxy
/// list does not.
async fn check_logs(
    addr: SocketAddr,
    viewer: &str,
    scoped: &str,
    item: &str,
) -> anyhow::Result<()> {
    let logs = format!("{item}/logs?tail=5");
    let (status, _) = send(addr, Method::GET, &logs, scoped, None).await?;
    assert_eq!(status, 403);
    let log = get(addr, &logs, viewer).await?;
    assert_eq!(log, json!({"log": "", "running": false}));
    let (status, _) = send(
        addr,
        Method::GET,
        &format!("{APPS}/bcd-fgh/logs"),
        viewer,
        None,
    )
    .await?;
    assert_eq!(status, 404);
    Ok(())
}

/// The audit log names the app changes and the changed keys, never a value.
async fn check_audit(addr: SocketAddr, admin: &str, id: &str) -> anyhow::Result<()> {
    wait_until(
        || async {
            let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
            let len = entries.as_array().map(|a| a.len()).unwrap_or_default();
            Ok(len >= 8)
        },
        "the audit log does not hold eight app entries",
    )
    .await?;
    let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
    let entries = entries.as_array().cloned().unwrap_or_default();
    let actions = entries
        .iter()
        .map(|entry| entry["action"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [
            "delete_app",
            "delete_app_webhook_secret",
            "create_app_webhook_secret",
            "delete_app_git_token",
            "update_app_git_token",
            "update_app_env",
            "update_app",
            "create_app"
        ]
    );
    assert_eq!(entries[1]["summary"], "shop");
    assert_eq!(entries[2]["summary"], "shop");
    assert_eq!(entries[5]["summary"], "MODE, TOKEN");
    assert!(entries.iter().all(|entry| entry["username"] == "admin"));
    let text = Value::Array(entries).to_string();
    assert!(
        !text.contains(SECRET) && !text.contains(GIT_TOKEN),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn an_admin_manages_the_agent_targets() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-targets")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    config.platform.agent_port = Some(alloc_tcp_port().await?.socket_addr().port());
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .account("editor", "editor-secret", Role::Editor, None)
        .build();
    with_admin(&dir.0, storage, manage_targets).await
}

async fn manage_targets(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let editor = session_cookie(addr, "editor", "editor-secret").await?;
    let (id, first) = check_target_add(addr, &admin, &editor).await?;
    let second = check_target_token(addr, &admin, &editor, &id).await?;
    assert_ne!(first, second);
    check_target_drain(addr, &admin, &editor, &id).await?;
    check_target_delete(addr, &admin, &editor, &id).await?;
    check_target_audit(addr, &admin, &id, &[&first, &second]).await
}

async fn check_target_drain(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<()> {
    let drain_path = format!("{TARGETS}/{id}/drain");
    let undrain_path = format!("{TARGETS}/{id}/undrain");

    let (status, _) = send(addr, Method::POST, &drain_path, editor, None).await?;
    assert_eq!(status, 403);

    let (status, text) = send(addr, Method::POST, &drain_path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let val: Value = serde_json::from_str(&text)?;
    assert_eq!(val["drained"], true);

    let (status, text) = send(addr, Method::POST, &undrain_path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let val: Value = serde_json::from_str(&text)?;
    assert_eq!(val["drained"], false);
    Ok(())
}

/// Only an admin adds a target, and the answer carries its token once.
async fn check_target_add(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
) -> anyhow::Result<(String, String)> {
    let body = json!({"name": "edge"});
    let (status, _) = send(addr, Method::POST, TARGETS, editor, Some(body.clone())).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::POST, TARGETS, admin, Some(body.clone())).await?;
    assert_eq!(status, 200, "{text}");
    let added: Value = serde_json::from_str(&text)?;
    assert_eq!(added["target"]["kind"], "agent");
    assert_eq!(added["target"]["enrolled"], false);
    assert!(added["agent_port"].as_u64().is_some_and(|port| port > 0));
    let (status, text) = send(addr, Method::POST, TARGETS, admin, Some(body)).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("target_name_exists"), "{text}");

    let listed = get(addr, TARGETS, editor).await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(2));
    assert!(!listed.to_string().contains("token"), "{listed}");
    let id = added["target"]["id"].as_str().unwrap_or_default();
    let token = added["token"].as_str().unwrap_or_default();
    Ok((id.to_string(), token.to_string()))
}

/// Only an admin replaces the token of an agent target, and the local target has no token.
async fn check_target_token(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<String> {
    let path = format!("{TARGETS}/{id}/token");
    let (status, _) = send(addr, Method::POST, &path, editor, None).await?;
    assert_eq!(status, 403);
    let local = format!("{TARGETS}/local/token");
    let (status, text) = send(addr, Method::POST, &local, admin, None).await?;
    assert_eq!(status, 403, "{text}");
    assert!(text.contains("target_read_only"), "{text}");
    let (status, text) = send(addr, Method::POST, &path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let renewed: Value = serde_json::from_str(&text)?;
    Ok(renewed["token"].as_str().unwrap_or_default().to_string())
}

/// Only an admin deletes an agent target, and a second deletion finds no target.
async fn check_target_delete(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<()> {
    let path = format!("{TARGETS}/{id}");
    let (status, _) = send(addr, Method::DELETE, &path, editor, None).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::DELETE, &path, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let (status, _) = send(addr, Method::DELETE, &path, admin, None).await?;
    assert_eq!(status, 404);
    let (status, _) = send(addr, Method::DELETE, "/api/targets/local", admin, None).await?;
    assert_eq!(status, 403);
    Ok(())
}

/// The audit log names the target changes and never a token.
async fn check_target_audit(
    addr: SocketAddr,
    admin: &str,
    id: &str,
    tokens: &[&str],
) -> anyhow::Result<()> {
    wait_until(
        || async {
            let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
            let len = entries.as_array().map(|a| a.len()).unwrap_or_default();
            Ok(len >= 5)
        },
        "the audit log does not hold five target entries",
    )
    .await?;
    let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
    let entries = entries.as_array().cloned().unwrap_or_default();
    let actions = entries
        .iter()
        .map(|entry| entry["action"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [
            "delete_target",
            "undrain_target",
            "drain_target",
            "create_target_token",
            "create_target"
        ]
    );
    assert!(entries.iter().all(|entry| entry["summary"] == "edge"));
    let text = Value::Array(entries).to_string();
    assert!(tokens.iter().all(|token| !text.contains(token)), "{text}");
    Ok(())
}

const CONNECTIONS: &str = "/api/git/connections";
const CLIENT_SECRET: &str = "c1ient-s3cr3t-value";

#[tokio::test]
async fn an_admin_manages_the_git_connections() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-connections")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .account("editor", "editor-secret", Role::Editor, None)
        .build();
    with_admin(&dir.0, storage, manage_connections).await
}

async fn manage_connections(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let editor = session_cookie(addr, "editor", "editor-secret").await?;
    let id = check_connection_add(addr, &admin, &editor).await?;
    check_authorization(addr, &admin, &editor, &id).await?;
    check_not_connected(addr, &editor, &id).await?;
    check_github_app(addr, &admin, &editor, &id).await?;
    check_connected_app(addr, &admin, &editor, &id).await?;
    check_connection_update(addr, &admin, &editor, &id).await?;
    check_platform_settings(addr, &admin, &editor).await?;
    check_connection_audit(addr, &admin, &id).await
}

fn connection(name: &str, secret: Option<&str>) -> Value {
    let mut body = json!({
        "name": name,
        "provider": "gitea",
        "url": "https://git.example.com",
        "client_id": "client-id",
    });
    if let Some(secret) = secret {
        body["client_secret"] = json!(secret);
    }
    body
}

/// Only an admin adds a connection, an editor lists it, and no response holds its secret.
async fn check_connection_add(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
) -> anyhow::Result<String> {
    let body = Some(connection("team", Some(CLIENT_SECRET)));
    let (status, _) = send(addr, Method::POST, CONNECTIONS, editor, body.clone()).await?;
    assert_eq!(status, 403);
    let no_secret = Some(connection("team", None));
    let (status, text) = send(addr, Method::POST, CONNECTIONS, admin, no_secret).await?;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("invalid_git_connection"), "{text}");
    let (status, text) = send(addr, Method::POST, CONNECTIONS, admin, body.clone()).await?;
    assert_eq!(status, 200, "{text}");
    let added: Value = serde_json::from_str(&text)?;
    assert_eq!(added["status"], "not_connected");
    let (status, text) = send(addr, Method::POST, CONNECTIONS, admin, body).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("git_connection_name_exists"), "{text}");

    let listed = get(addr, CONNECTIONS, editor).await?;
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    assert!(!listed.to_string().contains(CLIENT_SECRET), "{listed}");
    Ok(added["id"].as_str().unwrap_or_default().to_string())
}

/// Only an admin starts an authorization, and the callback without a session needs a state that
/// an authorization issued.
async fn check_authorization(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<()> {
    let path = format!("{CONNECTIONS}/{id}/authorize");
    let callback = format!("http://{addr}/oauth/git/callback");
    let body = json!({"redirect_uri": callback});
    let (status, _) = send(addr, Method::POST, &path, editor, Some(body.clone())).await?;
    assert_eq!(status, 403);
    let wrong = Some(json!({"redirect_uri": format!("http://{addr}/elsewhere")}));
    let (status, text) = send(addr, Method::POST, &path, admin, wrong).await?;
    assert_eq!(status, 422, "{text}");
    let (status, text) = send(addr, Method::POST, &path, admin, Some(body)).await?;
    assert_eq!(status, 200, "{text}");
    let started: Value = serde_json::from_str(&text)?;
    let url = started["url"].as_str().unwrap_or_default();
    assert!(
        url.starts_with("https://git.example.com/login/oauth/authorize?client_id=client-id&"),
        "{url}"
    );

    for (query, result) in [
        ("code=c&state=forged", "error=oauth_state_invalid"),
        (
            "error=access_denied&state=forged",
            "error=git_authorization_refused",
        ),
    ] {
        let response = reqwest::get(format!("{callback}?{query}")).await?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        let page = response.text().await?;
        assert!(
            page.contains(&format!("url=/git_connections?{result}")),
            "{page}"
        );
    }
    Ok(())
}

/// An editor lists repositories and branches, and a connection without tokens refuses both.
async fn check_not_connected(addr: SocketAddr, editor: &str, id: &str) -> anyhow::Result<()> {
    for path in [
        format!("{CONNECTIONS}/{id}/repositories?search=app"),
        format!("{CONNECTIONS}/{id}/branches?repository=team/app"),
    ] {
        let (status, text) = send(addr, Method::GET, &path, editor, None).await?;
        assert_eq!(status, 409, "{text}");
        assert!(text.contains("git_connection_not_connected"), "{text}");
    }
    let unsafe_name = format!("{CONNECTIONS}/{id}/branches?repository=../app");
    let (status, _) = send(addr, Method::GET, &unsafe_name, editor, None).await?;
    assert_eq!(status, 400);
    Ok(())
}

/// A GitHub connection is a GitHub App: only an admin starts its creation, and the form for GitHub
/// holds a manifest without secrets.
async fn check_github_app(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    gitea: &str,
) -> anyhow::Result<()> {
    let mut oauth = connection("hub", Some(CLIENT_SECRET));
    oauth["provider"] = json!("github");
    oauth["url"] = json!("https://github.com");
    let (status, text) = send(addr, Method::POST, CONNECTIONS, admin, Some(oauth)).await?;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("invalid_git_connection"), "{text}");

    let apps = "/api/git/github_apps";
    let callback = format!("http://{addr}/oauth/git/callback");
    let body = json!({"name": "hub", "organization": "my-team", "redirect_uri": callback});
    let (status, _) = send(addr, Method::POST, apps, editor, Some(body.clone())).await?;
    assert_eq!(status, 403);
    let mut invalid = body.clone();
    invalid["organization"] = json!("my_team");
    let (status, text) = send(addr, Method::POST, apps, admin, Some(invalid)).await?;
    assert_eq!(status, 422, "{text}");
    let mut taken = body.clone();
    taken["name"] = json!("team");
    let (status, text) = send(addr, Method::POST, apps, admin, Some(taken)).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("git_connection_name_exists"), "{text}");

    let (status, text) = send(addr, Method::POST, apps, admin, Some(body)).await?;
    assert_eq!(status, 200, "{text}");
    let form: Value = serde_json::from_str(&text)?;
    let url = form["url"].as_str().unwrap_or_default();
    assert!(
        url.starts_with("https://github.com/organizations/my-team/settings/apps/new?state="),
        "{url}"
    );
    let manifest: Value = serde_json::from_str(form["manifest"].as_str().unwrap_or_default())?;
    assert_eq!(manifest["redirect_url"], callback.as_str());
    assert_eq!(manifest["public"], false);

    let installation = format!("{CONNECTIONS}/{gitea}/installation");
    let (status, _) = send(addr, Method::POST, &installation, editor, None).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::POST, &installation, admin, None).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("git_connection_not_connected"), "{text}");
    Ok(())
}

/// An editor adds an app with the connection. The app keeps the reason of its missing webhook,
/// and the connection cannot be deleted while the app uses it.
async fn check_connected_app(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<()> {
    let mut body = app("site", "local");
    body["spec"]["source"] = json!({
        "type": "git",
        "repository": "https://git.example.com/team/site.git",
        "connection": id,
    });
    let (status, text) = send(addr, Method::POST, APPS, editor, Some(body)).await?;
    assert_eq!(status, 200, "{text}");
    let added: Value = serde_json::from_str(&text)?;
    assert_eq!(added["hook"]["repository"], "team/site");
    assert_eq!(added["hook"]["installed"], false);
    let app_id = added["id"].as_str().unwrap_or_default();

    let hook = format!("{APPS}/{app_id}/hook");
    let (status, text) = send(addr, Method::POST, &hook, editor, None).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("public_url_missing"), "{text}");
    let item = format!("{CONNECTIONS}/{id}");
    let (status, text) = send(addr, Method::DELETE, &item, admin, None).await?;
    assert_eq!(status, 409, "{text}");
    assert!(text.contains("git_connection_in_use"), "{text}");
    let (status, text) = send(
        addr,
        Method::DELETE,
        &format!("{APPS}/{app_id}"),
        editor,
        None,
    )
    .await?;
    assert_eq!(status, 200, "{text}");
    Ok(())
}

/// Only an admin changes or deletes a connection, and an update keeps the secret.
async fn check_connection_update(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
    id: &str,
) -> anyhow::Result<()> {
    let item = format!("{CONNECTIONS}/{id}");
    let body = Some(connection("renamed", None));
    let (status, _) = send(addr, Method::PUT, &item, editor, body.clone()).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::PUT, &item, admin, body).await?;
    assert_eq!(status, 200, "{text}");
    assert_eq!(get(addr, &item, editor).await?["name"], "renamed");
    let (status, _) = send(addr, Method::DELETE, &item, editor, None).await?;
    assert_eq!(status, 403);
    let (status, text) = send(addr, Method::DELETE, &item, admin, None).await?;
    assert_eq!(status, 200, "{text}");
    let (status, _) = send(addr, Method::GET, &item, admin, None).await?;
    assert_eq!(status, 404);
    Ok(())
}

/// The public address is a config value: only an admin saves it, and a trailing slash is
/// invalid.
async fn check_platform_settings(
    addr: SocketAddr,
    admin: &str,
    editor: &str,
) -> anyhow::Result<()> {
    let path = "/api/config";
    let mut config = get(addr, path, admin).await?;
    config["public_url"] = json!("https://deploy.example.com");
    let (status, _) = send(addr, Method::PUT, path, editor, Some(config.clone())).await?;
    assert_eq!(status, 403);
    config["public_url"] = json!("https://deploy.example.com/");
    let (status, text) = send(addr, Method::PUT, path, admin, Some(config.clone())).await?;
    assert_eq!(status, 422, "{text}");
    config["public_url"] = json!("https://deploy.example.com");
    let (status, text) = send(addr, Method::PUT, path, admin, Some(config.clone())).await?;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        get(addr, path, admin).await?["public_url"],
        "https://deploy.example.com"
    );
    Ok(())
}

/// The audit log names the connection and its provider, never the secret.
async fn check_connection_audit(addr: SocketAddr, admin: &str, id: &str) -> anyhow::Result<()> {
    wait_until(
        || async {
            let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
            let len = entries.as_array().map(|a| a.len()).unwrap_or_default();
            Ok(len >= 3)
        },
        "the audit log does not hold three connection entries",
    )
    .await?;
    let entries = get(addr, &format!("/api/audit?resource_id={id}"), admin).await?;
    let entries = entries.as_array().cloned().unwrap_or_default();
    let actions = entries
        .iter()
        .map(|entry| entry["action"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        [
            "delete_git_connection",
            "update_git_connection",
            "create_git_connection"
        ]
    );
    assert_eq!(entries[0]["summary"], "renamed (gitea)");
    let text = Value::Array(entries).to_string();
    assert!(!text.contains(CLIENT_SECRET), "{text}");
    Ok(())
}

#[tokio::test]
async fn the_platform_answers_503_until_it_is_enabled() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-off")?;
    let storage = TestStorage::builder()
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, |addr| async move {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        let (status, body) = send(addr, Method::GET, APPS, &admin, None).await?;
        assert_eq!(status, 503);
        assert!(body.contains("platform_disabled"), "{body}");
        Ok(())
    })
    .await?;
    assert!(!dir.0.join("r3v3rs3.db").exists());
    Ok(())
}

/// Saves the config with the platform on or off and with a public URL.
async fn save_platform_config(
    addr: SocketAddr,
    admin: &str,
    enabled: bool,
    public_url: &str,
) -> anyhow::Result<()> {
    let mut config = get(addr, "/api/config", admin).await?;
    config["platform"]["enabled"] = json!(enabled);
    config["public_url"] = json!(public_url);
    let (status, text) = send(addr, Method::PUT, "/api/config", admin, Some(config)).await?;
    assert_eq!(status, 200, "{text}");
    Ok(())
}

/// A storage on disk with the platform on and the admin account, as a real server has it.
async fn platform_storage(dir: &Path) -> anyhow::Result<SqliteStorage> {
    let storage = SqliteStorage::open(dir).await?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    storage.save_app_config(&config).await?;
    storage
        .add_account("admin", "admin-secret", false, Role::Admin)
        .await?;
    Ok(storage)
}

async fn turn_the_platform_off_and_on(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let request = app("shop", "local");
    let (status, text) = send(addr, Method::POST, APPS, &admin, Some(request)).await?;
    assert_eq!(status, 200, "{text}");

    save_platform_config(addr, &admin, false, "https://one.example.com").await?;
    let (status, _) = send(addr, Method::GET, APPS, &admin, None).await?;
    assert_eq!(status, 503);
    save_platform_config(addr, &admin, true, "https://two.example.com").await?;

    let apps = get(addr, APPS, &admin).await?;
    assert_eq!(apps[0]["name"], "shop", "{apps}");
    Ok(())
}

/// The requirement: the settings page turns the platform off and on while the server runs. The
/// server and the platform share one database, so a stopped platform must leave it usable: the
/// server still saves its settings, and the platform finds its apps when it starts again.
#[tokio::test]
async fn the_database_stays_open_when_the_platform_is_turned_off() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-shared-database")?;
    let storage = platform_storage(&dir.0).await?;
    with_admin(&dir.0, storage, turn_the_platform_off_and_on).await?;
    let saved = SqliteStorage::open(&dir.0).await?.load_app_config().await;
    let public_url = saved.public_url.map(|url| url.to_string());
    assert_eq!(public_url.as_deref(), Some("https://two.example.com"));
    Ok(())
}

const DR_BACKUPS: &str = "/api/disaster-recovery/backups";
const DR_PASSPHRASE: &str = "right-passphrase";

async fn add_app(addr: SocketAddr, admin: &str, name: &str) -> anyhow::Result<()> {
    let mut request = app(name, "local");
    request["spec"]["domains"] = json!([format!("{name}.example.com")]);
    let (status, text) = send(addr, Method::POST, APPS, admin, Some(request)).await?;
    assert_eq!(status, 200, "{text}");
    Ok(())
}

async fn app_names(addr: SocketAddr, admin: &str) -> anyhow::Result<Vec<String>> {
    let apps = get(addr, APPS, admin).await?;
    let mut names: Vec<_> = apps
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|app| app["name"].as_str().map(str::to_string))
        .collect();
    names.sort();
    Ok(names)
}

/// Creates a disaster recovery backup and returns the path that restores it.
async fn dr_backup(addr: SocketAddr, admin: &str) -> anyhow::Result<String> {
    let request = json!({"passphrase": DR_PASSPHRASE, "upload_s3": false});
    let (status, text) = send(addr, Method::POST, DR_BACKUPS, admin, Some(request)).await?;
    assert_eq!(status, 200, "{text}");
    let entry: Value = serde_json::from_str(&text)?;
    let id = entry["id"].as_str().expect("the id of the backup");
    Ok(format!("{DR_BACKUPS}/{id}/restore"))
}

async fn dr_files(addr: SocketAddr, admin: &str, options: Value) -> anyhow::Result<u64> {
    let mut request = json!({"passphrase": DR_PASSPHRASE, "upload_s3": false});
    if let Some(include) = options.get("include_backups") {
        request["include_backups"] = include.clone();
    }
    let (status, text) = send(addr, Method::POST, DR_BACKUPS, admin, Some(request)).await?;
    assert_eq!(status, 200, "{text}");
    let entry: Value = serde_json::from_str(&text)?;
    Ok(entry["files_count"].as_u64().expect("a number of files"))
}

/// The requirement: the operator decides whether a bundle holds the local backups, because they
/// can be large. A request that does not name them leaves them out.
#[tokio::test]
async fn a_dr_backup_holds_the_local_backups_on_request() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dr-local")?;
    let storage = platform_storage(&dir.0).await?;
    let backups = dir.0.join("backups/bcd-fgh");
    with_admin(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        let with = json!({"include_backups": true});
        let before = dr_files(addr, &admin, with.clone()).await?;
        std::fs::create_dir_all(&backups)?;
        std::fs::write(backups.join("one.dump.gz"), "dump")?;
        assert_eq!(dr_files(addr, &admin, with).await?, before + 1);

        let without = dr_files(addr, &admin, json!({"include_backups": false})).await?;
        assert!(without <= before);
        assert_eq!(dr_files(addr, &admin, json!({})).await?, without);
        Ok(())
    })
    .await
}

async fn dr_backup_with_s3(addr: SocketAddr, admin: &str) -> anyhow::Result<(u16, Value)> {
    let request = json!({"passphrase": DR_PASSPHRASE});
    let (status, text) = send(addr, Method::POST, DR_BACKUPS, admin, Some(request)).await?;
    Ok((status, serde_json::from_str(&text)?))
}

/// Saves the bucket `target`, an endpoint with a key prefix.
async fn save_s3_target(addr: SocketAddr, admin: &str, target: (&str, &str)) -> anyhow::Result<()> {
    let mut config = get(addr, "/api/backup-config", admin).await?;
    config["s3"] = json!({
        "endpoint": target.0,
        "region": "us-east-1",
        "prefix": target.1,
        "access_key": "AKID",
        "secret_key": "secret",
    });
    let path = "/api/backup-config";
    let (status, text) = send(addr, Method::PUT, path, admin, Some(config)).await?;
    assert_eq!(status, 200, "{text}");
    Ok(())
}

/// The requirement: an operator who asked for a remote copy learns that there is none, because
/// only that copy survives the loss of the server. The local backup is still good, so it stays.
/// A server without an S3 target has nothing to copy to, which is no error.
#[tokio::test]
async fn a_dr_backup_reports_that_its_s3_copy_failed() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dr-s3")?;
    let storage = platform_storage(&dir.0).await?;
    with_admin(&dir.0, storage, refuse_the_s3_copy).await
}

async fn refuse_the_s3_copy(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let (status, local) = dr_backup_with_s3(addr, &admin).await?;
    assert_eq!(status, 200, "{local}");
    assert_eq!(local["s3_replicated"], false);

    let mut bucket = mockito::Server::new_async().await;
    let refused = bucket
        .mock("PUT", mockito::Matcher::Any)
        .with_status(403)
        .create_async()
        .await;
    let endpoint = format!("{}/bucket", bucket.url());
    save_s3_target(addr, &admin, (&endpoint, "")).await?;
    let (status, error) = dr_backup_with_s3(addr, &admin).await?;
    refused.assert_async().await;
    assert!(status >= 500, "{status} {error}");
    assert!(error.to_string().contains("403"), "{error}");

    let listed = get(addr, DR_BACKUPS, &admin).await?;
    let copies: Vec<_> = listed.as_array().into_iter().flatten().collect();
    assert_eq!(copies.len(), 2, "{listed}");
    assert!(copies.iter().all(|entry| entry["s3_replicated"] == false));
    let path = "/api/audit?action=create_disaster_recovery_backup";
    let audit = get(addr, path, &admin).await?;
    assert!(audit.to_string().contains("S3 failed"), "{audit}");
    Ok(())
}

async fn restore_with(
    addr: SocketAddr,
    cookie: &str,
    path: &str,
    passphrase: &str,
) -> anyhow::Result<u16> {
    let request = json!({"passphrase": passphrase});
    let (status, _) = send(addr, Method::POST, path, cookie, Some(request)).await?;
    Ok(status)
}

const DR_COPIES: &str = "/api/disaster-recovery/s3/backups";
/// The key prefix of the fake bucket. A real bucket can hold the data of other servers beside it.
const S3_PREFIX: &str = "team";

fn copy_key(id: &str) -> String {
    format!("{S3_PREFIX}/disaster-recovery/{id}.r3bundle")
}

/// The answer of the S3 operation ListObjectsV2 with one object for each `(key, size, time)`.
fn bucket_list(objects: &[(&str, usize, &str)]) -> String {
    let contents: String = objects
        .iter()
        .map(|(key, size, time)| {
            format!("<Contents><Key>{key}</Key><LastModified>{time}</LastModified><Size>{size}</Size></Contents>")
        })
        .collect();
    format!("<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>")
}

/// Serves `objects` as the content of the bucket.
async fn serve_list(
    bucket: &mut mockito::ServerGuard,
    objects: &[(&str, usize, &str)],
) -> mockito::Mock {
    bucket
        .mock("GET", mockito::Matcher::Regex("^/bucket/?$".to_string()))
        .match_query(mockito::Matcher::UrlEncoded(
            "list-type".to_string(),
            "2".to_string(),
        ))
        .with_body(bucket_list(objects))
        .create_async()
        .await
}

/// Any request with `method` to the bucket or to one of its objects is an error.
async fn refuse_requests(bucket: &mut mockito::ServerGuard, method: &str) -> mockito::Mock {
    bucket
        .mock(method, mockito::Matcher::Regex("^/bucket".to_string()))
        .with_status(500)
        .expect(0)
        .create_async()
        .await
}

async fn use_bucket(
    addr: SocketAddr,
    admin: &str,
    bucket: &mockito::ServerGuard,
) -> anyhow::Result<()> {
    let endpoint = format!("{}/bucket", bucket.url());
    save_s3_target(addr, admin, (&endpoint, S3_PREFIX)).await
}

/// The id and the bytes of a bundle whose server and disk are gone.
async fn bundle_of_a_lost_server() -> anyhow::Result<(String, Vec<u8>)> {
    let dir = TempDir::new("platform-dr-lost")?;
    let storage = platform_storage(&dir.0).await?;
    with_admin(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        dr_backup(addr, &admin).await.map(drop)
    })
    .await?;
    for entry in std::fs::read_dir(dir.0.join("disaster-recovery"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|kind| kind == "r3bundle") {
            let id = path.file_stem().expect("a file name").to_string_lossy();
            return Ok((id.into_owned(), std::fs::read(&path)?));
        }
    }
    anyhow::bail!("the server made no bundle")
}

/// The requirement: the S3 copy exists for the loss of the server. A new server with an empty disk
/// and the same bucket lists the copy, downloads it unchanged and restores it.
#[tokio::test]
async fn a_new_server_restores_the_s3_copy_of_a_lost_one() -> anyhow::Result<()> {
    let (id, bundle) = bundle_of_a_lost_server().await?;
    let mut bucket = mockito::Server::new_async().await;
    let key = copy_key(&id);
    let _list = serve_list(
        &mut bucket,
        &[(&key, bundle.len(), "2026-12-01T10:00:00.000Z")],
    )
    .await;
    let object = bucket
        .mock("GET", format!("/bucket/{key}").as_str())
        .with_body(&bundle)
        .expect(2)
        .create_async()
        .await;

    let dir = TempDir::new("platform-dr-new")?;
    let storage = platform_storage(&dir.0).await?;
    let requests = with_admin_requests(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        use_bucket(addr, &admin, &bucket).await?;
        read_the_copy(addr, &admin, (&id, &bundle)).await?;
        let path = format!("{DR_COPIES}/{id}/restore");
        assert_eq!(restore_with(addr, &admin, &path, DR_PASSPHRASE).await?, 200);
        Ok(())
    })
    .await?;
    object.assert_async().await;
    assert_eq!(requests, [ProcessRequest::Restart]);
    assert!(dir.0.join(".disaster-recovery-pending").exists());
    Ok(())
}

/// A server without a local backup lists the copy and downloads it unchanged.
async fn read_the_copy(
    addr: SocketAddr,
    admin: &str,
    (id, bundle): (&str, &[u8]),
) -> anyhow::Result<()> {
    assert_eq!(get(addr, DR_BACKUPS, admin).await?, json!([]));
    let listed = get(addr, DR_COPIES, admin).await?;
    assert_eq!(listed[0]["id"], id, "{listed}");
    assert_eq!(listed[0]["size"], bundle.len(), "{listed}");
    let download = reqwest::Client::new()
        .get(format!("http://{addr}{DR_COPIES}/{id}/download"))
        .header("cookie", admin)
        .send()
        .await?
        .error_for_status()?;
    assert!(download.bytes().await? == bundle, "the bundle changed");
    Ok(())
}

/// The attack: the bucket is outside input, and S3 compares a prefix as plain text. Only the keys
/// that this server writes are its copies, newest first.
#[tokio::test]
async fn only_disaster_recovery_copies_are_listed() -> anyhow::Result<()> {
    let mut bucket = mockito::Server::new_async().await;
    let time = "2026-12-01T10:00:00.000Z";
    let (old, new) = (copy_key("dr-1-old"), copy_key("dr-2-new"));
    let _list = serve_list(
        &mut bucket,
        &[
            (&old, 10, time),
            (&new, 20, "2026-12-02T10:00:00.000Z"),
            ("team/disaster-recovery-old/dr-3-a.r3bundle", 1, time),
            ("team/disaster-recovery/nested/dr-4-a.r3bundle", 1, time),
            ("team/disaster-recovery/../dr-5-a.r3bundle", 1, time),
            ("team/disaster-recovery/...r3bundle", 1, time),
            ("team/disaster-recovery/a b.r3bundle", 1, time),
            ("team/disaster-recovery/dr-6-a.sql.gz", 1, time),
            ("disaster-recovery/dr-7-a.r3bundle", 1, time),
            ("other/disaster-recovery/dr-8-a.r3bundle", 1, time),
            ("team/shop/dump.sql.gz", 1, time),
        ],
    )
    .await;
    let dir = TempDir::new("platform-dr-list")?;
    let storage = platform_storage(&dir.0).await?;
    with_admin(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        use_bucket(addr, &admin, &bucket).await?;
        let listed = get(addr, DR_COPIES, &admin).await?;
        let ids: Vec<_> = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|copy| copy["id"].as_str())
            .collect();
        assert_eq!(ids, ["dr-2-new", "dr-1-old"], "{listed}");
        Ok(())
    })
    .await
}

/// The attackers are an account without the admin permission and an id that leaves the directory
/// of the copies; the mistakes are a missing passphrase and a missing S3 target. None of them may
/// send a request to the bucket or change the server.
#[tokio::test]
async fn refused_s3_copy_requests_never_reach_the_bucket() -> anyhow::Result<()> {
    let mut bucket = mockito::Server::new_async().await;
    let read = refuse_requests(&mut bucket, "GET").await;
    let delete = refuse_requests(&mut bucket, "DELETE").await;
    let dir = TempDir::new("platform-dr-s3-refused")?;
    let storage = platform_storage(&dir.0).await?;
    storage
        .add_account("editor", "editor-secret", false, Role::Editor)
        .await?;
    let requests = with_admin_requests(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        let (_, text) = send(addr, Method::GET, DR_COPIES, &admin, None).await?;
        assert!(text.contains("s3_not_configured"), "{text}");
        use_bucket(addr, &admin, &bucket).await?;
        refuse_copy_requests(addr, &admin).await
    })
    .await?;
    read.assert_async().await;
    delete.assert_async().await;
    assert_eq!(requests, []);
    assert!(!dir.0.join(".disaster-recovery-pending").exists());
    Ok(())
}

async fn refuse_copy_requests(addr: SocketAddr, admin: &str) -> anyhow::Result<()> {
    let editor = session_cookie(addr, "editor", "editor-secret").await?;
    let copy = format!("{DR_COPIES}/dr-1-a");
    let bad = format!("{DR_COPIES}/..%2Fdr-1-a");
    let pass = Some(json!({"passphrase": DR_PASSPHRASE}));
    let calls = [
        (Method::GET, DR_COPIES.to_string(), &*editor, None, 403),
        (Method::GET, format!("{copy}/download"), &editor, None, 403),
        (
            Method::POST,
            format!("{copy}/restore"),
            &editor,
            pass.clone(),
            403,
        ),
        (Method::DELETE, copy.clone(), &editor, None, 403),
        (Method::GET, format!("{bad}/download"), admin, None, 400),
        (Method::POST, format!("{bad}/restore"), admin, pass, 400),
        (Method::DELETE, bad.clone(), admin, None, 400),
        (
            Method::POST,
            format!("{copy}/restore"),
            admin,
            Some(json!({})),
            400,
        ),
    ];
    let mut wrong = Vec::new();
    for (method, path, cookie, body, expected) in calls {
        let (status, text) = send(addr, method.clone(), &path, cookie, body).await?;
        if status != expected {
            wrong.push(format!("{method} {path}: {status}, not {expected}: {text}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The requirement: a copy that the bucket does not have is not found, although S3 answers the
/// deletion of a missing object with a success. A wrong passphrase changes nothing.
#[tokio::test]
async fn a_missing_or_locked_s3_copy_changes_nothing() -> anyhow::Result<()> {
    let (id, bundle) = bundle_of_a_lost_server().await?;
    let mut bucket = mockito::Server::new_async().await;
    let key = copy_key(&id);
    let _list = serve_list(
        &mut bucket,
        &[(&key, bundle.len(), "2026-12-01T10:00:00.000Z")],
    )
    .await;
    let _object = bucket
        .mock("GET", format!("/bucket/{key}").as_str())
        .with_body(&bundle)
        .create_async()
        .await;
    let delete = refuse_requests(&mut bucket, "DELETE").await;
    let dir = TempDir::new("platform-dr-s3-missing")?;
    let storage = platform_storage(&dir.0).await?;
    let requests = with_admin_requests(&dir.0, storage, async |addr| {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        use_bucket(addr, &admin, &bucket).await?;
        let missing = format!("{DR_COPIES}/dr-9-gone");
        let (status, text) = send(addr, Method::DELETE, &missing, &admin, None).await?;
        assert_eq!(status, 404, "{text}");
        let restore = format!("{missing}/restore");
        assert_eq!(
            restore_with(addr, &admin, &restore, DR_PASSPHRASE).await?,
            404
        );
        let restore = format!("{DR_COPIES}/{id}/restore");
        assert_eq!(restore_with(addr, &admin, &restore, "wrong").await?, 400);
        Ok(())
    })
    .await?;
    delete.assert_async().await;
    assert_eq!(requests, []);
    assert!(!dir.0.join(".disaster-recovery-pending").exists());
    Ok(())
}

/// The state `s3_replicated` of each local backup.
async fn replicated(addr: SocketAddr, admin: &str) -> anyhow::Result<Vec<Value>> {
    let listed = get(addr, DR_BACKUPS, admin).await?;
    Ok(listed
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| entry["s3_replicated"].clone())
        .collect())
}

/// The decision of the operator: the local backup and its S3 copy are deleted one by one, so a
/// mistake never removes both. A backup without its copy says so.
#[tokio::test]
async fn a_backup_and_its_s3_copy_are_deleted_one_by_one() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dr-s3-delete")?;
    let storage = platform_storage(&dir.0).await?;
    with_admin(&dir.0, storage, delete_one_by_one).await
}

async fn delete_one_by_one(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let mut bucket = mockito::Server::new_async().await;
    let _put = bucket
        .mock("PUT", mockito::Matcher::Any)
        .create_async()
        .await;
    use_bucket(addr, &admin, &bucket).await?;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (status, entry) = dr_backup_with_s3(addr, &admin).await?;
        assert_eq!(status, 200, "{entry}");
        ids.push(entry["id"].as_str().expect("an id").to_string());
    }
    let keys: Vec<_> = ids.iter().map(|id| copy_key(id)).collect();
    let time = "2026-12-01T10:00:00.000Z";
    let _list = serve_list(&mut bucket, &[(&keys[0], 1, time), (&keys[1], 1, time)]).await;
    let kept = bucket
        .mock("DELETE", format!("/bucket/{}", keys[0]).as_str())
        .expect(0)
        .create_async()
        .await;
    let deleted = bucket
        .mock("DELETE", format!("/bucket/{}", keys[1]).as_str())
        .with_status(204)
        .expect(1)
        .create_async()
        .await;

    let local = format!("{DR_BACKUPS}/{}", ids[0]);
    let (status, text) = send(addr, Method::DELETE, &local, &admin, None).await?;
    assert_eq!(status, 200, "{text}");
    kept.assert_async().await;
    assert_eq!(replicated(addr, &admin).await?, [json!(true)]);

    let copy = format!("{DR_COPIES}/{}", ids[1]);
    let (status, text) = send(addr, Method::DELETE, &copy, &admin, None).await?;
    assert_eq!(status, 200, "{text}");
    deleted.assert_async().await;
    assert_eq!(replicated(addr, &admin).await?, [json!(false)]);
    let path = "/api/audit?action=delete_s3_disaster_recovery_backup";
    let audit = get(addr, path, &admin).await?;
    assert!(audit.to_string().contains(&ids[1]), "{audit}");
    Ok(())
}

/// The requirement: a refused restore leaves the running server as it was. The attacker is an
/// account without the admin permission, and the mistake is a wrong passphrase.
#[tokio::test]
async fn a_refused_restore_leaves_the_running_server_alone() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dr-refused")?;
    let storage = platform_storage(&dir.0).await?;
    storage
        .add_account("editor", "editor-secret", false, Role::Editor)
        .await?;
    let requests = with_admin_requests(&dir.0, storage, refuse_restores).await?;
    assert_eq!(requests, []);
    assert!(!dir.0.join(".disaster-recovery-pending").exists());
    Ok(())
}

async fn refuse_restores(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    let editor = session_cookie(addr, "editor", "editor-secret").await?;
    add_app(addr, &admin, "shop").await?;
    let restore = dr_backup(addr, &admin).await?;

    let status = restore_with(addr, &editor, &restore, DR_PASSPHRASE).await?;
    assert_eq!(status, 403);
    let status = restore_with(addr, &admin, &restore, "wrong-passphrase").await?;
    assert!(status >= 400, "{status}");

    // The platform and the settings still work.
    assert_eq!(app_names(addr, &admin).await?, ["shop"]);
    save_platform_config(addr, &admin, true, "https://after.example.com").await
}

/// SQLite: a database file must not be replaced while a connection is open
/// (https://www.sqlite.org/howtocorrupt.html, 4.2). The running server keeps its state and is asked
/// once to restart. The next start serves the state of the backup, whose audit log names who
/// restored it.
#[tokio::test]
async fn a_restore_waits_for_the_next_start() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dr-restore")?;
    let storage = platform_storage(&dir.0).await?;
    // A server that lost its database never answers, so the wait has a limit.
    let first = with_admin_requests(&dir.0, storage, restore_while_running);
    let requests = tokio::time::timeout(std::time::Duration::from_secs(60), first).await??;
    assert_eq!(requests, [ProcessRequest::Restart]);

    // The monitor tasks of the admin API end only with the process. They keep the audit log of the
    // first server open, so the next start gets a copy of the directory.
    let next = TempDir::new("platform-dr-next-start")?;
    let copied = std::process::Command::new("cp")
        .arg("-R")
        .args([dir.0.join("."), next.0.clone()])
        .status()?;
    assert!(copied.success(), "{copied}");
    r3v3rs3::platform::dr_restore::apply_pending_restore(&next.0).await?;
    let storage = SqliteStorage::open(&next.0).await?;
    with_admin(&next.0, storage, check_restored_state).await
}

async fn restore_while_running(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    add_app(addr, &admin, "shop").await?;
    let restore = dr_backup(addr, &admin).await?;
    add_app(addr, &admin, "later").await?;

    let status = restore_with(addr, &admin, &restore, DR_PASSPHRASE).await?;
    assert_eq!(status, 200);
    assert_eq!(app_names(addr, &admin).await?, ["later", "shop"]);
    Ok(())
}

async fn check_restored_state(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    assert_eq!(app_names(addr, &admin).await?, ["shop"]);
    let path = "/api/audit?action=restore_disaster_recovery_backup";
    let entries = get(addr, path, &admin).await?;
    assert_eq!(entries[0]["username"], "admin", "{entries}");
    Ok(())
}

#[tokio::test]
async fn prune_policy_get_and_update() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-prune")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, |addr| async move {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        let policy = get(addr, "/api/platform/prune", &admin).await?;
        assert_eq!(policy["enabled"], false);
        assert_eq!(policy["interval"], "24h");
        assert_eq!(policy["prune_images"], true);
        assert_eq!(policy["dangling_layers_only"], true);

        let update = json!({
            "enabled": true,
            "interval": "12h",
            "prune_images": true,
            "prune_volumes": true,
            "prune_build_cache": false,
            "prune_containers": true,
            "build_cache_keep_storage_mb": 5120,
            "kept_builds_count": 3,
            "dangling_layers_only": false,
        });
        let (status, body) = send(
            addr,
            Method::PUT,
            "/api/platform/prune",
            &admin,
            Some(update),
        )
        .await?;
        assert_eq!(status, 200, "{body}");

        let updated = get(addr, "/api/platform/prune", &admin).await?;
        assert_eq!(updated["enabled"], true);
        assert_eq!(updated["interval"], "12h");
        assert_eq!(updated["prune_volumes"], true);
        assert_eq!(updated["prune_build_cache"], false);
        assert_eq!(updated["build_cache_keep_storage_mb"], 5120);
        assert_eq!(updated["kept_builds_count"], 3);
        assert_eq!(updated["dangling_layers_only"], false);
        Ok(())
    })
    .await
}

/// The status of the readiness probe, which needs no sign-in.
async fn readiness(addr: SocketAddr) -> anyhow::Result<u16> {
    let answer = reqwest::get(format!("http://{addr}/readyz")).await?;
    Ok(answer.status().as_u16())
}

/// The requirement: a load balancer sends no requests to a server whose database does not answer,
/// also when the deployment platform is off, which is the default.
#[tokio::test]
async fn a_server_without_its_database_is_not_ready() -> anyhow::Result<()> {
    let dir = TempDir::new("readiness-database")?;
    let storage = SqliteStorage::open(&dir.0).await?;
    let database = storage.pool().clone();
    with_admin(&dir.0, storage, |addr| async move {
        assert_eq!(readiness(addr).await?, 200);
        database.close().await;
        assert_eq!(readiness(addr).await?, 503);
        Ok(())
    })
    .await
}

/// The requirement: a platform that is on but did not start serves no deployment, so the server is
/// not ready. A file that is no database stops its start.
#[tokio::test]
async fn a_server_whose_platform_did_not_start_is_not_ready() -> anyhow::Result<()> {
    let dir = TempDir::new("readiness-platform")?;
    std::fs::write(dir.0.join("r3v3rs3.db"), b"this file is no SQLite database")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder().config(config).build();
    with_admin(&dir.0, storage, |addr| async move {
        assert_eq!(readiness(addr).await?, 503);
        Ok(())
    })
    .await
}

/// The requirement: the readiness probe tells what the server can do now. An administrator who
/// repairs the database and turns the platform off and on needs no restart of the server.
#[tokio::test]
async fn a_repaired_platform_makes_the_server_ready_again() -> anyhow::Result<()> {
    let dir = TempDir::new("readiness-repaired")?;
    let database = dir.0.join("r3v3rs3.db");
    std::fs::write(&database, b"this file is no SQLite database")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, |addr| async move {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        assert_eq!(readiness(addr).await?, 503);
        save_platform_config(addr, &admin, false, "https://one.example.com").await?;
        std::fs::remove_file(&database)?;
        save_platform_config(addr, &admin, true, "https://one.example.com").await?;
        get(addr, APPS, &admin).await?;
        assert_eq!(readiness(addr).await?, 200);
        Ok(())
    })
    .await
}

/// Starts a server with the platform on, and returns a reference that keeps no platform open.
async fn start_platform_server(
    dir: &Path,
) -> anyhow::Result<(
    tokio::task::JoinHandle<anyhow::Result<()>>,
    ServerChannels,
    Weak<Platform>,
)> {
    let storage = platform_storage(dir).await?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let (server, mut channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let task = tokio::spawn(server.start());
    let platform = common::call(&mut channels, GetPlatform).await??;
    let platform = Arc::downgrade(platform.get()?);
    Ok((task, channels, platform))
}

/// The requirement: every part of the server uses the platform that runs. A part that keeps the
/// stopped one sends its notifications to a closed platform, and keeps that platform in memory.
#[tokio::test]
async fn nothing_keeps_a_platform_that_was_turned_off() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-dropped")?;
    let (task, channels, stopped) = start_platform_server(&dir.0).await?;
    let event = channels.event.clone();

    let (addr, _requests) = start_panel(&dir.0, channels).await?;
    let admin = session_cookie(addr, "admin", "admin-secret").await?;
    save_platform_config(addr, &admin, false, "https://one.example.com").await?;
    let dropped = wait_until(
        || async { Ok(stopped.upgrade().is_none()) },
        "a part of the server keeps the stopped platform",
    )
    .await;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    dropped
}

/// The events of the webhook deliveries that a server process logged to `log`.
fn delivered_events(log: &Path) -> anyhow::Result<BTreeSet<String>> {
    let lines = std::fs::read_to_string(log)?;
    let events = lines
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["fields"]["message"] == "webhook delivery attempt failed")
        .filter_map(|line| line["fields"]["event"].as_str().map(str::to_string));
    Ok(events.collect())
}

/// Turns the platform on, then causes a quarantine and a traffic spike that a webhook waits for.
async fn cause_security_events(addr: SocketAddr) -> anyhow::Result<()> {
    let admin = session_cookie(addr, USERNAME, PASSWORD).await?;
    save_platform_config(addr, &admin, true, "https://one.example.com").await?;
    let requests = [
        (
            Method::POST,
            "/api/webhooks",
            // The name resolves nowhere (RFC 6761), so each delivery fails and is logged.
            json!({
                "name": "security",
                "url": "https://hooks.example.invalid/r3v3rs3",
                "events": ["security.threat_detected", "system.traffic_spike"],
            }),
        ),
        (
            Method::PUT,
            "/api/system/anomalies/rules",
            json!({"enabled": true, "max_request_rate_rps": 1}),
        ),
        (
            Method::POST,
            "/api/security/quarantine",
            json!({"ip": "203.0.113.195", "reason": "probe"}),
        ),
    ];
    for (method, path, body) in requests {
        let (status, text) = send(addr, method, path, &admin, Some(body)).await?;
        anyhow::ensure!((200..300).contains(&status), "{path}: {status} {text}");
    }
    Ok(())
}

/// Starts a server process with the platform off and a proxy on `port`. It writes a JSON log.
async fn start_logging_server(
    panel: &TestPort,
    port: &TestPort,
) -> anyhow::Result<(ServerDir, ServerProcess, PathBuf)> {
    let dir = ServerDir::new("platform-events", &AppConfig::default()).await?;
    let proxy = panel_proxy("http", panel.socket_addr());
    dir.save_http_proxy(port, proxy).await?;
    let log = dir.0.join("stdout.log");
    let mut command = start_command(Path::new(SERVER_EXE), &dir.0, panel.socket_addr(), true);
    command.args(["--log-format", "json"]);
    let process = ServerProcess(command.stdout(std::fs::File::create(&log)?).spawn()?);
    wait_for_panel(panel).await?;
    Ok((dir, process, log))
}

/// The requirement: a platform that the settings page turns on delivers the notifications of the
/// server, without a restart. The server runs as its own process, because the anomaly monitor and
/// its counters exist once per process. The monitor measures every 10 seconds.
#[tokio::test]
async fn a_platform_turned_on_later_delivers_the_security_events() -> anyhow::Result<()> {
    let (panel, port) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
    let (_dir, _process, log) = start_logging_server(&panel, &port).await?;
    cause_security_events(panel.socket_addr()).await?;

    let expected = ["security.threat_detected", "system.traffic_spike"];
    let expected = BTreeSet::from(expected.map(str::to_string));
    let deadline = Instant::now() + Duration::from_secs(35);
    while delivered_events(&log)? != expected && Instant::now() < deadline {
        // The requests through the proxy are the traffic of the spike.
        reqwest::get(localhost_url(&port, "/healthz")).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(delivered_events(&log)?, expected);
    Ok(())
}

#[tokio::test]
async fn app_resource_diagnostics_endpoint() -> anyhow::Result<()> {
    let dir = TempDir::new("platform-diagnostics")?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    with_admin(&dir.0, storage, |addr| async move {
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        let request = json!({
            "name": "diag-app",
            "target": "local",
            "spec": {
                "source": { "type": "image", "image": "redis:alpine" },
                "port": 6379
            }
        });
        let (status, body) = send(addr, Method::POST, APPS, &admin, Some(request)).await?;
        assert_eq!(status, 200, "{body}");
        let app: Value = serde_json::from_str(&body)?;
        let id = app["id"].as_str().unwrap();

        let diag = get(addr, &format!("{APPS}/{id}/diagnostics"), &admin).await?;
        assert_eq!(diag["app_id"], id);
        assert_eq!(diag["app_name"], "diag-app");
        assert_eq!(diag["running"], false);
        assert_eq!(diag["status"], "healthy");
        assert_eq!(diag["cpu_percent"], 0.0);
        assert_eq!(diag["cpu_throttled_percent"], 0.0);
        assert_eq!(diag["memory_percent"], 0.0);
        assert_eq!(diag["oom_killed"], false);

        Ok(())
    })
    .await
}
