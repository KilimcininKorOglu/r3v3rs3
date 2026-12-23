//! The log files of the server. The requirement: a log file replaces the standard output, so an
//! operator finds there what the server does until its process ends, not only the start.

use crate::common;
use common::process::{
    SERVER_EXE, ServerDir, ServerProcess, localhost_url, panel_proxy, send_signal, start_command,
    wait_for_exit, wait_for_panel,
};
use common::{TestPort, alloc_tcp_port, wait_until};
use r3v3rs3_api::app::AppConfig;
use std::path::Path;

/// A server that writes both log files and answers on `port`.
struct LoggedServer {
    process: ServerProcess,
    port: TestPort,
    dir: ServerDir,
}

impl LoggedServer {
    async fn start(name: &str) -> anyhow::Result<Self> {
        let webui = alloc_tcp_port().await?.socket_addr();
        let port = alloc_tcp_port().await?;
        let dir = ServerDir::new(name, &AppConfig::default()).await?;
        dir.save_http_proxy(&port, panel_proxy("http", webui))
            .await?;
        let mut command = start_command(Path::new(SERVER_EXE), &dir.0, webui, false);
        command.args(["--log", "server.log", "--access-log", "requests.log"]);
        let process = ServerProcess(command.spawn()?);
        wait_for_panel(&port).await?;
        Ok(Self { process, port, dir })
    }

    /// The text of a log file. The server starts a new file every hour and adds the hour to its
    /// name.
    fn read(&self, name: &str) -> anyhow::Result<String> {
        let mut text = String::new();
        for entry in std::fs::read_dir(&self.dir.0)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(name) {
                text.push_str(&std::fs::read_to_string(entry.path())?);
            }
        }
        Ok(text)
    }

    async fn stop(&mut self) -> anyhow::Result<()> {
        send_signal(&self.process.0, libc::SIGTERM);
        let status = wait_for_exit(&mut self.process.0).await?;
        anyhow::ensure!(status.success(), "the server failed: {status}");
        Ok(())
    }
}

#[tokio::test]
async fn the_access_log_file_names_a_request_to_the_running_server() -> anyhow::Result<()> {
    let mut server = LoggedServer::start("access-log-file").await?;
    reqwest::get(localhost_url(&server.port, "/request-of-the-test")).await?;
    let logged = || async {
        let log = server.read("requests.log")?;
        Ok(log.contains("/request-of-the-test"))
    };
    wait_until(logged, "the access log file misses the request").await?;
    server.stop().await
}

#[tokio::test]
async fn the_log_file_tells_about_the_stop() -> anyhow::Result<()> {
    let mut server = LoggedServer::start("log-file").await?;
    let start = server.read("server.log")?;
    assert!(!start.is_empty(), "the log file is empty");
    server.stop().await?;
    let end = server.read("server.log")?;
    assert!(end.len() > start.len(), "nothing after the start: {end}");
    Ok(())
}
