//! The zero-downtime upgrade: a SIGUSR2 hands the listeners to a new process, which serves the
//! port while the old one drains.

use crate::common;
use common::{alloc_tcp_port, port_entry};
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3::platform::disaster_recovery::create_dr_backup;
use r3v3rs3::platform::dr_restore::stage_backup_restore;
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::port::{PortEntry, UpstreamServer};
use r3v3rs3_api::proxy::{Proxy, ProxyEntry, ProxyKind, TcpProxy};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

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
    send_upgrade_signal(&server);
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
    let backup = create_dr_backup(dir, Some("passphrase"), false, None).await?;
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
    send_upgrade_signal(&first);
    let status = wait_for_exit(&mut first).await?;
    assert!(status.success(), "{status}");
    Ok(())
}

async fn stored_ports(dir: &std::path::Path) -> Vec<PortEntry> {
    SqliteStorage::open(dir).await.unwrap().load_ports().await
}

/// Stops the new process, which the old one left running on its own, and waits for its end. The
/// pattern names the config directory of this test, so the servers of other tests keep running.
async fn stop_new_process(exe: &str, dir: &std::path::Path) -> anyhow::Result<()> {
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

fn send_upgrade_signal(process: &std::process::Child) {
    // SAFETY: kill sends a signal to the server process and touches no memory.
    let sent = unsafe { libc::kill(process.id() as i32, libc::SIGUSR2) };
    assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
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
    send_upgrade_signal(&first);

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

/// Waits for the old process to end its drain. A process that did not hand over keeps serving
/// and never exits, so it is killed and the test fails instead of waiting without end.
async fn wait_for_exit(
    process: &mut std::process::Child,
) -> anyhow::Result<std::process::ExitStatus> {
    for _ in 0..150 {
        if let Some(status) = process.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    process.kill().ok();
    process.wait()?;
    anyhow::bail!("the old process did not exit within 15 s after the SIGUSR2")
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
