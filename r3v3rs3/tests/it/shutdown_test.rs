//! The graceful drain: an open connection keeps streaming after the shutdown, and the listener
//! refuses the new connections while the old ones run.

use crate::common;
use anyhow::Context as _;
use common::process::{
    PASSWORD, PanelServer, USERNAME, localhost_url, wait_for_panel, wait_for_panel_stop,
};
use common::{TestPort, alloc_tcp_port, port_entry, wait_for_listener, wait_until, with_server};
use r3v3rs3::accounts::Caller;
use r3v3rs3::command::{ErasedRpcMethod, ServerCommand};
use r3v3rs3::config::new_appinfo;
use r3v3rs3::notify::Notification;
use r3v3rs3::platform::PlatformHandle;
use r3v3rs3::server::rpc::auth::GetPlatform;
use r3v3rs3::server::rpc::config::{GetConfig, SetConfig};
use r3v3rs3::server::rpc::ports::UpdatePort;
use r3v3rs3::server::rpc::{RpcMethod, RpcWrapper};
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3_api::{
    app::{AppConfig, WebhookConfig},
    port::UpstreamServer,
    proxy::{Proxy, ProxyEntry, ProxyKind, TcpProxy},
};
use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Echoes every chunk back until the client closes the connection.
async fn echo_upstream(mut socket: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

/// Starts the echo upstream on the given address.
fn spawn_echo_upstream(upstream_addr: std::net::SocketAddr) {
    tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(upstream_addr).await.unwrap();
        loop {
            if let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(echo_upstream(socket));
            }
        }
    });
}

/// Opens a connection through the proxy and checks that it echoes before the shutdown.
async fn open_echo_connection(
    proxy_addr: std::net::SocketAddr,
) -> anyhow::Result<tokio::net::TcpStream> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    wait_for_listener(proxy_addr).await?;

    let mut open = tokio::net::TcpStream::connect(proxy_addr).await?;
    open.write_all(b"before").await?;
    let mut buf = [0u8; 6];
    open.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"before");
    Ok(open)
}

/// Checks that the open connection still streams after the shutdown while the listener refuses
/// the new connections.
async fn check_drain(
    mut open: tokio::net::TcpStream,
    proxy_addr: std::net::SocketAddr,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = [0u8; 6];

    // The listener is gone, so the kernel refuses the new connections. Once this holds, the
    // shutdown has taken effect.
    wait_for_refusal(proxy_addr).await?;

    // The old connection still streams after the shutdown took effect.
    open.write_all(b"after").await?;
    open.read_exact(&mut buf[..5]).await?;
    assert_eq!(&buf[..5], b"after");

    // Dropping the old connection lets the drain end, so `with_server` returns.
    drop(open);
    Ok(())
}

#[tokio::test]
async fn shutdown_drains_the_open_connections() -> anyhow::Result<()> {
    let listen_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(listen_port.socket_addr());

    let config = tcp_proxy_storage(AppConfig::default(), &proxy_port, &listen_port);

    with_server(config, |channels| async move {
        let proxy_addr = proxy_port.socket_addr();
        let open = open_echo_connection(proxy_addr).await?;

        channels.shutdown();
        check_drain(open, proxy_addr).await
    })
    .await
}

/// The time that a command may take while the server drains. The graceful timeout of these tests
/// is the default of 30 seconds, so a command that waits for its end fails.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

async fn wait_for_refusal(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    wait_until(
        || async move { Ok(tokio::net::TcpStream::connect(addr).await.is_err()) },
        "the listener still accepts connections after the shutdown",
    )
    .await
}

/// The requirement: a server that stops finishes the work that runs, so a command gets its
/// answer. A graceful stop takes no new connection, so the command opens no listener.
#[tokio::test]
async fn a_port_saved_during_the_drain_is_answered_and_stays_closed() -> anyhow::Result<()> {
    let upstream = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream.socket_addr());
    let mut entry = port_entry("test", proxy_port.multiaddr_tcp());
    let config = tcp_proxy_storage(AppConfig::default(), &proxy_port, &upstream);

    with_server(config, |mut channels| async move {
        let proxy_addr = proxy_port.socket_addr();
        let open = open_echo_connection(proxy_addr).await?;
        channels.shutdown();
        wait_for_refusal(proxy_addr).await?;

        entry.port.name = "renamed".into();
        let update = common::call(&mut channels, UpdatePort { entry });
        tokio::time::timeout(COMMAND_TIMEOUT, update)
            .await
            .context("the draining server did not answer the port update")???;
        assert!(
            tokio::net::TcpStream::connect(proxy_addr).await.is_err(),
            "the port update opened the listener again"
        );
        drop(open);
        Ok(())
    })
    .await
}

/// Sends `count` notifications one after the other, as the cancelled deployments do.
async fn send_notifications(channels: &ServerChannels, count: usize) -> anyhow::Result<()> {
    for _ in 0..count {
        let notification = Notification::app_alert(
            "app".parse()?,
            "shop".into(),
            "cpu",
            "85.0%".into(),
            "80%".into(),
        );
        let sent = channels
            .command
            .send(ServerCommand::Notify { notification });
        tokio::time::timeout(COMMAND_TIMEOUT, sent)
            .await
            .context("the draining server did not take the notification")??;
    }
    Ok(())
}

/// The requirement: a stop cancels the running deployments, and the webhook still gets the
/// notification of each. The first request fails, so one delivery needs a second attempt after
/// the last connection ended, and the server must wait for it.
#[tokio::test]
async fn the_webhook_gets_the_notifications_of_a_stop() -> anyhow::Result<()> {
    let mut webhook = mockito::Server::new_async().await;
    let failed = webhook.mock("POST", "/").with_status(500).expect(1);
    let failed = failed.create_async().await;
    let delivered = webhook.mock("POST", "/").expect(3).create_async().await;

    let upstream = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream.socket_addr());
    let mut app = AppConfig::default();
    app.notifications.webhook = Some(WebhookConfig {
        url: webhook.url(),
        timeout: Duration::from_secs(5),
        ..Default::default()
    });
    let config = tcp_proxy_storage(app, &proxy_port, &upstream);

    with_server(config, |channels| async move {
        let open = open_echo_connection(proxy_port.socket_addr()).await?;
        channels.shutdown();
        wait_for_refusal(proxy_port.socket_addr()).await?;
        send_notifications(&channels, 3).await?;
        drop(open);
        Ok(())
    })
    .await?;
    failed.assert_async().await;
    delivered.assert_async().await;
    Ok(())
}

/// The requirement: `shutdown_graceful_timeout` is the longest time that a stop waits, also for a
/// job of the platform that does not end.
#[tokio::test]
async fn a_job_that_does_not_end_delays_the_stop_for_one_timeout() -> anyhow::Result<()> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    let dir = new_config_dir()?;
    let mut config = AppConfig {
        shutdown_graceful_timeout: TIMEOUT,
        ..Default::default()
    };
    config.platform.enabled = true;
    let storage = common::TestStorage::builder().config(config).build();
    let (server, mut channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let server = tokio::spawn(server.start());
    let platform = common::call(&mut channels, GetPlatform).await??;
    let job = platform.get()?.track_job();

    let started = std::time::Instant::now();
    channels.shutdown();
    server.await??;
    let took = started.elapsed();
    drop(job);
    std::fs::remove_dir_all(&dir)?;
    assert!(
        took >= TIMEOUT,
        "the stop did not wait for the job: {took:?}"
    );
    assert!(took < TIMEOUT * 2, "the stop waited too long: {took:?}");
    Ok(())
}

/// Checks for half a second that `addr` takes connections.
async fn stays_open(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    for _ in 0..10 {
        tokio::net::TcpStream::connect(addr).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Starts a job of the platform, which runs until the guard is dropped, and waits until the
/// server listens on `ports`.
async fn start_job(
    channels: &mut ServerChannels,
    ports: [std::net::SocketAddr; 2],
) -> anyhow::Result<r3v3rs3::platform::JobGuard> {
    let platform = common::call(channels, GetPlatform).await??;
    for port in ports {
        wait_for_listener(port).await?;
    }
    Ok(platform.get()?.track_job())
}

/// The requirement: a stop lets the running jobs of the platform finish. A deployment that the
/// stop cancels starts the old container again, on an agent target through the agent. So the
/// agent port stays open until the last job ended.
#[tokio::test]
async fn the_agent_port_stays_open_while_a_job_ends_the_stop() -> anyhow::Result<()> {
    let dir = new_config_dir()?;
    let proxy_port = alloc_tcp_port().await?;
    let agent_port = alloc_tcp_port().await?;
    let agent_addr = agent_port.socket_addr();
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    config.platform.agent_port = Some(agent_addr.port());
    let storage = tcp_proxy_storage(config, &proxy_port, &agent_port);
    let (server, mut channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let server = tokio::spawn(server.start());
    let job = start_job(&mut channels, [proxy_port.socket_addr(), agent_addr]).await?;

    channels.shutdown();
    wait_for_refusal(proxy_port.socket_addr()).await?;
    let open = stays_open(agent_addr).await;
    drop(job);
    server.await??;
    std::fs::remove_dir_all(&dir)?;
    open.context("the agent port closed before the job ended")?;
    let late = tokio::net::TcpStream::connect(agent_addr).await;
    assert!(late.is_err(), "the agent port outlives the server");
    Ok(())
}

/// Turns the platform on in the settings and returns whether the server opened it.
async fn enable_platform(channels: &mut ServerChannels) -> anyhow::Result<bool> {
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    let enable = common::call(channels, SetConfig { config });
    tokio::time::timeout(COMMAND_TIMEOUT, enable)
        .await
        .context("the draining server did not answer the settings update")???;
    let platform = common::call(channels, GetPlatform).await??;
    Ok(platform.get().is_ok())
}

/// The requirement: a server that stops starts nothing new. A platform that opens now would start
/// its jobs and its agent port after the stop already waited for the old ones.
#[tokio::test]
async fn a_platform_enabled_during_the_drain_does_not_start() -> anyhow::Result<()> {
    let dir = new_config_dir()?;
    let upstream = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream.socket_addr());
    let storage = tcp_proxy_storage(AppConfig::default(), &proxy_port, &upstream);
    let (server, mut channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let server = tokio::spawn(server.start());
    let open = open_echo_connection(proxy_port.socket_addr()).await?;
    channels.shutdown();
    wait_for_refusal(proxy_port.socket_addr()).await?;

    let opened = enable_platform(&mut channels).await?;
    drop(open);
    server.await??;
    std::fs::remove_dir_all(&dir)?;
    assert!(!opened, "the draining server opened a platform");
    Ok(())
}

/// The time that the server may need for an answer or a connection while its platform restarts.
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// Sends an RPC call without waiting for its answer, which carries `id`.
async fn send_call<M: RpcMethod + 'static>(
    channels: &ServerChannels,
    id: usize,
    method: M,
) -> anyhow::Result<()> {
    let arg = Box::new(RpcWrapper::new(method)) as Box<dyn ErasedRpcMethod>;
    let caller = Caller::system();
    let call = ServerCommand::CallMethod { id, arg, caller };
    tokio::time::timeout(COMMAND_TIMEOUT, channels.command.send(call)).await??;
    Ok(())
}

/// Waits for the next answer. Returns the id of its call and its value.
async fn next_answer(
    channels: &mut ServerChannels,
    limit: Duration,
) -> anyhow::Result<(usize, Box<dyn Any + Send + Sync>)> {
    let answer = tokio::time::timeout(limit, channels.callback.recv())
        .await
        .context("the server did not answer in time")?
        .context("the server stopped")?;
    Ok((answer.id, answer.result?))
}

/// The settings that turn the platform on. Another `agent_host` restarts it.
fn platform_config(agent_host: &str) -> AppConfig {
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    config.platform.agent_host = Some(agent_host.to_string());
    config
}

/// A running server whose platform has a job, so a restart of the platform waits for the job.
struct BusyPlatform {
    dir: PathBuf,
    channels: ServerChannels,
    server: tokio::task::JoinHandle<anyhow::Result<()>>,
    old: PlatformHandle,
    job: Option<r3v3rs3::platform::JobGuard>,
}

impl BusyPlatform {
    async fn start(storage: common::TestStorage) -> anyhow::Result<Self> {
        let dir = new_config_dir()?;
        let (server, mut channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
        let server = tokio::spawn(server.start());
        let old = common::call(&mut channels, GetPlatform).await??;
        let job = Some(old.get()?.track_job());
        Ok(Self {
            dir,
            channels,
            server,
            old,
            job,
        })
    }

    /// Stops the server and removes its config directory.
    async fn stop(self) -> anyhow::Result<()> {
        self.channels.shutdown();
        self.server.await??;
        std::fs::remove_dir_all(&self.dir)?;
        Ok(())
    }
}

/// The requirement: a reverse proxy keeps serving while its settings are saved. A platform that
/// waits for its jobs holds up neither a new connection nor another command, and the save is
/// answered once the new platform runs.
#[tokio::test]
async fn the_server_works_while_its_platform_restarts() -> anyhow::Result<()> {
    let (upstream, proxy_port) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
    spawn_echo_upstream(upstream.socket_addr());
    let storage = tcp_proxy_storage(platform_config("one.example.com"), &proxy_port, &upstream);
    let mut busy = BusyPlatform::start(storage).await?;

    let config = platform_config("two.example.com");
    send_call(&busy.channels, 1, SetConfig { config }).await?;
    send_call(&busy.channels, 2, GetConfig).await?;
    let (first, _) = next_answer(&mut busy.channels, ANSWER_LIMIT).await?;
    let echo = open_echo_connection(proxy_port.socket_addr());
    let open = tokio::time::timeout(ANSWER_LIMIT, echo).await;
    drop(open.context("the server took no connection during the restart")?);
    busy.job = None;
    let (second, _) = next_answer(&mut busy.channels, COMMAND_TIMEOUT).await?;
    busy.stop().await?;
    assert_eq!((first, second), (2, 1));
    Ok(())
}

/// The requirement: the requests of the platform and the saves keep their order. A request that
/// comes during a restart gets the new platform, not the one that closes, and the last of two
/// saves holds.
#[tokio::test]
async fn a_request_during_a_restart_gets_the_new_platform() -> anyhow::Result<()> {
    let config = platform_config("one.example.com");
    let storage = common::TestStorage::builder().config(config).build();
    let mut busy = BusyPlatform::start(storage).await?;

    let config = platform_config("two.example.com");
    send_call(&busy.channels, 1, SetConfig { config }).await?;
    send_call(&busy.channels, 2, GetPlatform).await?;
    let config = AppConfig::default();
    send_call(&busy.channels, 3, SetConfig { config }).await?;
    send_call(&busy.channels, 4, GetPlatform).await?;
    busy.job = None;
    let (order, platforms) = platform_answers(&mut busy.channels, 4).await?;
    assert_eq!(order, [1, 2, 3, 4]);
    let same = Arc::ptr_eq(platforms[0].get()?, busy.old.get()?);
    assert!(!same, "the request got the platform that closes");
    assert!(platforms[1].get().is_err(), "the last save did not hold");
    busy.stop().await
}

/// Reads `count` answers. Returns the ids of their calls and the platforms among them.
async fn platform_answers(
    channels: &mut ServerChannels,
    count: usize,
) -> anyhow::Result<(Vec<usize>, Vec<PlatformHandle>)> {
    let mut order = Vec::new();
    let mut platforms = Vec::new();
    for _ in 0..count {
        let (id, value) = next_answer(channels, COMMAND_TIMEOUT).await?;
        order.push(id);
        platforms.extend(value.downcast::<PlatformHandle>().ok().map(|value| *value));
    }
    Ok((order, platforms))
}

/// Saves settings that restart the platform. The answer to the second call proves that the
/// restart runs when this returns.
async fn begin_restart(channels: &mut ServerChannels, config: AppConfig) -> anyhow::Result<()> {
    send_call(channels, 1, SetConfig { config }).await?;
    send_call(channels, 2, GetConfig).await?;
    let (first, _) = next_answer(channels, ANSWER_LIMIT).await?;
    assert_eq!(first, 2);
    Ok(())
}

/// The requirement: a server that stops answers the requests that still run and leaves nothing
/// open. A platform that opens because of a restart that already ran when the stop came is closed
/// too, with its agent port.
#[tokio::test]
async fn a_stop_during_a_restart_closes_the_new_platform() -> anyhow::Result<()> {
    let (upstream, proxy_port) = (alloc_tcp_port().await?, alloc_tcp_port().await?);
    let agent_port = alloc_tcp_port().await?;
    let agent_addr = agent_port.socket_addr();
    let storage = tcp_proxy_storage(platform_config("one.example.com"), &proxy_port, &upstream);
    let mut busy = BusyPlatform::start(storage).await?;
    let mut config = platform_config("two.example.com");
    config.platform.agent_port = Some(agent_addr.port());
    begin_restart(&mut busy.channels, config).await?;
    send_call(&busy.channels, 3, GetPlatform).await?;
    busy.channels.shutdown();
    // The stop took effect while the job still holds up the restart.
    wait_for_refusal(proxy_port.socket_addr()).await?;
    busy.job = None;
    // The test keeps the new platform, so only the stop can close its agent port.
    let (order, _new) = platform_answers(&mut busy.channels, 2).await?;
    busy.stop().await?;
    assert_eq!(order, [1, 3]);
    let late = tokio::net::TcpStream::connect(agent_addr).await;
    assert!(late.is_err(), "the new platform outlives the server");
    Ok(())
}

/// The interim response that a server sends when it wants the body (RFC 9110, 15.2.1).
const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// Sends the head of a sign-in. The server asks for the body once the panel handles the request,
/// so the request runs when this returns.
async fn begin_sign_in(port: &TestPort) -> anyhow::Result<tokio::net::TcpStream> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut client = tokio::net::TcpStream::connect(port.socket_addr()).await?;
    client
        .write_all(
            b"POST /api/login HTTP/1.1\r\n\
              Host: localhost\r\n\
              Content-Type: application/json\r\n\
              Transfer-Encoding: chunked\r\n\
              Expect: 100-continue\r\n\
              Connection: close\r\n\r\n",
        )
        .await?;
    let mut interim = [0u8; CONTINUE.len()];
    tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut interim)).await??;
    assert_eq!(&interim, CONTINUE);
    Ok(client)
}

/// Sends the body of the sign-in and returns the status line of the answer.
async fn finish_sign_in(mut client: tokio::net::TcpStream) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = serde_json::json!({
        "username": USERNAME,
        "method": "password",
        "password": PASSWORD,
        "insecure": true,
    })
    .to_string();
    let chunks = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
    client.write_all(chunks.as_bytes()).await?;
    let mut answer = String::new();
    let read = client.read_to_string(&mut answer);
    tokio::time::timeout(Duration::from_secs(10), read).await??;
    Ok(answer.lines().next().unwrap_or_default().to_string())
}

/// Stops the server while a sign-in runs. The sign-in needs the database and the server loop, so
/// both must live until its answer.
async fn stop_during_sign_in(mut server: PanelServer) -> anyhow::Result<()> {
    let client = begin_sign_in(&server.port).await?;
    server.terminate();
    wait_for_panel_stop(&server.port).await?;
    assert_eq!(finish_sign_in(client).await?, "HTTP/1.1 200 OK");
    server.wait_for_success().await
}

/// The requirement: a graceful stop takes no new request and answers the running ones, on the
/// listener of the panel as on the ports.
#[tokio::test]
async fn a_stop_answers_the_running_request_of_the_panel() -> anyhow::Result<()> {
    let server = PanelServer::start("stop-panel", &AppConfig::default()).await?;
    stop_during_sign_in(server).await
}

/// The same requirement for a panel that only a proxy of the server serves.
#[tokio::test]
async fn a_stop_answers_the_running_request_of_a_proxied_panel() -> anyhow::Result<()> {
    let server = PanelServer::start_proxied("stop-proxied", &AppConfig::default()).await?;
    stop_during_sign_in(server).await
}

/// The graceful timeout of the tests that expect a stop without a wait for it.
const UNUSED_TIMEOUT: Duration = Duration::from_secs(15);

/// The time that a slow client holds back the body of its request after the stop.
const HELD_BODY: Duration = Duration::from_millis(500);

fn prompt_stop_config() -> AppConfig {
    AppConfig {
        shutdown_graceful_timeout: UNUSED_TIMEOUT,
        ..Default::default()
    }
}

/// Stops the server while the proxy still reads the small body of a sign-in, so the request
/// reaches the panel only after the stop began.
async fn stop_before_the_panel_gets_the_request(mut server: PanelServer) -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = serde_json::json!({
        "username": USERNAME,
        "method": "password",
        "password": PASSWORD,
        "insecure": true,
    })
    .to_string();
    let head = format!(
        "POST /api/login HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut client = tokio::net::TcpStream::connect(server.port.socket_addr()).await?;
    client.write_all(head.as_bytes()).await?;
    // The server accepts in order, so an answer to a later client means that it has this one.
    wait_for_panel(&server.port).await?;

    let stopped = std::time::Instant::now();
    server.terminate();
    wait_for_panel_stop(&server.port).await?;
    // A slow client: every part of the server that ends with the stop alone has ended by then.
    tokio::time::sleep(HELD_BODY).await;
    client.write_all(body.as_bytes()).await?;
    let mut answer = String::new();
    let read = client.read_to_string(&mut answer);
    tokio::time::timeout(Duration::from_secs(10), read).await??;
    assert_eq!(answer.lines().next(), Some("HTTP/1.1 200 OK"));
    drop(client);

    server.wait_for_success().await?;
    let took = stopped.elapsed();
    assert!(
        took < UNUSED_TIMEOUT,
        "the stop waited for its timeout: {took:?}"
    );
    Ok(())
}

/// The requirement: a graceful stop and an upgrade answer every request of an accepted
/// connection. The panel must serve until the last client connection of the proxy ends, or such
/// a request gets a 502.
#[tokio::test]
async fn a_stopping_proxy_still_reaches_its_panel() -> anyhow::Result<()> {
    let server = PanelServer::start_proxied("stop-late", &prompt_stop_config()).await?;
    stop_before_the_panel_gets_the_request(server).await
}

/// The same requirement for a panel that also has a listener of its own.
#[tokio::test]
async fn a_stopping_proxy_still_reaches_its_listening_panel() -> anyhow::Result<()> {
    let server = PanelServer::start_proxied_listening("stop-late-l", &prompt_stop_config()).await?;
    stop_before_the_panel_gets_the_request(server).await
}

/// The same requirement when a worker process serves the ports: it reaches the panel only through
/// the listener of the master.
#[tokio::test]
async fn a_stopping_worker_still_reaches_the_panel() -> anyhow::Result<()> {
    let config = AppConfig {
        worker_mode: r3v3rs3_api::app::WorkerMode::Workers,
        ..prompt_stop_config()
    };
    let server = PanelServer::start_proxied_listening("stop-late-w", &config).await?;
    stop_before_the_panel_gets_the_request(server).await
}

/// Stops the server while a client reads the server events, and expects a complete response.
async fn stop_during_event_stream(mut server: PanelServer) -> anyhow::Result<()> {
    let cookie = server.session_cookie().await?;
    let events = reqwest::Client::new()
        .get(localhost_url(&server.port, "/api/events"))
        .header("cookie", cookie)
        .header("connection", "close")
        .send()
        .await?
        .error_for_status()?;
    server.terminate();
    // A stream that the server cut has no last chunk, and reading it fails.
    tokio::time::timeout(Duration::from_secs(10), events.text())
        .await
        .context("the event stream did not end with the stop")??;
    server.wait_for_success().await
}

/// The requirement: an event stream has no end of its own, so the stop ends it. An open browser
/// tab must not hold the server for the whole graceful timeout.
#[tokio::test]
async fn a_stop_ends_the_event_stream_of_the_panel() -> anyhow::Result<()> {
    let server = PanelServer::start("stop-events", &AppConfig::default()).await?;
    stop_during_event_stream(server).await
}

/// The same requirement for a panel that only a proxy of the server serves.
#[tokio::test]
async fn a_stop_ends_the_event_stream_of_a_proxied_panel() -> anyhow::Result<()> {
    let server = PanelServer::start_proxied("stop-proxied-events", &AppConfig::default()).await?;
    stop_during_event_stream(server).await
}

/// The graceful timeout of the tests with a client that never sends its body.
const STALLED_TIMEOUT: Duration = Duration::from_secs(3);

fn stalled_config() -> AppConfig {
    AppConfig {
        shutdown_graceful_timeout: STALLED_TIMEOUT,
        ..Default::default()
    }
}

/// Stops the server while a client holds back the body of its request.
async fn stop_during_stalled_request(mut server: PanelServer) -> anyhow::Result<()> {
    let client = begin_sign_in(&server.port).await?;
    let started = std::time::Instant::now();
    server.terminate();
    server.wait_for_success().await?;
    let took = started.elapsed();
    drop(client);
    assert!(
        took >= STALLED_TIMEOUT,
        "the stop did not wait for the running request: {took:?}"
    );
    assert!(
        took < STALLED_TIMEOUT * 2,
        "the stop waited too long: {took:?}"
    );
    Ok(())
}

/// The requirement: `shutdown_graceful_timeout` is the longest time that a stop waits, also for a
/// hostile client that never sends the body of its panel request.
#[tokio::test]
async fn a_stalled_panel_request_delays_the_stop_for_one_timeout() -> anyhow::Result<()> {
    let server = PanelServer::start("stop-stalled", &stalled_config()).await?;
    stop_during_stalled_request(server).await
}

/// The same requirement for a panel that only a proxy of the server serves.
#[tokio::test]
async fn a_stalled_request_of_a_proxied_panel_delays_the_stop_for_one_timeout() -> anyhow::Result<()>
{
    let server = PanelServer::start_proxied("stop-proxied-stalled", &stalled_config()).await?;
    stop_during_stalled_request(server).await
}

fn new_config_dir() -> anyhow::Result<PathBuf> {
    let unique = hex::encode(rand::random::<[u8; 8]>());
    let dir = std::env::temp_dir().join(format!("r3v3rs3-shutdown-{unique}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// A server with one TCP proxy on `proxy_port`.
fn tcp_proxy_storage(
    config: AppConfig,
    proxy_port: &TestPort,
    upstream: &TestPort,
) -> common::TestStorage {
    common::TestStorage::builder()
        .config(config)
        .ports(vec![port_entry("test", proxy_port.multiaddr_tcp())])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: tcp_proxy_to(upstream),
        }])
        .build()
}

fn tcp_proxy_to(upstream: &TestPort) -> Proxy {
    Proxy {
        ports: vec!["test".parse().unwrap()],
        kind: ProxyKind::Tcp(TcpProxy {
            client_cert: None,
            connect_timeout: r3v3rs3_api::upstream::DEFAULT_CONNECT_TIMEOUT,
            load_balancing: Default::default(),
            health_check: Default::default(),
            circuit_breaker: Default::default(),
            proxy_protocol: None,
            upstream_servers: vec![UpstreamServer::new(upstream.multiaddr_tcp())],
        }),
        ..Default::default()
    }
}
