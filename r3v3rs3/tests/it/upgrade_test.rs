//! The zero-downtime upgrade: a SIGUSR2 hands the listeners to a new process, which serves the
//! port while the old one drains.

use crate::common;
use crate::worker_test::{http_proxy_with, served};
use anyhow::Context as _;
use axum::{Router, routing::get};
use common::{
    alloc_tcp_port, alloc_udp_port, http_port_entry, http_proxy_entry, http_route,
    pki::{Pki, tls_port},
    port_entry,
    process::{
        PASSWORD, SERVER_EXE, ServerDir, ServerProcess, USERNAME, localhost_url, panel_proxy,
        send_signal, wait_for_exit, wait_for_panel,
    },
    quic::{H3Client, h3_get, quic_endpoint, wait_for_quic},
    serve_http_upstream, session_cookie_from,
};
use h3_quinn::quinn;
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3::platform::disaster_recovery::create_dr_backup;
use r3v3rs3::platform::dr_restore::stage_backup_restore;
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::port::{PortEntry, UpstreamServer};
use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, TcpProxy};
use r3v3rs3_api::tls::ClientAuthMode;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Notify;

/// The time that a handover may take, less than the default graceful timeout of 30 s, so a process
/// that closes its connections only at that timeout fails the test.
const HANDOVER_LIMIT: Duration = Duration::from_secs(15);

/// Echoes every chunk back until the client closes the connection.
async fn echo_upstream(mut socket: tokio::net::TcpStream) {
    let mut buf = [0u8; 64];
    loop {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if socket.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
}

fn tcp_proxy_to(upstream: &SocketAddr) -> Proxy {
    Proxy {
        ports: vec!["test".parse().unwrap()],
        kind: ProxyKind::Tcp(TcpProxy {
            client_cert: None,
            connect_timeout: r3v3rs3_api::upstream::DEFAULT_CONNECT_TIMEOUT,
            load_balancing: Default::default(),
            health_check: Default::default(),
            circuit_breaker: Default::default(),
            proxy_protocol: None,
            upstream_servers: vec![UpstreamServer::new(
                format!("/ip4/127.0.0.1/tcp/{}", upstream.port())
                    .parse()
                    .unwrap(),
            )],
        }),
        ..Default::default()
    }
}

/// Starts the echo upstream on the given address.
fn spawn_echo_upstream(upstream_addr: SocketAddr) {
    tokio::spawn(async move {
        let upstream = tokio::net::TcpListener::bind(upstream_addr).await.unwrap();
        loop {
            if let Ok((socket, _)) = upstream.accept().await {
                tokio::spawn(echo_upstream(socket));
            }
        }
    });
}

/// Writes the config of a TCP proxy from the proxy address to the upstream into the directory.
async fn write_config(
    dir: &std::path::Path,
    proxy_port: &common::TestPort,
    upstream_addr: &SocketAddr,
) -> anyhow::Result<()> {
    let storage = SqliteStorage::open(dir).await?;
    storage.save_app_config(&AppConfig::default()).await?;
    storage
        .save_ports(&[port_entry("test", proxy_port.multiaddr_tcp())])
        .await?;
    storage
        .save_proxies(&[ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: tcp_proxy_to(upstream_addr),
        }])
        .await?;
    Ok(())
}

/// Writes the payload and checks that the upstream echoes it back.
async fn expect_echo(stream: &mut tokio::net::TcpStream, payload: &[u8]) -> anyhow::Result<()> {
    let mut buf = [0u8; 6];
    stream.write_all(payload).await?;
    stream.read_exact(&mut buf[..payload.len()]).await?;
    assert_eq!(&buf[..payload.len()], payload);
    Ok(())
}

#[tokio::test]
async fn a_sigusr2_hands_the_listeners_to_a_new_process() -> anyhow::Result<()> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream_port.socket_addr());

    let dir = std::env::temp_dir().join(format!("r3v3rs3-upgrade-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    write_config(&dir, &proxy_port, &upstream_port.socket_addr()).await?;

    let exe = env!("CARGO_BIN_EXE_r3-server");
    let first = start_server(exe, &dir)?;
    check_handover(first, proxy_port.socket_addr()).await?;
    check_new_process_serves(proxy_port.socket_addr()).await?;

    stop_new_process(exe, &dir).await?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// The requirement: an upgrade refuses no connection, also on a port that an administrator added
/// after the start of the server.
#[tokio::test]
async fn an_upgrade_hands_over_a_port_added_after_the_start() -> anyhow::Result<()> {
    let mut server = ChangedServer::start("upgrade-added").await?;
    let added = alloc_tcp_port().await?;
    let port = json!({ "name": "added", "listen": added.multiaddr_tcp().to_string() });
    server.change(Method::POST, "/api/ports", &port).await?;
    drop(wait_for_proxy(&added.socket_addr()).await?);

    send_signal(&server.process.0, libc::SIGUSR2);
    let refused = refused_until_exit(&mut server.process.0, added.socket_addr()).await?;
    let served = tokio::net::TcpStream::connect(added.socket_addr()).await;
    stop_new_process(SERVER_EXE, &server.dir.0).await?;
    assert_eq!(
        refused, 0,
        "the port refused connections during the upgrade"
    );
    assert!(served.is_ok(), "the new process does not serve the port");
    Ok(())
}

/// The requirement: a deleted port takes no connection. A copy of its socket that waits for an
/// upgrade would keep it open, and its clients would wait for an answer without end.
#[tokio::test]
async fn a_deleted_port_closes_before_an_upgrade() -> anyhow::Result<()> {
    let server = ChangedServer::start("upgrade-deleted").await?;
    drop(wait_for_proxy(&server.port.socket_addr()).await?);
    server
        .change(Method::DELETE, "/api/ports/http", &json!(null))
        .await?;
    let addr = server.port.socket_addr();
    let closed = || async move { Ok(tokio::net::TcpStream::connect(addr).await.is_err()) };
    common::wait_until(closed, "the deleted port still takes connections").await
}

/// A server that started with one port, `http`. The tests change its ports over the panel.
struct ChangedServer {
    process: ServerProcess,
    panel: common::TestPort,
    port: common::TestPort,
    cookie: String,
    dir: ServerDir,
}

impl ChangedServer {
    async fn start(name: &str) -> anyhow::Result<Self> {
        let (panel, port) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
        let dir = ServerDir::new(name, &AppConfig::default()).await?;
        dir.save_http_proxy(&port, panel_proxy("http", panel.socket_addr()))
            .await?;
        let process = ServerProcess::start(&dir.0, panel.socket_addr(), true)?;
        wait_for_panel(&panel).await?;
        let cookie = session_cookie_from(&localhost_url(&panel, ""), USERNAME, PASSWORD).await?;
        Ok(Self {
            process,
            panel,
            port,
            cookie,
            dir,
        })
    }

    async fn change(&self, method: Method, path: &str, body: &Value) -> anyhow::Result<()> {
        reqwest::Client::new()
            .request(method, localhost_url(&self.panel, path))
            .header("cookie", &self.cookie)
            .json(body)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

/// Opens one connection after the other until the process ends, and counts the refused ones.
async fn refused_until_exit(
    process: &mut std::process::Child,
    addr: SocketAddr,
) -> anyhow::Result<usize> {
    let mut refused = 0;
    let deadline = tokio::time::Instant::now() + HANDOVER_LIMIT;
    while process.try_wait()?.is_none() {
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "the old process did not end"
        );
        if tokio::net::TcpStream::connect(addr).await.is_err() {
            refused += 1;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(refused)
}

/// The requirement: an upgrade with a pending disaster recovery restore ends with one process
/// that serves the restored state. The old process keeps the database open until the new one
/// took the listeners, so the new one must not wait for the database before that.
#[tokio::test]
async fn an_upgrade_applies_a_pending_restore() -> anyhow::Result<()> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    let later_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream_port.socket_addr());

    let dir = std::env::temp_dir().join(format!("r3v3rs3-upgrade-dr-{}", std::process::id()));
    let ports = [
        port_entry("test", proxy_port.multiaddr_tcp()),
        port_entry("later", later_port.multiaddr_tcp()),
    ];
    std::fs::create_dir_all(&dir)?;
    write_config(&dir, &proxy_port, &upstream_port.socket_addr()).await?;
    let backup = back_up_then_save_ports(&dir, &ports).await?;

    let exe = env!("CARGO_BIN_EXE_r3-server");
    upgrade_with_pending_restore(exe, &dir, &backup, later_port.socket_addr()).await?;
    check_new_process_serves(proxy_port.socket_addr()).await?;
    stop_new_process(exe, &dir).await?;
    assert_eq!(stored_ports(&dir).await, ports[..1]);
    std::fs::remove_dir_all(&dir).map_err(Into::into)
}

/// The requirement: a failed upgrade causes no outage. The new process refuses a database without
/// its key, so it must stop before it takes the listeners of the old one.
#[tokio::test]
async fn a_failed_upgrade_keeps_the_old_process_serving() -> anyhow::Result<()> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream_port.socket_addr());

    let dir = std::env::temp_dir().join(format!("r3v3rs3-upgrade-failed-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    write_config(&dir, &proxy_port, &upstream_port.socket_addr()).await?;
    let mut first = start_and_fail_upgrade(&dir, &proxy_port.socket_addr()).await?;
    let mut client = wait_for_proxy(&proxy_port.socket_addr()).await?;
    expect_echo(&mut client, b"second").await?;

    first.kill()?;
    first.wait()?;
    std::fs::remove_dir_all(&dir).map_err(Into::into)
}

/// The requirement: after an upgrade the new process alone serves the port. All HTTP/3 connections
/// of a port share one UDP socket, and an old process that still reads it takes the packets of the
/// new clients. So the old process closes its connections at once, also one with a running request.
#[tokio::test]
async fn an_upgrade_moves_an_http3_port_to_the_new_process() -> anyhow::Result<()> {
    // An error means that another test of this binary installed the provider first.
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let started = Arc::new(Notify::new());
    let dir = std::env::temp_dir().join(format!("r3v3rs3-upgrade-h3-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    write_http3_config(&dir, &port, &pki, started.clone()).await?;

    let exe = env!("CARGO_BIN_EXE_r3-server");
    let first = start_server(exe, &dir)?;
    let endpoint = quic_endpoint(&pki.root, None)?;
    check_http3_handover(first, &endpoint, &port, &started).await?;
    let url = port.https_url("/fast").to_string();
    let answer = h3_get(&endpoint, port.socket_addr(), "localhost", &url, &[]).await?;
    assert_eq!(answer, (StatusCode::OK, "ok".to_string()));

    stop_new_process(exe, &dir).await?;
    std::fs::remove_dir_all(&dir).map_err(Into::into)
}

/// Requirement: an upgrade lifts no quarantine, or a scanner that r3v3rs3 refuses gets in again with
/// every release. The scanner asks for `/.env`, a file that holds secrets, until it is refused.
#[tokio::test]
async fn an_upgrade_still_refuses_a_quarantined_client() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let dir = std::env::temp_dir().join(format!("r3v3rs3-upgrade-ban-{}", std::process::id()));
    write_http_config(&dir, &port).await?;
    let url = url::Url::parse(&format!("http://{}/", port.socket_addr()))?;

    let exe = env!("CARGO_BIN_EXE_r3-server");
    let mut first = start_server(exe, &dir)?;
    drop(wait_for_proxy(&port.socket_addr()).await?);
    scan_until_refused(&url, "203.0.113.90").await?;
    send_signal(&first, libc::SIGUSR2);
    let status = wait_for_exit(&mut first).await?;
    assert!(status.success(), "{status}");

    let scanner_served = served(&url, "203.0.113.90").await;
    let other_served = served(&url, "198.51.100.91").await;
    stop_new_process(exe, &dir).await?;
    std::fs::remove_dir_all(&dir)?;
    assert!(other_served, "the new process refused another client");
    assert!(
        !scanner_served,
        "the new process served the quarantined client"
    );
    Ok(())
}

/// Asks for `/.env` as `client` until the server refuses the client.
async fn scan_until_refused(url: &url::Url, client: &str) -> anyhow::Result<()> {
    let scanned = url.join("/.env")?;
    let refused = || async { Ok(!served(&scanned, client).await) };
    common::wait_until(refused, "the scanner was not quarantined").await
}

/// Writes the config of an HTTP port whose clients name their address.
async fn write_http_config(dir: &std::path::Path, port: &common::TestPort) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let proxy = http_proxy_with(HttpProxy::default()).await?;
    let storage = SqliteStorage::open(dir).await?;
    storage.save_app_config(&AppConfig::default()).await?;
    storage.save_ports(&[http_port_entry("http", port)]).await?;
    storage
        .save_proxies(&[http_proxy_entry("proxy", "http", proxy)])
        .await?;
    storage.pool().close().await;
    Ok(())
}

/// Writes the config of an HTTP/3 port in front of an upstream that never answers `/slow`.
async fn write_http3_config(
    dir: &std::path::Path,
    port: &common::TestPort,
    pki: &Pki,
    started: Arc<Notify>,
) -> anyhow::Result<()> {
    let slow = move || {
        started.notify_one();
        std::future::pending::<&'static str>()
    };
    let app = Router::new()
        .route("/fast", get(|| async { "ok" }))
        .route("/slow", get(slow));
    let upstream = serve_http_upstream(app).await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        ..Default::default()
    };
    let entry = tls_port(
        "h3",
        port.multiaddr_quic_https(),
        ClientAuthMode::Off,
        vec![],
    );
    let storage = SqliteStorage::open(dir).await?;
    storage.save_app_config(&AppConfig::default()).await?;
    storage.save_cert(&pki.server).await?;
    storage.save_ports(&[entry]).await?;
    storage
        .save_proxies(&[http_proxy_entry("proxy", "h3", proxy)])
        .await?;
    storage.pool().close().await;
    Ok(())
}

/// Checks that a SIGUSR2 ends the HTTP/3 connection of the old process and then the process.
async fn check_http3_handover(
    mut first: std::process::Child,
    endpoint: &quinn::Endpoint,
    port: &common::TestPort,
    started: &Notify,
) -> anyhow::Result<()> {
    wait_for_quic(endpoint, port.socket_addr(), "localhost").await?;
    let mut client = H3Client::connect(endpoint, port.socket_addr(), "localhost").await?;
    let running = client
        .get(port.https_url("/slow").as_str(), &[])
        .await
        .context("the request was not sent")?;
    tokio::time::timeout(HANDOVER_LIMIT, started.notified())
        .await
        .context("the request did not reach the upstream server")?;

    send_signal(&first, libc::SIGUSR2);
    let closed = tokio::time::timeout(HANDOVER_LIMIT, client.quic.closed()).await;
    // This stops a process that does not end, so its result comes after the check of the connection.
    let exit = wait_for_exit(&mut first).await;
    closed.context("the old process kept its HTTP/3 connection after the handover")?;
    let status = exit?;
    assert!(status.success(), "{status}");
    drop(running);
    Ok(())
}

/// Starts the server and asks for an upgrade while the key of the database is missing.
async fn start_and_fail_upgrade(
    dir: &std::path::Path,
    proxy_addr: &SocketAddr,
) -> anyhow::Result<std::process::Child> {
    let output = dir.join("output.txt");
    let mut server = server_command(env!("CARGO_BIN_EXE_r3-server"), dir)
        .stdout(std::fs::File::create(&output)?)
        .spawn()?;
    drop(wait_for_proxy(proxy_addr).await?);
    std::fs::rename(dir.join("r3v3rs3.key"), dir.join("moved.key"))?;
    send_signal(&server, libc::SIGUSR2);
    wait_for_failed_upgrade(&mut server, &output).await?;
    Ok(server)
}

/// Waits until the server logs the failed upgrade. A server that exits handed its listeners to
/// the process that failed.
async fn wait_for_failed_upgrade(
    process: &mut std::process::Child,
    output: &std::path::Path,
) -> anyhow::Result<()> {
    for _ in 0..150 {
        if let Some(status) = process.try_wait()? {
            anyhow::bail!("the old process stopped after the failed upgrade: {status}");
        }
        if std::fs::read_to_string(output)?.contains("this process keeps serving") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    process.kill()?;
    process.wait()?;
    anyhow::bail!("the server did not log a failed upgrade within 15 s")
}

/// Backs the state up and changes the ports after it. Returns the id of the backup.
async fn back_up_then_save_ports(
    dir: &std::path::Path,
    ports: &[PortEntry],
) -> anyhow::Result<String> {
    let backup = create_dr_backup(dir, Some("passphrase"), false).await?;
    let storage = SqliteStorage::open(dir).await?;
    storage.save_ports(ports).await?;
    storage.pool().close().await;
    Ok(backup.id)
}

/// Starts the server, leaves a pending restore and upgrades the server.
async fn upgrade_with_pending_restore(
    exe: &str,
    dir: &std::path::Path,
    backup: &str,
    live_port: SocketAddr,
) -> anyhow::Result<()> {
    let mut first = start_server(exe, dir)?;
    drop(wait_for_proxy(&live_port).await?);
    let staged = stage_backup_restore(dir, backup, Some("passphrase")).await?;
    staged.commit()?;
    send_signal(&first, libc::SIGUSR2);
    let status = wait_for_exit(&mut first).await?;
    assert!(status.success(), "{status}");
    Ok(())
}

async fn stored_ports(dir: &std::path::Path) -> Vec<PortEntry> {
    SqliteStorage::open(dir).await.unwrap().load_ports().await
}

/// Stops the new process, which the old one left running on its own, and waits for its end. The
/// pattern names the config directory of this test, so the servers of other tests keep running.
pub(crate) async fn stop_new_process(exe: &str, dir: &std::path::Path) -> anyhow::Result<()> {
    let pattern = format!("^{exe} start .*{}", dir.display());
    let stopped = std::process::Command::new("pkill")
        .args(["-f", &pattern])
        .status()?;
    anyhow::ensure!(stopped.success(), "no new process runs: {stopped}");
    for _ in 0..150 {
        let found = std::process::Command::new("pgrep")
            .args(["-f", &pattern])
            .stdout(std::process::Stdio::null())
            .status()?;
        if !found.success() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the new process did not exit within 15 s")
}

/// Starts the server binary without the WebUI on the config directory.
fn start_server(exe: &str, dir: &std::path::Path) -> anyhow::Result<std::process::Child> {
    Ok(server_command(exe, dir).spawn()?)
}

fn server_command(exe: &str, dir: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .args(["start", "--no-webui", "--config-dir"])
        .arg(dir)
        .arg("--log-dir")
        .arg(dir)
        .stdin(std::process::Stdio::null());
    command
}

/// Checks that after a SIGUSR2 a new process serves the port, the open connection keeps
/// streaming, and the old process exits successfully after its drain.
async fn check_handover(
    mut first: std::process::Child,
    proxy_addr: SocketAddr,
) -> anyhow::Result<()> {
    let mut open = wait_for_proxy(&proxy_addr).await?;
    expect_echo(&mut open, b"before").await?;

    // The upgrade: the old process hands the listeners over and drains.
    send_signal(&first, libc::SIGUSR2);

    // The port keeps serving while the old process drains.
    let mut client = wait_for_proxy(&proxy_addr).await?;
    expect_echo(&mut client, b"second").await?;

    // The connection that was open before the upgrade keeps streaming until its end.
    expect_echo(&mut open, b"after").await?;

    // Closing the old connections lets the old process finish its drain.
    drop(open);
    drop(client);
    let status = wait_for_exit(&mut first).await?;
    assert!(status.success(), "{status}");
    Ok(())
}

/// The old process is gone, so only the new process can answer this connection.
async fn check_new_process_serves(proxy_addr: SocketAddr) -> anyhow::Result<()> {
    let mut after_exit = tokio::net::TcpStream::connect(proxy_addr).await?;
    expect_echo(&mut after_exit, b"third").await
}

/// Connects to the proxy until a process listens.
async fn wait_for_proxy(addr: &SocketAddr) -> anyhow::Result<tokio::net::TcpStream> {
    for _ in 0..100 {
        if let Ok(client) = tokio::net::TcpStream::connect(addr).await {
            return Ok(client);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("nothing listens on {addr}")
}
