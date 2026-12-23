//! The restart after a disaster recovery restore, and after an upgrade in the workers mode. The
//! requirement: the server answers the restore, finishes its running requests, and then serves the
//! restored state without a service manager. The process keeps its id, because systemd and a
//! container runtime watch that process.

use crate::common;
use crate::upgrade_test::stop_new_process;
use crate::worker_shutdown_test::{Gate, slow_proxy};
use anyhow::Context as _;
use common::process::{
    PASSWORD, SERVER_EXE, ServerDir, ServerProcess, USERNAME, localhost_url, panel_proxy,
    send_signal, server_pids, wait_for_exit, wait_for_panel,
};
use common::{TestPort, alloc_tcp_port, http_port_entry, session_cookie_from, wait_until};
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3::platform::disaster_recovery::create_dr_backup;
use r3v3rs3::platform::dr_restore::{has_pending_restore, stage_backup_restore};
use r3v3rs3_api::app::{AppConfig, WorkerMode};
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::{net::TcpStream, task::JoinHandle};

const PASSPHRASE: &str = "right-passphrase";

/// A server whose backup holds the port `panel`. The port `later` came after the backup, and its
/// upstream server answers when the gate opens.
struct RestoreServer {
    process: ServerProcess,
    panel: TestPort,
    later: TestPort,
    gate: Arc<Gate>,
    backup: String,
    dir: ServerDir,
}

impl Drop for RestoreServer {
    /// A failed test leaves the process of an upgrade behind, which is no child of the test.
    fn drop(&mut self) {
        let pids = server_pids(&self.dir.0).unwrap_or_else(|err| {
            eprintln!("failed to list the servers: {err:#}");
            Vec::new()
        });
        for pid in pids.into_iter().filter(|pid| *pid != self.process.0.id()) {
            if let Err(err) = crate::worker_test::signal_worker(pid, libc::SIGKILL) {
                eprintln!("failed to stop the server {pid}: {err:#}");
            }
        }
    }
}

/// The directory of a server that does not run yet.
struct Prepared {
    dir: ServerDir,
    webui: SocketAddr,
    panel: TestPort,
    later: TestPort,
    gate: Arc<Gate>,
    backup: String,
}

impl Prepared {
    async fn new(name: &str, worker_mode: WorkerMode) -> anyhow::Result<Self> {
        let config = AppConfig {
            worker_mode,
            ..Default::default()
        };
        let webui = alloc_tcp_port().await?.socket_addr();
        let (panel, later) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
        let dir = ServerDir::new(name, &config).await?;
        let proxy = panel_proxy("http", webui);
        dir.save_http_proxy(&panel, proxy.clone()).await?;
        let backup = create_dr_backup(&dir.0, Some(PASSPHRASE), false, None).await?;
        let gate = Arc::new(Gate::default());
        add_later_port(&dir, &panel, &later, proxy, gate.clone()).await?;
        Ok(Self {
            dir,
            webui,
            panel,
            later,
            gate,
            backup: backup.id,
        })
    }

    /// Clients reach the panel through a proxy of the server. The panel has a listener of its own
    /// too when `listen` is on.
    async fn start(self, exe: &Path, listen: bool) -> anyhow::Result<RestoreServer> {
        let server = RestoreServer {
            process: ServerProcess::start_exe(exe, &self.dir.0, self.webui, listen)?,
            panel: self.panel,
            later: self.later,
            gate: self.gate,
            backup: self.backup,
            dir: self.dir,
        };
        wait_for_panel(&server.panel).await?;
        wait_until(|| accepts(&server.later), "the later port is closed").await?;
        Ok(server)
    }
}

impl RestoreServer {
    async fn start(name: &str, worker_mode: WorkerMode, listen: bool) -> anyhow::Result<Self> {
        let prepared = Prepared::new(name, worker_mode).await?;
        prepared.start(Path::new(SERVER_EXE), listen).await
    }

    /// Restores the backup over the panel, and expects the answer of a successful restore.
    async fn restore(&self) -> anyhow::Result<()> {
        let path = format!("/api/disaster-recovery/backups/{}/restore", self.backup);
        reqwest::Client::new()
            .post(localhost_url(&self.panel, &path))
            .header("cookie", self.session_cookie().await?)
            .json(&json!({ "passphrase": PASSPHRASE }))
            .send()
            .await
            .context("the restore got no answer")?
            .error_for_status()?;
        Ok(())
    }

    async fn session_cookie(&self) -> anyhow::Result<String> {
        session_cookie_from(&localhost_url(&self.panel, ""), USERNAME, PASSWORD).await
    }

    /// Sends a request to the later port and waits until the upstream server got it.
    async fn begin_request(&self) -> anyhow::Result<JoinHandle<reqwest::Result<String>>> {
        let request = reqwest::Client::new().get(self.later.http_url("/"));
        let answer =
            tokio::spawn(async move { request.send().await?.error_for_status()?.text().await });
        tokio::time::timeout(Duration::from_secs(10), self.gate.started.notified())
            .await
            .context("the request did not reach the upstream server")?;
        Ok(answer)
    }

    async fn wait_for_closed_ports(&self) -> anyhow::Result<()> {
        let closed = || async { Ok(!accepts(&self.later).await?) };
        wait_until(closed, "the server keeps the later port open").await
    }

    /// Waits until the server serves the state of the backup, whose audit log names who restored it.
    async fn wait_for_restored_state(&self) -> anyhow::Result<()> {
        self.wait_for_closed_ports().await?;
        wait_for_panel(&self.panel).await?;
        assert!(
            !accepts(&self.later).await?,
            "the restart kept the later port"
        );
        let path = "/api/audit?action=restore_disaster_recovery_backup";
        let entries: Value = reqwest::Client::new()
            .get(localhost_url(&self.panel, path))
            .header("cookie", self.session_cookie().await?)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(entries[0]["username"], USERNAME, "{entries}");
        Ok(())
    }

    async fn stop(&mut self) -> anyhow::Result<()> {
        send_signal(&self.process.0, libc::SIGTERM);
        self.wait_for_success().await
    }

    async fn wait_for_success(&mut self) -> anyhow::Result<()> {
        let status = wait_for_exit(&mut self.process.0).await?;
        anyhow::ensure!(status.success(), "the server failed: {status}");
        Ok(())
    }
}

/// Saves the port `later` and its proxy next to the port of the panel.
async fn add_later_port(
    dir: &ServerDir,
    panel: &TestPort,
    later: &TestPort,
    panel_proxy: r3v3rs3_api::proxy::ProxyEntry,
    gate: Arc<Gate>,
) -> anyhow::Result<()> {
    let storage = SqliteStorage::open(&dir.0).await?;
    let ports = [
        http_port_entry("http", panel),
        http_port_entry("later", later),
    ];
    storage.save_ports(&ports).await?;
    let slow = slow_proxy("later", gate).await?;
    storage.save_proxies(&[panel_proxy, slow]).await?;
    storage.pool().close().await;
    Ok(())
}

async fn accepts(port: &TestPort) -> anyhow::Result<bool> {
    Ok(TcpStream::connect(port.socket_addr()).await.is_ok())
}

async fn check_restart(name: &str, worker_mode: WorkerMode, listen: bool) -> anyhow::Result<()> {
    let mut server = RestoreServer::start(name, worker_mode, listen).await?;
    server.restore().await?;
    server.wait_for_restored_state().await?;
    let ended = server.process.0.try_wait()?;
    assert!(ended.is_none(), "the restart ended the process: {ended:?}");
    server.stop().await
}

#[tokio::test]
async fn a_restore_restarts_the_server() -> anyhow::Result<()> {
    check_restart("restart", WorkerMode::Off, true).await
}

/// Only a proxy of the server serves the panel, so the ports carry the answer of the restore.
#[tokio::test]
async fn a_restore_restarts_a_server_whose_panel_has_no_listener() -> anyhow::Result<()> {
    check_restart("restart-proxied", WorkerMode::Off, false).await
}

/// The worker carries the answer of the restore, and the next worker serves the restored ports.
#[tokio::test]
async fn a_restore_restarts_a_server_with_workers() -> anyhow::Result<()> {
    check_restart("restart-workers", WorkerMode::Workers, true).await
}

/// `systemctl stop` during the restart must stop the service. A server that starts again would run
/// until systemd kills it.
#[tokio::test]
async fn a_stop_signal_during_the_restart_ends_the_server() -> anyhow::Result<()> {
    let mut server = RestoreServer::start("restart-stop", WorkerMode::Off, true).await?;
    let answer = server.begin_request().await?;
    server.restore().await?;
    server.wait_for_closed_ports().await?;
    send_signal(&server.process.0, libc::SIGTERM);
    server.gate.release.notify_one();
    assert_eq!(answer.await??, "finished");
    server.wait_for_success().await
}

/// Restores a backup on a server whose binary is gone, so the restart fails.
async fn check_failed_restart(name: &str, worker_mode: WorkerMode) -> anyhow::Result<()> {
    let prepared = Prepared::new(name, worker_mode).await?;
    let exe = prepared.dir.0.join("r3-server");
    std::fs::copy(SERVER_EXE, &exe)?;
    let mut server = prepared.start(&exe, true).await?;
    std::fs::remove_file(&exe)?;

    server.restore().await?;
    let status = wait_for_exit(&mut server.process.0).await?;
    assert!(status.code().is_some_and(|code| code != 0), "{status}");
    assert!(has_pending_restore(&server.dir.0)?, "the backup is lost");
    Ok(())
}

/// The unit of the service has `Restart=on-failure`, and systemd starts such a service again only
/// after an exit code other than 0 (systemd.service(5)). The backup waits for that start.
#[tokio::test]
async fn a_failed_restart_ends_the_server_with_an_error() -> anyhow::Result<()> {
    check_failed_restart("restart-failed", WorkerMode::Off).await
}

#[tokio::test]
async fn a_failed_restart_ends_a_server_with_workers_with_an_error() -> anyhow::Result<()> {
    check_failed_restart("restart-failed-workers", WorkerMode::Workers).await
}

/// Opens a connection to the panel that the process closes when it stops taking requests.
async fn idle_connection(panel: &TestPort) -> anyhow::Result<TcpStream> {
    let mut client = TcpStream::connect(panel.socket_addr()).await?;
    client
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await?;
    client.read_u8().await.context("the panel did not answer")?;
    Ok(client)
}

/// Waits until the server closes the connection, and fails with `message` when it does not.
async fn wait_for_close(mut client: TcpStream, message: &'static str) -> anyhow::Result<()> {
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), client.read_to_end(&mut rest))
        .await
        .context(message)??;
    Ok(())
}

/// Puts a program at the path of the server binary, as an upgrade does. The program creates `marker`
/// and becomes the server.
fn install_release(exe: &Path, marker: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let staged = exe.with_extension("new");
    let script = format!(
        "#!/bin/sh\n: > '{}'\nexec '{SERVER_EXE}' \"$@\"\n",
        marker.display()
    );
    std::fs::write(&staged, script)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staged, exe)?;
    Ok(())
}

/// An upgrade must run the installed release (`systemctl reload` and the upgrade of the panel ask
/// the same way). The workers hold the ports, so the server restarts instead of a handover. It
/// finishes its running requests first, and the process keeps its id.
#[tokio::test]
async fn an_upgrade_restarts_a_server_with_workers_on_the_installed_release() -> anyhow::Result<()>
{
    let prepared = Prepared::new("restart-release", WorkerMode::Workers).await?;
    let exe = prepared.dir.0.join("r3-server");
    std::fs::copy(SERVER_EXE, &exe)?;
    let mut server = prepared.start(&exe, true).await?;
    let marker = server.dir.0.join("installed-release-ran");
    install_release(&exe, &marker)?;

    let answer = server.begin_request().await?;
    send_signal(&server.process.0, libc::SIGUSR2);
    server.wait_for_closed_ports().await?;
    server.gate.release.notify_one();
    assert_eq!(answer.await??, "finished");
    wait_for_panel(&server.panel).await?;
    assert!(marker.exists(), "the old release serves the panel");
    server.stop().await
}

/// The new process of an upgrade reads the config again, so it can be the first one with workers.
/// An upgrade that it gets while the previous process still runs must not get lost.
#[tokio::test]
async fn an_upgrade_with_workers_waits_for_the_previous_process() -> anyhow::Result<()> {
    let (mut server, answer, pid) =
        start_upgraded("restart-to-workers", WorkerMode::Workers).await?;
    wait_for_panel(&server.panel).await?;
    let idle = idle_connection(&server.panel).await?;
    crate::worker_test::signal_worker(pid, libc::SIGUSR2)?;
    end_previous_process(&mut server, answer).await?;
    wait_for_close(idle, "the server never restarted").await?;
    wait_for_panel(&server.panel).await?;
    stop_restarted(&server, pid).await
}

async fn save_worker_mode(dir: &ServerDir, worker_mode: WorkerMode) -> anyhow::Result<()> {
    let storage = SqliteStorage::open(&dir.0).await?;
    let config = AppConfig {
        worker_mode,
        ..storage.load_app_config().await
    };
    storage.save_app_config(&config).await?;
    storage.pool().close().await;
    Ok(())
}

/// Starts the server and upgrades it while a request holds the previous process. The new process
/// runs in `worker_mode` and serves the ports then, and it read the state before the restore.
async fn start_upgraded(
    name: &str,
    worker_mode: WorkerMode,
) -> anyhow::Result<(RestoreServer, JoinHandle<reqwest::Result<String>>, u32)> {
    let server = RestoreServer::start(name, WorkerMode::Off, true).await?;
    save_worker_mode(&server.dir, worker_mode).await?;
    let answer = server.begin_request().await?;
    let idle = idle_connection(&server.panel).await?;
    send_signal(&server.process.0, libc::SIGUSR2);
    wait_for_close(idle, "the previous process handed nothing over").await?;
    let pid = new_process(&server)?;
    Ok((server, answer, pid))
}

/// The id of the process that the upgrade started.
fn new_process(server: &RestoreServer) -> anyhow::Result<u32> {
    let mut pids = server_pids(&server.dir.0)?;
    pids.retain(|pid| *pid != server.process.0.id());
    anyhow::ensure!(pids.len() == 1, "the new processes are {pids:?}");
    Ok(pids[0])
}

/// Lets the previous process of the upgrade answer its request and end.
async fn end_previous_process(
    server: &mut RestoreServer,
    answer: JoinHandle<reqwest::Result<String>>,
) -> anyhow::Result<()> {
    server.gate.release.notify_one();
    assert_eq!(answer.await??, "finished");
    server.wait_for_success().await
}

/// Stops the process that the upgrade started, which keeps its id over a restart.
async fn stop_restarted(server: &RestoreServer, pid: u32) -> anyhow::Result<()> {
    assert_eq!(
        new_process(server)?,
        pid,
        "the restart changed the process id"
    );
    stop_new_process(SERVER_EXE, &server.dir.0).await
}

/// Lets the previous process of the upgrade end, and expects that the new one restarts with the
/// restored state.
async fn check_upgraded_restart(
    mut server: RestoreServer,
    answer: JoinHandle<reqwest::Result<String>>,
    pid: u32,
) -> anyhow::Result<()> {
    end_previous_process(&mut server, answer).await?;
    server.wait_for_restored_state().await?;
    stop_restarted(&server, pid).await
}

/// After an upgrade the previous process keeps the database open while it finishes its requests, and
/// SQLite forbids to replace an open database (https://www.sqlite.org/howtocorrupt.html, 4.2). The
/// new process serves until then, so the wait is no outage.
#[tokio::test]
async fn a_restore_after_an_upgrade_waits_for_the_previous_process() -> anyhow::Result<()> {
    let (server, answer, pid) = start_upgraded("restart-upgraded", WorkerMode::Off).await?;
    // The new process closes this connection as soon as it stops taking requests.
    let mut idle = idle_connection(&server.panel).await?;
    server.restore().await?;
    let mut rest = Vec::new();
    let closed = tokio::time::timeout(Duration::from_secs(2), idle.read_to_end(&mut rest)).await;
    assert!(
        closed.is_err(),
        "the new process stopped before the previous one ended"
    );
    wait_for_panel(&server.panel).await?;
    assert!(accepts(&server.later).await?, "the wait closed the ports");
    check_upgraded_restart(server, answer, pid).await
}

/// The previous process can answer a restore after the new one read the old state. Without a restart
/// the restored state would wait for the next start and then drop every change until that day.
#[tokio::test]
async fn a_restore_of_the_previous_process_restarts_the_new_one() -> anyhow::Result<()> {
    let (server, answer, pid) = start_upgraded("restart-late", WorkerMode::Off).await?;
    let staged = stage_backup_restore(&server.dir.0, &server.backup, Some(PASSPHRASE)).await?;
    let record = r3v3rs3::audit::AuditRecord::new(
        r3v3rs3_api::audit::AuditAction::RestoreDisasterRecoveryBackup,
    );
    staged.record_audit(USERNAME, None, record).await?;
    staged.commit()?;
    check_upgraded_restart(server, answer, pid).await
}
