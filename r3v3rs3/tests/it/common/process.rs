//! The real server binary with its panel, for the tests of what a signal does to the process.

use super::{
    TestPort, alloc_tcp_port, http_port_entry, http_proxy_entry, http_route, session_cookie_from,
    wait_until,
};
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::proxy::{HttpProxy, ProxyEntry};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

pub const USERNAME: &str = "admin";
pub const PASSWORD: &str = "admin-secret";
pub const SERVER_EXE: &str = env!("CARGO_BIN_EXE_r3-server");

/// A config directory that is deleted at the end of the test.
pub struct ServerDir(pub PathBuf);

impl ServerDir {
    /// Creates the directory with the config and one admin account.
    pub async fn new(name: &str, config: &AppConfig) -> anyhow::Result<Self> {
        // An error means that another test of this binary installed the provider first.
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let dir = Self(std::env::temp_dir().join(format!("r3v3rs3-{name}-{unique}")));
        std::fs::create_dir_all(&dir.0)?;
        let storage = SqliteStorage::open(&dir.0).await?;
        storage.save_app_config(config).await?;
        storage
            .add_account(USERNAME, PASSWORD, false, Role::Admin)
            .await?;
        storage.pool().close().await;
        Ok(dir)
    }

    /// Saves one HTTP port and its proxy.
    pub async fn save_http_proxy(&self, port: &TestPort, proxy: ProxyEntry) -> anyhow::Result<()> {
        let storage = SqliteStorage::open(&self.0).await?;
        storage.save_ports(&[http_port_entry("http", port)]).await?;
        storage.save_proxies(&[proxy]).await?;
        storage.pool().close().await;
        Ok(())
    }
}

impl Drop for ServerDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("failed to delete {}: {err}", self.0.display());
        }
    }
}

/// The ids of the server processes that run on the config directory, also of one that an upgrade
/// started. The pattern names the directory, so the servers of other tests stay out.
pub fn server_pids(dir: &Path) -> anyhow::Result<Vec<u32>> {
    let pattern = format!("^{SERVER_EXE} start .*{}", dir.display());
    let found = Command::new("pgrep").args(["-f", &pattern]).output()?;
    let pids = String::from_utf8(found.stdout)?;
    pids.lines().map(|pid| Ok(pid.trim().parse()?)).collect()
}

pub fn send_signal(process: &Child, signal: i32) {
    // SAFETY: kill sends a signal to the server process and touches no memory.
    let sent = unsafe { libc::kill(process.id() as i32, signal) };
    assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
}

/// Waits for the end of the process, for less time than the default graceful timeout of 30 s, so a
/// process that only ends with that timeout fails the test. A process that does not end is killed.
pub async fn wait_for_exit(process: &mut Child) -> anyhow::Result<ExitStatus> {
    for _ in 0..150 {
        if let Some(status) = process.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    process.kill()?;
    process.wait()?;
    anyhow::bail!("the process did not exit within 15 s")
}

/// Runs `action` and asks the server to stop while another writer holds its database at `path`.
/// The writer lets go two seconds later, and the server must end without an error.
pub async fn stop_with_busy_database(
    process: &mut Child,
    path: &Path,
    action: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    let database = r3v3rs3::log::open_database(path).await?;
    let lock = database.begin_with("BEGIN IMMEDIATE").await?;
    action.await?;
    send_signal(process, libc::SIGTERM);
    tokio::time::sleep(Duration::from_secs(2)).await;
    lock.commit().await?;
    database.close().await;
    let status = wait_for_exit(process).await?;
    anyhow::ensure!(status.success(), "the server failed: {status}");
    Ok(())
}

/// A server process that is killed at the end of the test.
pub struct ServerProcess(pub Child);

impl ServerProcess {
    /// Starts the server on the directory. Only a proxy serves the panel when `listen` is off.
    pub fn start(dir: &Path, panel: SocketAddr, listen: bool) -> anyhow::Result<Self> {
        Self::start_exe(Path::new(SERVER_EXE), dir, panel, listen)
    }

    /// Like `start`, with the server binary at `exe`.
    pub fn start_exe(
        exe: &Path,
        dir: &Path,
        panel: SocketAddr,
        listen: bool,
    ) -> anyhow::Result<Self> {
        Ok(Self(start_command(exe, dir, panel, listen).spawn()?))
    }
}

/// The command of `ServerProcess::start_exe`, for a test that adds arguments.
pub fn start_command(exe: &Path, dir: &Path, panel: SocketAddr, listen: bool) -> Command {
    let mut command = Command::new(exe);
    command
        .args(["start", "--webui", &panel.to_string()])
        .arg(format!("--webui-listen={listen}"))
        .arg("--config-dir")
        .arg(dir)
        .arg("--log-dir")
        .arg(dir)
        .stdin(Stdio::null());
    // On macOS the server reads the system roots from the keychain. After that, the `exec` of a
    // restart can take more than 30 s on a busy machine. With a file of roots it does not.
    if cfg!(target_os = "macos") {
        command.env("SSL_CERT_FILE", "/etc/ssl/cert.pem");
    }
    command
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        // The process of a passed test already ended, and `kill` is a no-op for it.
        if let Err(err) = self.0.kill().and_then(|()| self.0.wait()) {
            eprintln!("failed to stop the server: {err}");
        }
    }
}

/// A server process that answers panel requests on `port`.
pub struct PanelServer {
    process: ServerProcess,
    pub port: TestPort,
    _dir: ServerDir,
}

impl PanelServer {
    /// The panel has a listener of its own.
    pub async fn start(name: &str, config: &AppConfig) -> anyhow::Result<Self> {
        let port = alloc_tcp_port().await?;
        let dir = ServerDir::new(name, config).await?;
        let process = ServerProcess::start(&dir.0, port.socket_addr(), true)?;
        wait_for_panel(&port).await?;
        Ok(Self {
            process,
            port,
            _dir: dir,
        })
    }

    /// Only a proxy of the server serves the panel.
    pub async fn start_proxied(name: &str, config: &AppConfig) -> anyhow::Result<Self> {
        Self::start_behind_proxy(name, config, false).await
    }

    /// A proxy of the server serves the panel, which also has a listener of its own.
    pub async fn start_proxied_listening(name: &str, config: &AppConfig) -> anyhow::Result<Self> {
        Self::start_behind_proxy(name, config, true).await
    }

    async fn start_behind_proxy(
        name: &str,
        config: &AppConfig,
        listen: bool,
    ) -> anyhow::Result<Self> {
        let panel = alloc_tcp_port().await?.socket_addr();
        let port = alloc_tcp_port().await?;
        let dir = ServerDir::new(name, config).await?;
        dir.save_http_proxy(&port, panel_proxy("http", panel))
            .await?;
        let process = ServerProcess::start(&dir.0, panel, listen)?;
        wait_for_panel(&port).await?;
        Ok(Self {
            process,
            port,
            _dir: dir,
        })
    }

    pub async fn session_cookie(&self) -> anyhow::Result<String> {
        session_cookie_from(&localhost_url(&self.port, ""), USERNAME, PASSWORD).await
    }

    /// Asks the process to stop.
    pub fn terminate(&self) {
        send_signal(&self.process.0, libc::SIGTERM);
    }

    pub async fn wait_for_success(&mut self) -> anyhow::Result<()> {
        let status = wait_for_exit(&mut self.process.0).await?;
        anyhow::ensure!(status.success(), "the server failed: {status}");
        Ok(())
    }
}

/// The proxy that serves the panel at `panel` for the host `localhost`.
pub fn panel_proxy(port_id: &str, panel: SocketAddr) -> ProxyEntry {
    let http = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &format!("http://{panel}/"), None)],
        ..Default::default()
    };
    http_proxy_entry("panel", port_id, http)
}

/// The loopback address of a port, for a client that names the host `localhost`.
pub fn localhost_url(port: &TestPort, path: &str) -> String {
    format!("http://localhost:{}{path}", port.socket_addr().port())
}

/// Whether the panel answers a new client.
async fn panel_answers(port: &TestPort) -> anyhow::Result<bool> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let answer = client.get(localhost_url(port, "/healthz")).send().await;
    Ok(answer.is_ok_and(|response| response.status() == 200))
}

pub async fn wait_for_panel(port: &TestPort) -> anyhow::Result<()> {
    wait_until(|| panel_answers(port), "the panel does not answer").await
}

pub async fn wait_for_panel_stop(port: &TestPort) -> anyhow::Result<()> {
    let stopped = || async { Ok(!panel_answers(port).await?) };
    wait_until(stopped, "the panel still takes new requests").await
}
