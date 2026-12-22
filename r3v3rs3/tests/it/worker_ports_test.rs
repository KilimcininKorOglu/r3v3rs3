//! The ports of a master in the workers mode. The worker serves every port, also one that the admin
//! adds, changes or deletes while both processes run, and the master never answers a client.

use crate::common;
use crate::worker_test::{
    Supervised, check_only_the_worker_accepts, expect_echo, signal_worker, spawn_echo_upstream,
    start_supervised, supervise, tcp_proxy_to, worker_pid,
};
use common::{
    TestPort, TestStorage, alloc_tcp_port, alloc_udp_port, http_route,
    pki::{Pki, tls_port},
    port_entry,
    quic::{h3_get, quic_endpoint},
};
use h3_quinn::quinn;
use r3v3rs3::server::ServerChannels;
use r3v3rs3::server::rpc::ports::{AddPort, DeletePort, GetPort, GetPortList, GetPortStatus};
use r3v3rs3::server::rpc::{ports::UpdatePort, proxies::AddProxy};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::port::{Port, SocketState, UpstreamServer};
use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyKind, UdpProxy};
use r3v3rs3_api::tls::ClientAuthMode;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

/// Adds the port to the master and returns its id.
async fn add_port(master: &mut Supervised, entry: Port) -> anyhow::Result<ShortId> {
    let listen = entry.listen.clone();
    common::call(&mut master.channels, AddPort { entry }).await??;
    let ports = common::call(&mut master.channels, GetPortList).await??;
    let port = ports.iter().find(|entry| entry.port.listen == listen);
    Ok(port.expect("the new port is in the list").id)
}

/// Adds a proxy for the port to the master.
async fn add_proxy(master: &mut Supervised, port: ShortId, kind: ProxyKind) -> anyhow::Result<()> {
    let entry = Proxy {
        ports: vec![port],
        kind,
        ..Default::default()
    };
    let owner = None;
    common::call(&mut master.channels, AddProxy { entry, owner }).await??;
    Ok(())
}

/// Adds a TCP port with a proxy to an echo upstream and waits until a client gets its echo.
async fn add_echo_port(master: &mut Supervised) -> anyhow::Result<(ShortId, SocketAddr)> {
    let port = alloc_tcp_port().await?;
    let id = add_port(master, port_entry("new", port.multiaddr_tcp()).port).await?;
    let echo_port = alloc_tcp_port().await?;
    spawn_echo_upstream(echo_port.socket_addr());
    add_proxy(master, id, tcp_proxy_to(&echo_port.socket_addr()).kind).await?;
    let addr = port.socket_addr();
    wait_for_echo(&addr).await?;
    Ok((id, addr))
}

async fn wait_for_echo(addr: &SocketAddr) -> anyhow::Result<()> {
    let served = || async { Ok(echoes(addr).await.is_ok()) };
    common::wait_until(served, "nothing serves the port").await
}

async fn echoes(addr: &SocketAddr) -> anyhow::Result<()> {
    let mut client = TcpStream::connect(addr).await?;
    timeout(Duration::from_secs(2), expect_echo(&mut client, b"hello")).await?
}

/// Whether the kernel refuses a connection to the address (RFC 9293 section 3.5.2: a connection
/// that does not exist gets a reset).
pub(crate) async fn refuses(addr: &SocketAddr) -> bool {
    let connected = TcpStream::connect(addr).await;
    connected.is_err_and(|err| err.kind() == std::io::ErrorKind::ConnectionRefused)
}

/// The admin adds a port while the worker serves the others. The worker serves the new port too,
/// because the master does not accept connections in the workers mode.
#[tokio::test]
async fn a_new_port_of_the_master_is_served_by_the_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("wport").await?;
    let (_, addr) = add_echo_port(&mut master).await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_only_the_worker_accepts(pid, &addr).await?;
    master.stop().await
}

/// A server that starts without a port runs a worker for the ports that the admin adds later.
#[tokio::test]
async fn the_first_port_of_an_empty_server_is_served_by_the_worker() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();
    let mut master = supervise("wempty", alloc_tcp_port().await?, storage).await?;
    let (_, addr) = add_echo_port(&mut master).await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_only_the_worker_accepts(pid, &addr).await?;
    master.stop().await
}

/// The panel and `get_port_status` tell whether a port listens. A new port changes nothing for
/// the ports that the worker serves, so both listen.
#[tokio::test]
async fn the_port_status_of_the_master_shows_what_the_worker_serves() -> anyhow::Result<()> {
    let mut master = start_supervised("wstate").await?;
    let (new_id, _) = add_echo_port(&mut master).await?;
    for id in ["test".parse()?, new_id] {
        check_listening(&mut master.channels, id).await?;
    }
    master.stop().await
}

async fn check_listening(channels: &mut ServerChannels, id: ShortId) -> anyhow::Result<()> {
    let status = common::call(channels, GetPortStatus { id }).await??;
    assert_eq!(status.state.socket, SocketState::Listening, "port {id}");
    Ok(())
}

/// The admin deletes a port to close it. The kernel then refuses the clients. A socket that some
/// process still holds takes their connections and never answers.
#[tokio::test]
async fn a_deleted_port_refuses_connections() -> anyhow::Result<()> {
    let mut master = start_supervised("wdelete").await?;
    let addr = master.proxy_port.socket_addr();
    let id = "test".parse()?;
    common::call(&mut master.channels, DeletePort { id }).await??;
    let refused = || async { Ok(refuses(&addr).await) };
    common::wait_until(refused, "the deleted port still takes connections").await?;
    master.stop().await
}

/// Turns the port "test" of the master on or off.
async fn set_active(channels: &mut ServerChannels, active: bool) -> anyhow::Result<()> {
    let id = "test".parse()?;
    let mut entry = common::call(channels, GetPort { id }).await??;
    entry.port.active = active;
    common::call(channels, UpdatePort { entry }).await??;
    Ok(())
}

/// The admin turns a port off and on again at once, while the worker still holds its socket. The
/// port listens again, and the worker serves it.
#[tokio::test]
async fn a_port_that_is_turned_off_and_on_is_served_by_the_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("wtoggle").await?;
    set_active(&mut master.channels, false).await?;
    set_active(&mut master.channels, true).await?;
    check_listening(&mut master.channels, "test".parse()?).await?;
    let addr = master.proxy_port.socket_addr();
    wait_for_echo(&addr).await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_only_the_worker_accepts(pid, &addr).await?;
    master.stop().await
}

/// The admin opens a port of one address to every address of the host. Linux refuses the new
/// socket while the old one listens (socket(7), `SO_REUSEADDR`), so the port listens as soon as the
/// worker closes the old socket.
#[tokio::test]
async fn a_port_that_moves_to_every_address_is_served_by_the_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("wmove").await?;
    let addr = master.proxy_port.socket_addr();
    listen_on_every_address(&mut master.channels, addr.port()).await?;
    wait_for_echo(&addr).await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_after_the_move(pid, &addr).await?;
    master.stop().await
}

/// macOS lets both sockets listen at once. Then the check can reach the old one, and the kernel
/// resets the connections in its queue when the worker closes it. A client connects again and
/// reaches the new socket. An answer while the worker is frozen is no reset, so it still fails.
async fn check_after_the_move(pid: u32, addr: &SocketAddr) -> anyhow::Result<()> {
    let checked = check_only_the_worker_accepts(pid, addr).await;
    if checked.as_ref().is_err_and(is_reset) {
        return check_only_the_worker_accepts(pid, addr).await;
    }
    checked
}

fn is_reset(err: &anyhow::Error) -> bool {
    let err = err.downcast_ref::<std::io::Error>();
    err.is_some_and(|err| err.kind() == std::io::ErrorKind::ConnectionReset)
}

/// Moves the port "test" of the master to every address and waits until it listens.
async fn listen_on_every_address(channels: &mut ServerChannels, port: u16) -> anyhow::Result<()> {
    let id = "test".parse()?;
    let mut entry = common::call(channels, GetPort { id }).await??;
    entry.port.listen = format!("/ip4/0.0.0.0/tcp/{port}").parse()?;
    common::call(channels, UpdatePort { entry }).await??;
    wait_for_listening(channels, id).await
}

async fn wait_for_listening(channels: &mut ServerChannels, id: ShortId) -> anyhow::Result<()> {
    for _ in 0..50 {
        let status = common::call(channels, GetPortStatus { id }).await??;
        if status.state.socket == SocketState::Listening {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the port {id} does not listen")
}

/// A worker that starts after a crash serves every port of the master, also a port that the
/// admin added after the start.
#[tokio::test]
async fn a_restarted_worker_serves_an_added_port() -> anyhow::Result<()> {
    let mut master = start_supervised("wagain").await?;
    let (_, addr) = add_echo_port(&mut master).await?;
    let old = worker_pid(&mut master.channels).await?;
    signal_worker(old, libc::SIGKILL)?;
    let pid = other_worker_pid(&mut master.channels, old).await?;
    check_only_the_worker_accepts(pid, &addr).await?;
    master.stop().await
}

/// Waits until the master reports a worker other than `old` and returns its pid. The supervisor
/// finds a dead worker at its next heartbeat, which comes every 15 seconds.
async fn other_worker_pid(channels: &mut ServerChannels, old: u32) -> anyhow::Result<u32> {
    for _ in 0..400 {
        let pid = worker_pid(channels).await?;
        if pid != old {
            return Ok(pid);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("no new worker started")
}

/// A UDP proxy to an upstream that sends every datagram back.
async fn udp_echo_proxy() -> anyhow::Result<ProxyKind> {
    let port = alloc_udp_port().await?;
    let upstream = UdpSocket::bind(port.socket_addr()).await?;
    tokio::spawn(async move {
        let mut buf = [0; 64];
        while let Ok((size, client)) = upstream.recv_from(&mut buf).await {
            upstream.send_to(&buf[..size], client).await.unwrap();
        }
    });
    Ok(ProxyKind::Udp(UdpProxy {
        upstream_servers: vec![UpstreamServer::new(port.multiaddr_udp())],
        // The worker waits for its open sessions before it exits.
        session_idle_timeout: Duration::from_secs(2),
        ..Default::default()
    }))
}

/// Whether the UDP port sends a datagram back within half a second.
async fn echoes_datagram(addr: &SocketAddr) -> anyhow::Result<bool> {
    let client = UdpSocket::bind("127.0.0.1:0").await?;
    client.send_to(b"hello", addr).await?;
    let mut buf = [0; 5];
    let answer = timeout(Duration::from_millis(500), client.recv(&mut buf)).await;
    Ok(answer.is_ok_and(|size| size.is_ok_and(|size| &buf[..size] == b"hello")))
}

/// Freezes the worker and sends a datagram. The datagram waits in the socket until the worker runs
/// again, because no other process reads it.
async fn check_only_the_worker_reads(pid: u32, addr: &SocketAddr) -> anyhow::Result<()> {
    let client = UdpSocket::bind("127.0.0.1:0").await?;
    let mut buf = [0; 5];
    signal_worker(pid, libc::SIGSTOP)?;
    let sent = client.send_to(b"while", addr).await;
    let early = timeout(Duration::from_secs(1), client.recv(&mut buf)).await;
    signal_worker(pid, libc::SIGCONT)?;
    sent?;
    anyhow::ensure!(
        early.is_err(),
        "a client got {early:?} from another process"
    );
    timeout(Duration::from_secs(10), client.recv(&mut buf)).await??;
    assert_eq!(&buf, b"while");
    Ok(())
}

/// The worker reads the datagrams of a UDP port that the admin adds. On Linux two sockets with
/// `SO_REUSEADDR` can share a UDP address (socket(7)), so a second open socket takes them away.
#[tokio::test]
async fn a_new_udp_port_of_the_master_is_served_by_the_worker() -> anyhow::Result<()> {
    let mut master = start_supervised("wudp").await?;
    let port = alloc_udp_port().await?;
    let addr = port.socket_addr();
    let id = add_port(&mut master, port_entry("new", port.multiaddr_udp()).port).await?;
    add_proxy(&mut master, id, udp_echo_proxy().await?).await?;
    common::wait_until(|| echoes_datagram(&addr), "nothing serves the UDP port").await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_only_the_worker_reads(pid, &addr).await?;
    master.stop().await
}

/// An HTTP proxy for `localhost` whose upstream answers "ok".
async fn localhost_proxy() -> anyhow::Result<ProxyKind> {
    let app = axum::Router::new().fallback(|| async { "ok" });
    let upstream = common::serve_http_upstream(app).await?;
    Ok(ProxyKind::Http(Box::new(HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        ..Default::default()
    })))
}

/// Whether the HTTP/3 port answers a request within two seconds.
async fn answers_h3(endpoint: &quinn::Endpoint, port: &TestPort) -> bool {
    let url = port.https_url("/").to_string();
    let request = h3_get(endpoint, port.socket_addr(), "localhost", &url, &[]);
    let answer = timeout(Duration::from_secs(2), request).await;
    answer.is_ok_and(|answer| answer.is_ok_and(|(status, body)| status == 200 && body == "ok"))
}

/// Freezes the worker and starts a QUIC handshake. The handshake waits until the worker runs
/// again, because no other process answers it.
async fn check_only_the_worker_handshakes(
    pid: u32,
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
) -> anyhow::Result<()> {
    signal_worker(pid, libc::SIGSTOP)?;
    let mut handshake = Box::pin(async { anyhow::Ok(endpoint.connect(addr, "localhost")?.await?) });
    let early = timeout(Duration::from_secs(1), &mut handshake).await;
    signal_worker(pid, libc::SIGCONT)?;
    anyhow::ensure!(early.is_err(), "another process answered: {early:?}");
    timeout(Duration::from_secs(10), handshake).await??;
    Ok(())
}

/// The worker answers the HTTP/3 clients of a QUIC port that the admin adds.
#[tokio::test]
async fn a_new_http3_port_of_the_master_is_served_by_the_worker() -> anyhow::Result<()> {
    let pki = Pki::new();
    let mut master = start_with_certs("wquic", &pki).await?;
    let port = alloc_udp_port().await?;
    let listen = port.multiaddr_quic_https();
    let entry = tls_port("h3", listen, ClientAuthMode::Off, Vec::new()).port;
    let id = add_port(&mut master, entry).await?;
    add_proxy(&mut master, id, localhost_proxy().await?).await?;
    let endpoint = quic_endpoint(&pki.root, None)?;
    check_h3_through_the_worker(&mut master, &endpoint, &port).await?;
    master.stop().await
}

/// Starts a master with a TCP port and the certificates of `pki`.
async fn start_with_certs(name: &str, pki: &Pki) -> anyhow::Result<Supervised> {
    let port = alloc_tcp_port().await?;
    let storage = TestStorage::builder()
        .ports(vec![port_entry("test", port.multiaddr_tcp())])
        .certs(pki.certs())
        .build();
    supervise(name, port, storage).await
}

async fn check_h3_through_the_worker(
    master: &mut Supervised,
    endpoint: &quinn::Endpoint,
    port: &TestPort,
) -> anyhow::Result<()> {
    let served = || async { Ok(answers_h3(endpoint, port).await) };
    common::wait_until(served, "nothing serves the HTTP/3 port").await?;
    let pid = worker_pid(&mut master.channels).await?;
    check_only_the_worker_handshakes(pid, endpoint, port.socket_addr()).await
}
