//! The worker process against a master that this test plays: the test opens a socket pair,
//! hands the descriptors of a listener over and drives the commands.

use crate::common;
use common::{alloc_tcp_port, port_entry};
use r3v3rs3::fdmanifest::ListenerProto;
use r3v3rs3::ipc::{
    Handshake, ListenerMeta, PROTOCOL_VERSION, WorkerCommand, WorkerConfig, WorkerEvent,
    read_frame, write_frame,
};
use r3v3rs3::server::fdpass::send_fds;
use r3v3rs3_api::access_list::AccessListEntry;
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::port::UpstreamServer;
use r3v3rs3_api::proxy::{Proxy, ProxyEntry, ProxyKind, TcpProxy};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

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

pub(crate) fn tcp_proxy_to(upstream: &SocketAddr) -> Proxy {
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
pub(crate) fn spawn_echo_upstream(upstream_addr: SocketAddr) {
    tokio::spawn(async move {
        let upstream = tokio::net::TcpListener::bind(upstream_addr).await.unwrap();
        loop {
            if let Ok((socket, _)) = upstream.accept().await {
                tokio::spawn(echo_upstream(socket));
            }
        }
    });
}

/// Writes the payload and checks that the upstream echoes it back.
pub(crate) async fn expect_echo(
    stream: &mut tokio::net::TcpStream,
    payload: &[u8],
) -> anyhow::Result<()> {
    let mut buf = [0u8; 6];
    stream.write_all(payload).await?;
    stream.read_exact(&mut buf[..payload.len()]).await?;
    assert_eq!(&buf[..payload.len()], payload);
    Ok(())
}

/// The worker configuration with a TCP proxy from the proxy port to the upstream.
fn worker_config(proxy_port: &common::TestPort, upstream_addr: &SocketAddr) -> WorkerConfig {
    WorkerConfig {
        ports: vec![port_entry("test", proxy_port.multiaddr_tcp())],
        proxies: vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: tcp_proxy_to(upstream_addr),
        }],
        access_lists: Vec::<AccessListEntry>::new(),
        certs: Vec::new(),
        app: AppConfig::default(),
        challenges: Default::default(),
        panels: Vec::new(),
    }
}

/// Starts the worker binary with its end of the socket pair as descriptor 3.
fn spawn_worker(
    worker_end: &std::os::unix::net::UnixStream,
    log_dir: &std::path::Path,
) -> anyhow::Result<std::process::Child> {
    let exe = env!("CARGO_BIN_EXE_r3-server");
    let mut command = std::process::Command::new(exe);
    command
        .args([
            "worker",
            "--ipc",
            "3",
            "--config-dir",
            &log_dir.join("config").display().to_string(),
            "--log-dir",
            &log_dir.display().to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());
    let raw_worker_end = worker_end.as_raw_fd();
    // SAFETY: between fork and exec the closure calls only dup2 and fcntl, which are
    // async-signal-safe, and it allocates nothing.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(move || {
            if libc::dup2(raw_worker_end, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(command.spawn()?)
}

/// Sends the handshake, the configuration and the listener descriptors to the worker.
fn send_handshake(
    master: &mut std::os::unix::net::UnixStream,
    listeners: &[std::net::TcpListener],
    config: &WorkerConfig,
) -> anyhow::Result<()> {
    let metas = listeners
        .iter()
        .map(|listener| {
            Ok(ListenerMeta {
                proto: ListenerProto::Tcp,
                addr: listener.local_addr()?,
            })
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    write_frame(
        master,
        &Handshake {
            protocol: PROTOCOL_VERSION,
            listeners: metas,
            quarantined: Vec::new(),
        },
    )?;
    write_frame(master, config)?;
    let fds = listeners.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
    send_fds(master, &fds)?;
    Ok(())
}

/// Checks that the heartbeat of the master gets its answer.
fn expect_pong(master: &mut std::os::unix::net::UnixStream) -> anyhow::Result<()> {
    write_frame(master, &WorkerCommand::Ping)?;
    // The worker announces its configuration over the same channel, so the events
    // that arrive before the answer do not block it.
    loop {
        let frame: WorkerEvent = read_frame(master)?;
        if matches!(frame, WorkerEvent::Pong) {
            return Ok(());
        }
    }
}

/// Checks that the heartbeat and the status request of the master get their answers. The
/// status names the worker process `pid` and counts the one client connection that is open.
fn check_ping_and_status(
    master: &mut std::os::unix::net::UnixStream,
    pid: u32,
) -> anyhow::Result<()> {
    expect_pong(master)?;

    // The status request reports the live state of the worker process.
    write_frame(master, &WorkerCommand::Status)?;
    let WorkerEvent::Status(status) = read_frame(master)? else {
        anyhow::bail!("the worker did not answer the status request");
    };
    assert_eq!(status.pid, pid);
    assert_eq!(status.open_connections, 1);
    Ok(())
}

/// Starts an upstream that answers every connection with `marker`, so a reply shows which
/// upstream served it. The upstream listens when this returns: the blocking calls of the tests hold
/// the runtime up, so a bind in the task could come after the first connection of the proxy.
async fn spawn_marker_upstream(addr: SocketAddr, marker: &'static [u8]) -> anyhow::Result<()> {
    let upstream = tokio::net::TcpListener::bind(addr).await?;
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = upstream.accept().await {
            tokio::spawn(async move { socket.write_all(marker).await });
        }
    });
    Ok(())
}

/// Checks that a new configuration moves the proxy of the worker to a new upstream.
async fn check_new_config(
    master: &mut std::os::unix::net::UnixStream,
    config: &WorkerConfig,
    proxy_addr: SocketAddr,
) -> anyhow::Result<()> {
    // A new configuration replaces the state of the worker.
    let second_port = alloc_tcp_port().await?;
    spawn_marker_upstream(second_port.socket_addr(), b"second").await?;
    let mut new_config = config.clone();
    new_config.proxies[0].proxy = tcp_proxy_to(&second_port.socket_addr());
    send_config(master, new_config)?;

    // The master reports an ACME challenge as ready after the pong, so the worker must use the
    // new configuration by then.
    assert!(
        reaches_second_upstream(&proxy_addr).await?,
        "the worker answered the ping before it used the new configuration"
    );
    Ok(())
}

/// Whether the proxy sends a connection to the upstream that answers "second". The first upstream
/// echoes the payload, so only the new one gives that answer.
async fn reaches_second_upstream(proxy_addr: &SocketAddr) -> anyhow::Result<bool> {
    let mut client = wait_for_proxy(proxy_addr).await?;
    let mut buf = [0u8; 6];
    client.write_all(b"xxxxxx").await?;
    client.read_exact(&mut buf).await?;
    Ok(&buf == b"second")
}

/// Waits until the proxy sends its connections to the upstream that answers "second".
async fn wait_for_second_upstream(proxy_addr: &SocketAddr) -> anyhow::Result<()> {
    common::wait_until(
        || reaches_second_upstream(proxy_addr),
        "the proxy never moved to the new upstream",
    )
    .await
}

/// Binds the listener that the test hands to the worker and returns it with its address.
fn bind_proxy_listener(
    proxy_port: &common::TestPort,
) -> anyhow::Result<(std::net::TcpListener, SocketAddr)> {
    let listener = std::net::TcpListener::bind(proxy_port.socket_addr())?;
    let proxy_addr = listener.local_addr()?;
    Ok((listener, proxy_addr))
}

/// Starts a worker, hands it the listeners with its configuration, and returns the master end
/// of the socket pair and the worker process.
fn start_worker(
    listeners: Vec<std::net::TcpListener>,
    config: &WorkerConfig,
    log_dir: &std::path::Path,
) -> anyhow::Result<(std::os::unix::net::UnixStream, std::process::Child)> {
    let (mut master, worker_end) = std::os::unix::net::UnixStream::pair()?;

    let child = spawn_worker(&worker_end, log_dir)?;
    // The worker holds its own copy now. Without this close a worker that exits leaves the
    // channel open, and the test waits for an answer forever instead of failing.
    drop(worker_end);

    send_handshake(&mut master, &listeners, config)?;
    // The worker announces its configuration after it took the listeners. When the last other
    // descriptor closes before that, macOS resets later connections of the listener.
    let ready: WorkerEvent = read_frame(&mut master)?;
    anyhow::ensure!(
        matches!(ready, WorkerEvent::Event(_)),
        "the worker did not announce its configuration"
    );
    // The kernel keeps the listeners alive through the descriptors of the worker only, so every
    // connection reaches the worker.
    drop(listeners);
    Ok((master, child))
}

/// Checks that the worker answers a connection that waited in the backlog of the listener before
/// the worker started. A worker that opens the port itself never gets that connection.
async fn expect_queued_echo(client: &mut tokio::net::TcpStream) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), expect_echo(client, b"first")).await?
}

/// Checks the heartbeat, the status request and a configuration change of the worker.
async fn check_commands(
    master: &mut std::os::unix::net::UnixStream,
    config: &WorkerConfig,
    proxy_addr: SocketAddr,
    pid: u32,
) -> anyhow::Result<()> {
    check_ping_and_status(master, pid)?;
    check_new_config(master, config, proxy_addr).await
}

/// Sends the shutdown command and checks that the worker exits successfully.
async fn stop_worker(
    mut master: std::os::unix::net::UnixStream,
    mut child: std::process::Child,
) -> anyhow::Result<()> {
    write_frame(&mut master, &WorkerCommand::Shutdown)?;
    drop(master);
    let status = tokio::task::spawn_blocking(move || child.wait()).await??;
    assert!(status.success(), "{status}");
    Ok(())
}

#[tokio::test]
async fn a_worker_serves_the_listeners_of_the_master() -> anyhow::Result<()> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    let (listener, proxy_addr) = bind_proxy_listener(&proxy_port)?;
    spawn_echo_upstream(upstream_port.socket_addr());

    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-worker-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;

    let config = worker_config(&proxy_port, &upstream_port.socket_addr());
    // The first connection stays open until the worker stops.
    let mut client = tokio::net::TcpStream::connect(proxy_addr).await?;
    let (mut master, child) = start_worker(vec![listener], &config, &log_dir)?;
    expect_queued_echo(&mut client).await?;

    check_commands(&mut master, &config, proxy_addr, child.id()).await?;
    stop_worker(master, child).await?;
    drop(client);

    std::fs::remove_dir_all(&log_dir).ok();
    Ok(())
}

/// Connects to the proxy until the worker listens.
async fn wait_for_proxy(addr: &SocketAddr) -> anyhow::Result<tokio::net::TcpStream> {
    for _ in 0..50 {
        if let Ok(client) = tokio::net::TcpStream::connect(addr).await {
            return Ok(client);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the worker does not listen on {addr}")
}

/// Reads the event stream for up to 100 periods of 100 ms and reports whether the configuration
/// event of the worker arrived.
async fn saw_worker_event(
    bus: &mut tokio::sync::broadcast::Receiver<r3v3rs3_api::event::ServerEvent>,
) -> bool {
    for _ in 0..100 {
        let event = tokio::time::timeout(Duration::from_millis(100), bus.recv()).await;
        if let Ok(Ok(r3v3rs3_api::event::ServerEvent::AppConfigUpdated { .. })) = event {
            return true;
        }
    }
    false
}

/// A real master in the workers mode: its worker serves the proxies.
pub(crate) struct Supervised {
    pub(crate) channels: r3v3rs3::server::ServerChannels,
    pub(crate) proxy_port: common::TestPort,
    server_task: tokio::task::JoinHandle<anyhow::Result<()>>,
    supervisor_task: tokio::task::JoinHandle<anyhow::Result<()>>,
    log_dir: std::path::PathBuf,
}

impl Supervised {
    /// The URL of an HTTP proxy. The worker listens on the IPv4 loopback only, so the URL names
    /// that address and not `localhost`.
    pub(crate) fn url(&self) -> anyhow::Result<url::Url> {
        Ok(format!("http://{}/", self.proxy_port.socket_addr()).parse()?)
    }

    pub(crate) async fn stop(self) -> anyhow::Result<()> {
        self.channels.shutdown();
        self.supervisor_task.await??;
        self.server_task.await??;
        std::fs::remove_dir_all(&self.log_dir)?;
        Ok(())
    }
}

/// Starts a master whose worker serves a TCP proxy to an echo upstream.
pub(crate) async fn start_supervised(name: &str) -> anyhow::Result<Supervised> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    spawn_echo_upstream(upstream_port.socket_addr());
    let storage = common::TestStorage::builder()
        .ports(vec![port_entry("test", proxy_port.multiaddr_tcp())])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: tcp_proxy_to(&upstream_port.socket_addr()),
        }])
        .build();
    supervise(name, proxy_port, storage).await
}

/// Starts a master whose worker serves an HTTP proxy with the rules of `rules`. The clients name
/// their address, see [`http_proxy_with`].
pub(crate) async fn start_http_supervised(
    name: &str,
    storage: common::TestStorageBuilder,
    rules: r3v3rs3_api::proxy::HttpProxy,
) -> anyhow::Result<Supervised> {
    let proxy_port = alloc_tcp_port().await?;
    let proxy = http_proxy_with(rules).await?;
    let storage = storage
        .ports(vec![common::http_port_entry("test", &proxy_port)])
        .proxies(vec![common::http_proxy_entry("test2", "test", proxy)])
        .build();
    supervise(name, proxy_port, storage).await
}

/// Starts a master with its supervisor and waits until the worker serves the port.
pub(crate) async fn supervise(
    name: &str,
    proxy_port: common::TestPort,
    storage: common::TestStorage,
) -> anyhow::Result<Supervised> {
    supervise_logging(name, proxy_port, storage, Default::default()).await
}

/// Like [`supervise`], with the log settings of the master.
async fn supervise_logging(
    name: &str,
    proxy_port: common::TestPort,
    storage: common::TestStorage,
    logging: r3v3rs3::args::LogArgs,
) -> anyhow::Result<Supervised> {
    use r3v3rs3::server::Server;
    use r3v3rs3::server::supervisor::WorkerProgram;

    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let app_info = r3v3rs3::config::new_appinfo(&log_dir, &log_dir);
    let (server, channels) =
        Server::new_shared(app_info.clone(), std::sync::Arc::new(storage)).await;
    let server_task = tokio::spawn(server.start());

    let supervisor = r3v3rs3::server::supervisor::run(
        channels.event.clone(),
        channels.command.clone(),
        WorkerProgram {
            exe: env!("CARGO_BIN_EXE_r3-server").into(),
            app_info,
            logging,
        },
    );
    // The runtime state of the worker flows into the event stream of the master: the worker
    // announces its configuration over the IPC channel once it serves.
    let mut bus = channels.event.subscribe();
    let supervisor_task = tokio::spawn(supervisor);
    assert!(
        saw_worker_event(&mut bus).await,
        "the event of the worker did not reach the master"
    );
    Ok(Supervised {
        channels,
        proxy_port,
        server_task,
        supervisor_task,
        log_dir,
    })
}

/// The supervisor hands the listeners of a real master to a worker, and the master stops
/// accepting while the worker serves the port.
#[tokio::test]
async fn the_supervisor_serves_the_ports_through_a_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("supervisor").await?;
    let proxy_addr = master.proxy_port.socket_addr();
    check_worker_serves(&mut master.channels, &proxy_addr).await?;
    master.stop().await
}

/// A proxy that sends the connections of the port to a new upstream, which answers "second".
async fn second_proxy(port_id: r3v3rs3_api::id::ShortId) -> anyhow::Result<Proxy> {
    let upstream_port = alloc_tcp_port().await?;
    spawn_marker_upstream(upstream_port.socket_addr(), b"second").await?;
    Ok(Proxy {
        ports: vec![port_id],
        ..tcp_proxy_to(&upstream_port.socket_addr())
    })
}

/// Changes the upstream of the proxy of the master and waits until the worker uses it.
async fn move_to_second_upstream(master: &mut Supervised) -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::proxies::UpdateProxy;

    let entry = ProxyEntry {
        id: "test2".parse()?,
        source: None,
        status: None,
        proxy: second_proxy("test".parse()?).await?,
    };
    common::call(&mut master.channels, UpdateProxy { entry }).await??;
    wait_for_second_upstream(&master.proxy_port.socket_addr()).await
}

/// The admin changes a proxy while the worker serves it. A reverse proxy sends the connections
/// that come after the change to the new upstream, also when another process serves the port.
#[tokio::test]
async fn a_proxy_change_of_the_master_reaches_the_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("wproxy").await?;
    move_to_second_upstream(&mut master).await?;
    master.stop().await
}

/// A crash of the worker must not bring back an old configuration: the next worker serves what
/// the admin saved last.
#[tokio::test]
async fn a_restarted_worker_serves_the_last_configuration() -> anyhow::Result<()> {
    let mut master = start_supervised("wrestart").await?;
    move_to_second_upstream(&mut master).await?;
    let pid = worker_pid(&mut master.channels).await?;
    signal_worker(pid, libc::SIGKILL)?;

    // The connection waits in the backlog of the listener until the next worker accepts it.
    let mut client = tokio::net::TcpStream::connect(master.proxy_port.socket_addr()).await?;
    client.write_all(b"xxxxxx").await?;
    let mut buf = [0u8; 6];
    tokio::time::timeout(Duration::from_secs(40), client.read_exact(&mut buf)).await??;
    assert_eq!(&buf, b"second");
    master.stop().await
}

/// Checks that the port answers, and that it answers through the worker only.
async fn check_worker_serves(
    channels: &mut r3v3rs3::server::ServerChannels,
    proxy_addr: &SocketAddr,
) -> anyhow::Result<()> {
    let mut client = wait_for_proxy(proxy_addr).await?;
    expect_echo(&mut client, b"hello").await?;
    let pid = worker_pid(channels).await?;
    check_only_the_worker_accepts(pid, proxy_addr).await
}

/// Reads the pid of the worker from the status that the master reports, for up to 10 seconds.
/// The supervisor asks the worker for its status at the start.
pub(crate) async fn worker_pid(
    channels: &mut r3v3rs3::server::ServerChannels,
) -> anyhow::Result<u32> {
    use r3v3rs3::server::rpc::workers::GetWorkers;
    for _ in 0..100 {
        let report = common::call(channels, GetWorkers).await??;
        if let Some(status) = report.workers.first().and_then(|w| w.status.as_ref()) {
            anyhow::ensure!(status.pid != std::process::id(), "the master is the worker");
            return Ok(status.pid);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the master reports no worker status")
}

pub(crate) fn signal_worker(pid: u32, signal: i32) -> anyhow::Result<()> {
    // SAFETY: kill sends a signal to the worker process and touches no memory.
    let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
    anyhow::ensure!(
        result == 0,
        "kill failed: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// Freezes the worker: a client gets no answer while it is stopped, because the master no
/// longer accepts on the port, and the answer comes once the worker runs again.
pub(crate) async fn check_only_the_worker_accepts(
    pid: u32,
    addr: &SocketAddr,
) -> anyhow::Result<()> {
    signal_worker(pid, libc::SIGSTOP)?;
    let frozen = ask_while_frozen(addr).await;
    signal_worker(pid, libc::SIGCONT)?;
    let (mut client, answer) = frozen?;
    anyhow::ensure!(
        answer.is_none(),
        "a client got an answer while the worker was stopped"
    );
    let mut buf = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut buf)).await??;
    anyhow::ensure!(&buf == b"while", "{buf:?}");
    Ok(())
}

/// Connects, writes and waits one second for the echo. The kernel completes the handshake
/// into the backlog of the listener, so the connection opens while no process accepts.
async fn ask_while_frozen(
    addr: &SocketAddr,
) -> anyhow::Result<(tokio::net::TcpStream, Option<usize>)> {
    let mut client = tokio::net::TcpStream::connect(addr).await?;
    client.write_all(b"while").await?;
    let mut buf = [0u8; 5];
    let answer = tokio::time::timeout(Duration::from_secs(1), client.read(&mut buf))
        .await
        .ok()
        .transpose()?;
    Ok((client, answer))
}

/// A one minute quarantine of the address.
fn quarantine_entry(ip: std::net::IpAddr) -> r3v3rs3_api::quarantine::QuarantinedIpEntry {
    r3v3rs3_api::quarantine::QuarantinedIpEntry {
        ip,
        reason: "manual".into(),
        violations: 1,
        banned_at: 0,
        banned_until: 0,
        remaining_seconds: 60,
    }
}

/// A master server without ports whose worker commands go to the returned channel, as they go to
/// its worker in the workers mode.
async fn master_with_link() -> anyhow::Result<(
    r3v3rs3::server::ServerChannels,
    tokio::sync::mpsc::Receiver<WorkerCommand>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)> {
    let storage = common::TestStorage::builder().build();
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wquarantine-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let app_info = r3v3rs3::config::new_appinfo(&log_dir, &log_dir);
    let (server, channels) =
        r3v3rs3::server::Server::new_shared(app_info, std::sync::Arc::new(storage)).await;
    let server_task = tokio::spawn(server.start());
    let (sender, link) = tokio::sync::mpsc::channel(4);
    channels
        .command
        .send(r3v3rs3::command::ServerCommand::SetWorkerLink { sender })
        .await?;
    Ok((channels, link, server_task))
}

/// In the workers mode the worker serves the ports, so a quarantine change of the master goes
/// to the worker.
#[tokio::test]
async fn the_quarantine_changes_of_the_master_go_to_the_worker() -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::quarantine::{QuarantineIp, UnquarantineIp};

    let (mut channels, mut link, server_task) = master_with_link().await?;
    let ip: std::net::IpAddr = "203.0.113.80".parse()?;
    let quarantine = QuarantineIp {
        ip,
        reason: "manual".into(),
        duration_seconds: 60,
    };
    common::call(&mut channels, quarantine).await??;
    assert!(matches!(link.recv().await, Some(WorkerCommand::Quarantine(entry)) if entry.ip == ip));
    common::call(&mut channels, UnquarantineIp { ip }).await??;
    assert_eq!(link.recv().await, Some(WorkerCommand::Unquarantine(ip)));
    channels.shutdown();
    server_task.await?
}

/// A quarantine of the worker shows in the list of the master.
#[tokio::test]
async fn a_quarantine_of_the_worker_shows_in_the_master() -> anyhow::Result<()> {
    use r3v3rs3::command::ServerCommand;
    use r3v3rs3::ipc::QuarantineChange;
    use r3v3rs3::server::rpc::quarantine::GetQuarantinedList;

    let (mut channels, _link, server_task) = master_with_link().await?;
    let worker_ban = quarantine_entry("203.0.113.81".parse()?);
    let change = QuarantineChange::Add(Box::new(worker_ban.clone()));
    channels
        .command
        .send(ServerCommand::ApplyQuarantine {
            change,
            notify: true,
        })
        .await?;
    let list = common::call(&mut channels, GetQuarantinedList).await??;
    let ips = list.iter().map(|entry| entry.ip).collect::<Vec<_>>();
    assert_eq!(ips, [worker_ban.ip]);
    channels.shutdown();
    server_task.await?
}

/// The admin denies a client in an access list while the worker serves the proxy. The rule must
/// hold where the clients connect, or a denied client keeps its access (OWASP A01).
#[tokio::test]
async fn an_access_list_change_of_the_master_reaches_the_worker() -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::access_lists::UpdateAccessList;

    let mut entry = AccessListEntry {
        id: "office".parse()?,
        list: r3v3rs3_api::access_list::AccessList {
            name: "Office".into(),
            ip_filter: Default::default(),
            auth: Default::default(),
        },
    };
    let storage = common::TestStorage::builder().access_lists(vec![entry.clone()]);
    let rules = r3v3rs3_api::proxy::HttpProxy {
        access_list: Some(entry.id),
        ..Default::default()
    };
    let mut master = start_http_supervised("wlist", storage, rules).await?;
    let url = master.url()?;
    assert!(served(&url, "203.0.113.84").await, "the client was refused");

    entry.list.ip_filter.deny = vec!["203.0.113.84/32".parse()?];
    common::call(&mut master.channels, UpdateAccessList { entry }).await??;
    let refused = || async { Ok(!served(&url, "203.0.113.84").await) };
    common::wait_until(refused, "the worker still serves the denied client").await?;
    assert!(
        served(&url, "198.51.100.85").await,
        "another client was refused"
    );
    master.stop().await
}

/// Requirement: a crash of the worker lifts no quarantine, or an attacker who crashes the worker
/// gets in again. The client connects right after the crash, so it is among the first connections
/// of the next worker.
#[tokio::test]
async fn a_restarted_worker_still_refuses_a_quarantined_client() -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::quarantine::GetQuarantinedList;

    let storage = common::TestStorage::builder();
    let mut master = start_http_supervised("wqrestart", storage, Default::default()).await?;
    let url = master.url()?;
    quarantine_client(&mut master.channels, &url, "203.0.113.86").await?;
    crash_worker(&mut master.channels).await?;
    assert!(
        !served(&url, "203.0.113.86").await,
        "the next worker served the quarantined client"
    );
    assert!(
        served(&url, "198.51.100.87").await,
        "another client was refused"
    );
    assert!(
        !served(&url, "203.0.113.86").await,
        "the next worker served the quarantined client later"
    );
    let listed = common::call(&mut master.channels, GetQuarantinedList).await??;
    let listed = listed.iter().map(|entry| entry.ip.to_string());
    assert_eq!(listed.collect::<Vec<_>>(), ["203.0.113.86"]);
    master.stop().await
}

/// Quarantines the client `ip` as the admin and waits until the worker refuses it.
async fn quarantine_client(
    channels: &mut r3v3rs3::server::ServerChannels,
    url: &url::Url,
    ip: &str,
) -> anyhow::Result<()> {
    let quarantine = r3v3rs3::server::rpc::quarantine::QuarantineIp {
        ip: ip.parse()?,
        reason: "manual".into(),
        duration_seconds: 600,
    };
    common::call(channels, quarantine).await??;
    let refused = || async { Ok(!served(url, ip).await) };
    common::wait_until(refused, "the worker serves the quarantined client").await
}

/// Kills the worker and waits until its process is gone.
async fn crash_worker(channels: &mut r3v3rs3::server::ServerChannels) -> anyhow::Result<()> {
    let pid = worker_pid(channels).await?;
    signal_worker(pid, libc::SIGKILL)?;
    let ended = || async { Ok(signal_worker(pid, 0).is_err()) };
    common::wait_until(ended, "the worker did not end").await
}

/// An HTTP proxy with the rules of `rules` to an upstream that answers every request. It trusts
/// `X-Forwarded-For` from 127.0.0.1, so a test on loopback can act as any client address.
pub(crate) async fn http_proxy_with(
    rules: r3v3rs3_api::proxy::HttpProxy,
) -> anyhow::Result<r3v3rs3_api::proxy::HttpProxy> {
    let upstream =
        common::serve_http_upstream(axum::Router::new().fallback(|| async { "ok" })).await?;
    Ok(r3v3rs3_api::proxy::HttpProxy {
        routes: vec![common::http_route("/", upstream.as_str(), None)],
        client_ip: r3v3rs3_api::client_ip::ClientIpConfig {
            trust_cdn: false,
            trusted_proxies: vec!["127.0.0.0/8".parse()?],
        },
        upgrade_insecure: false,
        ..rules
    })
}

/// The worker configuration with an HTTP proxy whose clients name their address.
async fn http_worker_config(proxy_port: &common::TestPort) -> anyhow::Result<WorkerConfig> {
    let proxy = http_proxy_with(Default::default()).await?;
    Ok(WorkerConfig {
        ports: vec![common::http_port_entry("test", proxy_port)],
        proxies: vec![common::http_proxy_entry("test2", "test", proxy)],
        ..worker_config(proxy_port, &proxy_port.socket_addr())
    })
}

/// Starts a worker with an HTTP proxy whose clients name their address. Returns the master end
/// of its channel, the worker process and the URL of the proxy.
async fn start_http_worker(
    log_dir: &std::path::Path,
) -> anyhow::Result<(
    std::os::unix::net::UnixStream,
    std::process::Child,
    url::Url,
)> {
    let proxy_port = alloc_tcp_port().await?;
    let config = http_worker_config(&proxy_port).await?;
    let (listener, proxy_addr) = bind_proxy_listener(&proxy_port)?;
    std::fs::create_dir_all(log_dir)?;
    let (master, child) = start_worker(vec![listener], &config, log_dir)?;
    // The worker listens on the IPv4 loopback only, so the URL names that address and not
    // `localhost`, which can resolve to `::1` first.
    Ok((master, child, format!("http://{proxy_addr}/").parse()?))
}

/// The configuration with one HTTP-01 challenge, whose key authorization is `<token>.key`.
fn with_challenge(config: &WorkerConfig, token: &str) -> WorkerConfig {
    WorkerConfig {
        challenges: r3v3rs3::certs::challenges::ServedChallenges {
            http: [(token.to_string(), format!("{token}.key"))].into(),
            tls_alpn: Vec::new(),
        },
        ..config.clone()
    }
}

/// The body that an ACME server gets when it validates the HTTP-01 challenge of `token`.
async fn challenge_answer(proxy_addr: &SocketAddr, token: &str) -> anyhow::Result<String> {
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    let url = format!("http://{proxy_addr}/.well-known/acme-challenge/{token}");
    let resp = reqwest::Client::new().get(url).send().await?;
    Ok(resp.error_for_status()?.text().await?)
}

/// RFC 8555 section 8.3: the server answers the request for a token with its key authorization.
/// The worker takes the challenges with its first configuration and with a later one. The request
/// for a token without a challenge goes to the upstream, which answers "ok".
#[tokio::test]
async fn a_worker_answers_the_http_01_challenges_of_the_master() -> anyhow::Result<()> {
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wacme-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let proxy_port = alloc_tcp_port().await?;
    let config = http_worker_config(&proxy_port).await?;
    let (listener, addr) = bind_proxy_listener(&proxy_port)?;
    let first = with_challenge(&config, "first");
    let (mut master, child) = start_worker(vec![listener], &first, &log_dir)?;
    check_only_challenge(&addr, "first", "second").await?;
    check_new_challenge(&mut master, &config, &addr).await?;

    stop_worker(master, child).await?;
    std::fs::remove_dir_all(&log_dir)?;
    Ok(())
}

/// Starts a worker with the challenge "first" and hands it a listener for the challenge address,
/// which no port uses. Returns the master end of its channel, the worker process and the address.
async fn start_challenge_worker(
    log_dir: &std::path::Path,
) -> anyhow::Result<(
    std::os::unix::net::UnixStream,
    std::process::Child,
    SocketAddr,
)> {
    std::fs::create_dir_all(log_dir)?;
    let proxy_port = alloc_tcp_port().await?;
    let (listener, _) = bind_proxy_listener(&proxy_port)?;
    let (challenge_listener, addr) = bind_proxy_listener(&alloc_tcp_port().await?)?;
    let mut config = with_challenge(&http_worker_config(&proxy_port).await?, "first");
    config.app.http_challenge_addr = addr;
    let (master, child) = start_worker(vec![listener, challenge_listener], &config, log_dir)?;
    Ok((master, child, addr))
}

/// RFC 8555 section 8.3: the ACME server reads the key authorization from the challenge address,
/// also when no port of the server uses it. The master opens that address for the challenge, and
/// the worker answers there too, because the master accepts no connections.
#[tokio::test]
async fn a_worker_answers_a_challenge_on_an_address_without_a_port() -> anyhow::Result<()> {
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wreserved-{}", std::process::id()));
    let (master, child, addr) = start_challenge_worker(&log_dir).await?;
    assert_eq!(challenge_answer(&addr, "first").await?, "first.key");
    stop_worker(master, child).await?;
    std::fs::remove_dir_all(&log_dir)?;
    Ok(())
}

/// The master owns the sockets and reports their state, so a port whose socket it does not hand
/// over stays closed. A worker that opens the port itself serves what the master shows as failed.
#[tokio::test]
async fn a_worker_opens_no_port_by_itself() -> anyhow::Result<()> {
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wclosed-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let proxy_port = alloc_tcp_port().await?;
    let other_port = alloc_tcp_port().await?;
    let (listener, proxy_addr) = bind_proxy_listener(&proxy_port)?;
    let mut config = worker_config(&proxy_port, &proxy_addr);
    let other = port_entry("other", other_port.multiaddr_tcp());
    config.ports.push(other);
    let (master, child) = start_worker(vec![listener], &config, &log_dir)?;
    let refused = crate::worker_ports_test::refuses(&other_port.socket_addr()).await;
    stop_worker(master, child).await?;
    std::fs::remove_dir_all(&log_dir)?;
    assert!(refused, "the worker opened a port by itself");
    Ok(())
}

/// Checks that a new configuration replaces the challenge "first" of the worker by "second".
async fn check_new_challenge(
    master: &mut std::os::unix::net::UnixStream,
    config: &WorkerConfig,
    addr: &SocketAddr,
) -> anyhow::Result<()> {
    send_config(master, with_challenge(config, "second"))?;
    check_only_challenge(addr, "second", "first").await
}

/// Sends a new configuration and waits until the worker reports that it uses it.
fn send_config(
    master: &mut std::os::unix::net::UnixStream,
    config: WorkerConfig,
) -> anyhow::Result<()> {
    write_frame(master, &WorkerCommand::Config(Box::new(config)))?;
    expect_pong(master)
}

/// The worker answers the challenge of `served`, and the request for `unknown` reaches the
/// upstream.
async fn check_only_challenge(
    addr: &SocketAddr,
    served: &str,
    unknown: &str,
) -> anyhow::Result<()> {
    assert_eq!(
        challenge_answer(addr, served).await?,
        format!("{served}.key")
    );
    assert_eq!(challenge_answer(addr, unknown).await?, "ok");
    Ok(())
}

/// Whether a request as the client `ip` gets an answer through the worker.
pub(crate) async fn served(url: &url::Url, ip: &str) -> bool {
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    let request = reqwest::Client::new()
        .get(url.clone())
        .header("x-forwarded-for", ip)
        .send()
        .await;
    request.is_ok_and(|resp| resp.status().is_success())
}

/// The worker applies the quarantine commands of the master: a quarantined client is refused,
/// another client is still served, and the client is served again after the unquarantine.
#[tokio::test]
async fn a_worker_takes_the_quarantine_commands_of_the_master() -> anyhow::Result<()> {
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wqcmd-{}", std::process::id()));
    let (mut master, child, url) = start_http_worker(&log_dir).await?;
    wait_for_proxy(&url.socket_addrs(|| None)?[0]).await?;
    check_quarantine_refuses(&mut master, &url).await?;
    check_unquarantine_serves(&mut master, &url).await?;
    stop_worker(master, child).await?;
    std::fs::remove_dir_all(&log_dir).ok();
    Ok(())
}

/// After a quarantine command the worker refuses the client and still serves another one.
async fn check_quarantine_refuses(
    master: &mut std::os::unix::net::UnixStream,
    url: &url::Url,
) -> anyhow::Result<()> {
    let entry = quarantine_entry("203.0.113.82".parse()?);
    write_frame(master, &WorkerCommand::Quarantine(Box::new(entry)))?;
    // The worker answers the commands in order, so the pong follows the applied quarantine.
    expect_pong(master)?;
    assert!(
        !served(url, "203.0.113.82").await,
        "a quarantined client was served"
    );
    assert!(
        served(url, "198.51.100.83").await,
        "another client was refused"
    );
    Ok(())
}

/// After an unquarantine command the worker serves the client again.
async fn check_unquarantine_serves(
    master: &mut std::os::unix::net::UnixStream,
    url: &url::Url,
) -> anyhow::Result<()> {
    write_frame(
        master,
        &WorkerCommand::Unquarantine("203.0.113.82".parse()?),
    )?;
    expect_pong(master)?;
    assert!(
        served(url, "203.0.113.82").await,
        "the unquarantined client was refused"
    );
    Ok(())
}

/// Whether a file of the directory whose name starts with `prefix` holds the text.
fn log_file_holds(dir: &std::path::Path, prefix: &str, text: &str) -> anyhow::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(prefix)
            && std::fs::read_to_string(entry.path())?.contains(text)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Waits up to 10 seconds until the log file holds the text, because the worker writes its files
/// from a thread of its own.
async fn wait_for_log(dir: &std::path::Path, prefix: &str, text: &str) -> anyhow::Result<()> {
    for _ in 0..100 {
        if log_file_holds(dir, prefix, text)? {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("no {prefix} file holds {text:?}")
}

/// Requirement: the log settings of the server hold for every process of it. The worker serves the
/// port, so its access log goes into the file of `--access-log` in the format of `--log-format`,
/// and what it logs about the port is on the log page, which reads `log.db`. The master of this
/// test runs inside the test, so only the worker writes to this log directory.
#[tokio::test]
async fn a_worker_writes_to_the_logs_of_the_master() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let proxy = http_proxy_with(Default::default()).await?;
    let storage = common::TestStorage::builder()
        .ports(vec![common::http_port_entry("test", &proxy_port)])
        .proxies(vec![common::http_proxy_entry("test2", "test", proxy)])
        .build();
    let logging = r3v3rs3::args::LogArgs {
        log: Some("server.log".into()),
        access_log: Some("requests.log".into()),
        log_format: r3v3rs3::log::LogFormat::Json,
        ..Default::default()
    };
    let master = supervise_logging("wlogs", proxy_port, storage, logging).await?;
    let url = master.url()?.join("/seen-by-the-worker")?;
    assert!(served(&url, "198.51.100.84").await, "the worker is down");

    let checked = check_worker_logs(&master.log_dir).await;
    master.stop().await?;
    checked
}

async fn check_worker_logs(log_dir: &std::path::Path) -> anyhow::Result<()> {
    wait_for_log(log_dir, "server.log.", "the worker starts").await?;
    wait_for_log(log_dir, "requests.log.", "/seen-by-the-worker").await?;
    // Every line of the JSON format is one JSON object.
    assert!(log_file_holds(log_dir, "requests.log.", "{\"timestamp\"")?);
    let reader = r3v3rs3::admin::logs::LogReader::new(&log_dir.join("log.db")).await?;
    let rows = reader.fetch_system_log("test", None, None, None).await?;
    assert!(!rows.is_empty(), "the log page shows nothing of the worker");
    Ok(())
}

/// The requests of the proxy that the metrics of the master count, and its durations.
fn counted(proxy: &str) -> (u64, u64) {
    let requests = r3v3rs3::stats::snapshot_http_requests();
    let durations = r3v3rs3::stats::snapshot_labeled_latency_histograms();
    (
        requests
            .iter()
            .filter(|(id, _, _)| id == proxy)
            .map(|(_, _, count)| count)
            .sum(),
        durations
            .iter()
            .filter(|(id, _, _)| id == proxy)
            .map(|(_, _, (_, _, _, count))| count)
            .sum(),
    )
}

/// Waits until the metrics of the master count the requests of the proxy. The worker reports its
/// counters every 15 seconds.
async fn wait_for_count(proxy: &str, requests: u64) -> anyhow::Result<()> {
    for _ in 0..400 {
        if counted(proxy) == (requests, requests) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the master counts {:?} requests", counted(proxy))
}

/// Requirement: the metrics show the traffic that the server serves, also when a worker process
/// serves it, and a counter does not go back when the worker restarts.
#[tokio::test]
async fn the_metrics_of_the_master_count_the_requests_of_the_worker() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let proxy = http_proxy_with(Default::default()).await?;
    let storage = common::TestStorage::builder()
        .ports(vec![common::http_port_entry("test", &proxy_port)])
        .proxies(vec![common::http_proxy_entry("wstats", "test", proxy)])
        .build();
    let mut master = supervise("wstats", proxy_port, storage).await?;
    let checked = check_worker_counters(&mut master).await;
    master.stop().await?;
    checked
}

async fn check_worker_counters(master: &mut Supervised) -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::workers::GetWorkers;

    let url = master.url()?;
    for _ in 0..3 {
        assert!(served(&url, "198.51.100.85").await, "the worker is down");
    }
    wait_for_count("wstats", 3).await?;
    let report = common::call(&mut master.channels, GetWorkers).await??;
    let status = report.workers[0].status.as_ref().unwrap();
    assert_eq!(status.counters["r3v3rs3_http_requests_total"], 3);

    let pid = worker_pid(&mut master.channels).await?;
    signal_worker(pid, libc::SIGKILL)?;
    assert!(
        served(&url, "198.51.100.85").await,
        "no worker came after the first"
    );
    wait_for_count("wstats", 4).await
}

/// The admin status holds what the supervisor reports: the live state of a worker and, after
/// a missed heartbeat answer, the same worker as unreachable.
#[tokio::test]
async fn the_admin_status_reports_the_workers_of_the_master() -> anyhow::Result<()> {
    use r3v3rs3::command::ServerCommand;
    use r3v3rs3::ipc::WorkerStatus;
    use r3v3rs3::server::Server;
    use r3v3rs3::server::rpc::workers::GetWorkers;
    use r3v3rs3_api::app::WorkerMode;

    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-wstatus-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let storage = common::TestStorage::builder().build();
    let app_info = r3v3rs3::config::new_appinfo(&log_dir, &log_dir);
    let (server, mut channels) = Server::new_shared(app_info, std::sync::Arc::new(storage)).await;
    let server_task = tokio::spawn(server.start());

    let pid = 4242;
    channels
        .command
        .send(ServerCommand::SetWorkerStatus {
            pid,
            status: Some(WorkerStatus {
                pid,
                uptime_secs: 5,
                open_connections: 3,
                counters: Default::default(),
            }),
        })
        .await?;
    let report = common::call(&mut channels, GetWorkers).await??;
    assert_eq!(report.mode, WorkerMode::Off);
    assert_eq!(report.workers.len(), 1);
    assert_eq!(report.workers[0].id, "4242");
    assert_eq!(
        report.workers[0].status.as_ref().unwrap().open_connections,
        3
    );

    // A heartbeat with no answer keeps the worker listed with no status.
    channels
        .command
        .send(ServerCommand::SetWorkerStatus { pid, status: None })
        .await?;
    let report = common::call(&mut channels, GetWorkers).await??;
    assert_eq!(report.workers.len(), 1);
    assert!(report.workers[0].status.is_none());

    channels.shutdown();
    server_task.await??;
    std::fs::remove_dir_all(&log_dir).ok();
    Ok(())
}
