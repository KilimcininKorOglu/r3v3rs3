//! The stop of a server in the workers mode, where another process serves the ports. The
//! requirement is the graceful shutdown of RFC 9112 section 9.6: the server takes no new request
//! and answers every request that runs.

use crate::common;
use crate::worker_test::signal_worker;
use anyhow::Context as _;
use axum::{Router, routing::get};
use common::process::{
    PASSWORD, ServerDir, ServerProcess, USERNAME, localhost_url, panel_proxy, send_signal,
    stop_with_busy_database, wait_for_exit, wait_for_panel,
};
use common::{
    TestPort, alloc_tcp_port, http_proxy_entry, http_route, serve_http_upstream,
    session_cookie_from, wait_until,
};
use r3v3rs3_api::{
    app::{AppConfig, WorkerMode, WorkerStatusReport},
    log::SystemLogRow,
    proxy::{HttpProxy, ProxyEntry},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{net::TcpStream, sync::Notify, task::JoinHandle};

/// Holds the answer of the upstream server back until the test releases it.
#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) started: Notify,
    pub(crate) release: Notify,
}

async fn slow(gate: Arc<Gate>) -> &'static str {
    gate.started.notify_one();
    gate.release.notified().await;
    "finished"
}

/// The proxy of an upstream server that answers when the gate opens.
pub(crate) async fn slow_proxy(port_id: &str, gate: Arc<Gate>) -> anyhow::Result<ProxyEntry> {
    let app = Router::new().route("/", get(move || slow(gate.clone())));
    let upstream = serve_http_upstream(app).await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        ..Default::default()
    };
    Ok(http_proxy_entry("proxy", port_id, proxy))
}

/// A server process whose worker process serves `port`.
struct WorkersServer {
    process: ServerProcess,
    port: TestPort,
    worker: u32,
    gate: Arc<Gate>,
    _dir: ServerDir,
}

impl WorkersServer {
    async fn start(name: &str, graceful_timeout: Duration) -> anyhow::Result<Self> {
        let config = AppConfig {
            worker_mode: WorkerMode::Workers,
            shutdown_graceful_timeout: graceful_timeout,
            ..Default::default()
        };
        let panel = alloc_tcp_port().await?;
        let port = alloc_tcp_port().await?;
        let gate = Arc::new(Gate::default());
        let dir = ServerDir::new(name, &config).await?;
        dir.save_http_proxy(&port, slow_proxy("http", gate.clone()).await?)
            .await?;
        let process = ServerProcess::start(&dir.0, panel.socket_addr(), true)?;
        wait_for_panel(&panel).await?;
        Ok(Self {
            process,
            port,
            worker: worker_pid(&panel).await?,
            gate,
            _dir: dir,
        })
    }

    /// Sends a request to the port and waits until the upstream server got it.
    async fn begin_request(&self) -> anyhow::Result<JoinHandle<reqwest::Result<String>>> {
        let request = reqwest::Client::new().get(self.port.http_url("/"));
        let answer =
            tokio::spawn(async move { request.send().await?.error_for_status()?.text().await });
        tokio::time::timeout(Duration::from_secs(10), self.gate.started.notified())
            .await
            .context("the request did not reach the upstream server")?;
        Ok(answer)
    }

    async fn wait_for_refusal(&self) -> anyhow::Result<()> {
        let addr = self.port.socket_addr();
        wait_until(
            || async move { Ok(TcpStream::connect(addr).await.is_err()) },
            "the port still accepts connections after the stop",
        )
        .await
    }

    async fn wait_for_success(&mut self) -> anyhow::Result<()> {
        let status = wait_for_exit(&mut self.process.0).await?;
        anyhow::ensure!(status.success(), "the server failed: {status}");
        Ok(())
    }
}

/// Reads the process id of the worker from the panel. The master knows it once the worker answered
/// its first heartbeat.
async fn worker_pid(panel: &TestPort) -> anyhow::Result<u32> {
    let cookie = session_cookie_from(&localhost_url(panel, ""), USERNAME, PASSWORD).await?;
    let client = reqwest::Client::new();
    for _ in 0..100 {
        let report = client
            .get(localhost_url(panel, "/api/workers"))
            .header("cookie", &cookie)
            .send()
            .await?
            .error_for_status()?
            .json::<WorkerStatusReport>()
            .await?;
        let status = report.workers.first().and_then(|w| w.status.as_ref());
        if let Some(status) = status {
            return Ok(status.pid);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the master reports no worker status")
}

/// Stops the server with `stop` while a request runs, and expects its complete answer.
async fn check_running_request(
    name: &str,
    stop: impl FnOnce(&WorkersServer) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut server = WorkersServer::start(name, Duration::from_secs(30)).await?;
    let answer = server.begin_request().await?;
    stop(&server)?;
    server.wait_for_refusal().await?;
    server.gate.release.notify_one();
    let answer = answer
        .await?
        .context("the running request got no answer after the stop")?;
    assert_eq!(answer, "finished");
    server.wait_for_success().await
}

/// `kill <pid>` reaches the master only.
#[tokio::test]
async fn a_stop_of_the_master_answers_the_running_request_of_the_worker() -> anyhow::Result<()> {
    check_running_request("stop-worker", |server| {
        send_signal(&server.process.0, libc::SIGTERM);
        Ok(())
    })
    .await
}

/// `systemctl stop` sends the `KillSignal` of the unit, SIGINT, to every process of the service
/// (systemd.kill(5), `KillMode=control-group`), and Ctrl-C sends it to every process of the
/// terminal job.
#[tokio::test]
async fn a_stop_of_the_whole_service_answers_the_running_request_of_the_worker()
-> anyhow::Result<()> {
    check_running_request("stop-service", |server| {
        signal_worker(server.worker, libc::SIGINT)?;
        send_signal(&server.process.0, libc::SIGINT);
        Ok(())
    })
    .await
}

/// The same with SIGTERM, the default signal of systemd and of a container runtime.
#[tokio::test]
async fn a_sigterm_to_the_whole_service_answers_the_running_request_of_the_worker()
-> anyhow::Result<()> {
    check_running_request("term-service", |server| {
        signal_worker(server.worker, libc::SIGTERM)?;
        send_signal(&server.process.0, libc::SIGTERM);
        Ok(())
    })
    .await
}

/// The requirement: `shutdown_graceful_timeout` is the longest time that a stop waits, also for a
/// worker that hangs. The stop leaves no process behind.
#[tokio::test]
async fn a_worker_that_hangs_delays_the_stop_for_one_timeout() -> anyhow::Result<()> {
    const TIMEOUT: Duration = Duration::from_secs(4);
    let mut server = WorkersServer::start("stop-hung", TIMEOUT).await?;
    signal_worker(server.worker, libc::SIGSTOP)?;
    let started = std::time::Instant::now();
    send_signal(&server.process.0, libc::SIGTERM);
    let ended = server.wait_for_success().await;
    let took = started.elapsed();
    let worker_is_gone = signal_worker(server.worker, libc::SIGKILL).is_err();
    ended?;
    assert!(worker_is_gone, "the stop left the worker behind");
    assert!(
        took >= TIMEOUT,
        "the stop did not wait for the worker: {took:?}"
    );
    assert!(took < TIMEOUT * 2, "the stop waited too long: {took:?}");
    Ok(())
}

/// After a crash of the master, systemd sends the `KillSignal` to the rest of the service and starts
/// the service again only when no process is left (systemd.service(5), `Restart=`). A running request
/// must not hold the restart up, because no process takes new requests until then.
#[tokio::test]
async fn a_stop_signal_ends_a_worker_without_a_master_at_once() -> anyhow::Result<()> {
    let mut server = WorkersServer::start("crash-master", Duration::from_secs(30)).await?;
    let running = server.begin_request().await?;
    server.process.0.kill()?;
    server.process.0.wait()?;
    signal_worker(server.worker, libc::SIGINT)?;
    let worker = server.worker;
    let ended = wait_until(
        || async move { Ok(signal_worker(worker, 0).is_err()) },
        "the worker waits for the running request",
    )
    .await;
    if ended.is_err() {
        signal_worker(worker, libc::SIGKILL)?;
    }
    running.abort();
    ended
}

/// Stops a server right after a failed request, while another process holds the log database, and
/// returns how many rows of `log.db` name the request.
async fn logged_before_the_stop(name: &str, worker_mode: WorkerMode) -> anyhow::Result<usize> {
    let config = AppConfig {
        worker_mode,
        ..Default::default()
    };
    let (panel, port) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
    let dir = ServerDir::new(name, &config).await?;
    // Nothing listens on the upstream port, and the proxy logs that.
    let refused = alloc_tcp_port().await?;
    let proxy = panel_proxy("http", refused.socket_addr());
    dir.save_http_proxy(&port, proxy).await?;
    let mut process = ServerProcess::start(&dir.0, panel.socket_addr(), true)?;
    wait_for_panel(&panel).await?;
    let request = send_failing_request(&port);
    stop_with_busy_database(&mut process.0, &dir.0.join("log.db"), request).await?;
    count_rows_of_request(&dir.0).await
}

async fn send_failing_request(port: &TestPort) -> anyhow::Result<()> {
    let answer = reqwest::Client::new()
        .get(localhost_url(port, "/"))
        .header("x-request-id", "last-request")
        .send()
        .await?;
    assert_eq!(answer.status(), 502);
    Ok(())
}

async fn count_rows_of_request(dir: &Path) -> anyhow::Result<usize> {
    let reader = r3v3rs3::admin::logs::LogReader::new(&dir.join("log.db")).await?;
    let rows = reader.fetch_system_log("panel", None, None, None).await?;
    let of_request = |row: &&SystemLogRow| {
        let id = row.fields.get("request_id");
        id.is_some_and(|id| id == "last-request")
    };
    Ok(rows.iter().filter(of_request).count())
}

/// The last log rows tell why a server stopped, so a stop writes the rows that a busy log database
/// did not take yet.
#[tokio::test]
async fn a_stop_writes_the_waiting_log_rows() -> anyhow::Result<()> {
    let rows = logged_before_the_stop("stop-log", WorkerMode::Off).await?;
    assert!(rows > 0, "the stop lost the log of the last request");
    Ok(())
}

#[tokio::test]
async fn a_stop_writes_the_waiting_log_rows_of_a_worker() -> anyhow::Result<()> {
    let rows = logged_before_the_stop("stop-log-workers", WorkerMode::Workers).await?;
    assert!(rows > 0, "the stop lost the log of the last request");
    Ok(())
}

/// The worker takes its orders from the master alone, so it must end by itself when the master
/// dies. A worker that stays would keep the ports, and the next start could not open them.
#[tokio::test]
async fn a_worker_ends_when_its_master_is_killed() -> anyhow::Result<()> {
    let mut server = WorkersServer::start("kill-master", Duration::from_secs(30)).await?;
    server.process.0.kill()?;
    server.process.0.wait()?;
    let refused = server.wait_for_refusal().await;
    if refused.is_err() {
        signal_worker(server.worker, libc::SIGKILL)?;
    }
    refused
}
