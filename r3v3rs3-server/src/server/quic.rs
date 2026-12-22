use crate::fdmanifest::{ListenerFd, ListenerProto};
use crate::proxy::tls::CertResolver;
use crate::proxy::{PortContext, PortContextEvent, PortContextKind};
use futures::{Stream, StreamExt};
use h3_quinn::quinn::{self, Incoming};
use quinn::crypto::rustls::QuicServerConfig;
use r3v3rs3_api::port::SocketState;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::server::ResolvesServerCert;
use tracing::{Level, error, info, span};

#[derive(Debug)]
pub struct QuicListenerPool {
    listeners: Vec<QuicListenerStream>,
    /// Whether this pool opens the missing sockets.
    opens: bool,
}

impl QuicListenerPool {
    pub fn new() -> Self {
        Self {
            listeners: Vec::new(),
            opens: true,
        }
    }

    /// The pool of a worker. It serves only the sockets that the master hands over, because the
    /// master opens them and reports their state.
    pub fn adopting() -> Self {
        Self {
            opens: false,
            ..Self::new()
        }
    }

    pub async fn remove_unused_ports(&mut self, ports: &[PortContext]) {
        let used_addrs = ports
            .iter()
            .filter_map(|ctx| match ctx.kind() {
                PortContextKind::Http3(state) => Some(state.listen),
                _ => None,
            })
            .collect::<HashSet<_>>();

        for listener in self.listeners.iter_mut() {
            if !used_addrs.contains(&listener.local_addr) {
                let _ = listener.close.send(()).await;
                let _ = listener.closed.recv().await;
            }
        }

        self.listeners
            .retain(|listener| used_addrs.contains(&listener.local_addr));
    }

    pub async fn update(&mut self, ports: &mut [PortContext]) {
        let resolver: Arc<dyn ResolvesServerCert> = Arc::new(CertResolver::default());
        let tls_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(resolver);

        let used_addrs = ports
            .iter()
            .filter_map(|ctx| match ctx.kind() {
                PortContextKind::Http3(state) => Some(state.listen),
                _ => None,
            })
            .collect::<HashSet<_>>();

        let mut listeners: HashMap<_, _> = self
            .listeners
            .drain(..)
            .map(|listener| (listener.local_addr, listener))
            .filter(|(addr, _)| used_addrs.contains(addr))
            .collect();

        for (index, ctx) in ports.iter_mut().enumerate() {
            let span = span!(Level::INFO, "port", resource_id = ctx.entry.id.to_string());
            let bind = match ctx.kind() {
                PortContextKind::Http3(state) => state.listen,
                _ => continue,
            };
            let (listener, state) = if !ctx.entry.port.active {
                (None, SocketState::Inactive)
            } else if let Some(listener) = listeners.remove(&bind) {
                (Some(listener), SocketState::Listening)
            } else if self.opens {
                let limits = ctx.http3_limits().copied().unwrap_or_default();
                open_listener(bind, &tls_config, &limits, &span)
            } else {
                (None, SocketState::Unknown)
            };
            if let Some(mut sock) = listener {
                sock.config_index = index;
                self.listeners.push(sock);
            }
            ctx.event(PortContextEvent::SocketStateUpdated(state));
        }
    }

    pub fn has_active_listeners(&self) -> bool {
        !self.listeners.is_empty()
    }

    /// Adds a QUIC endpoint over a UDP socket that another process opened.
    pub fn adopt(&mut self, fd: OwnedFd) -> io::Result<()> {
        let resolver: Arc<dyn ResolvesServerCert> = Arc::new(CertResolver::default());
        let tls_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let server_config =
            quic_server_config(tls_config, &r3v3rs3_api::app::Http3Limits::default())?;
        let runtime = quinn::default_runtime()
            .ok_or_else(|| io::Error::other("quinn runtime not available"))?;
        let socket = std::net::UdpSocket::from(fd.try_clone()?);
        socket.set_nonblocking(true)?;
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(server_config),
            runtime.wrap_udp_socket(socket)?,
            runtime,
        )?;
        let addr = endpoint.local_addr()?;
        info!(%addr, "adopted a quic listener");
        self.listeners
            .push(spawn_accept_loop(endpoint, fd.try_clone()?));
        Ok(())
    }

    pub async fn select(&mut self) -> Option<(usize, Incoming)> {
        let streams = &mut self.listeners;
        match futures::stream::select_all(streams).next().await {
            Some((index, incoming)) => Some((index, incoming)),
            _ => None,
        }
    }

    /// Duplicates of the file descriptors of the listening sockets.
    pub fn listener_fds(&self) -> io::Result<Vec<ListenerFd>> {
        self.listeners
            .iter()
            .map(|listener| {
                let fd = listener.fd.try_clone()?;
                Ok(ListenerFd::new(
                    ListenerProto::Quic,
                    listener.local_addr,
                    fd,
                ))
            })
            .collect()
    }
}

/// Opens the QUIC endpoint of the address. A failed bind gives the socket state of its error.
fn open_listener(
    bind: SocketAddr,
    tls_config: &ServerConfig,
    limits: &r3v3rs3_api::app::Http3Limits,
    span: &tracing::Span,
) -> (Option<QuicListenerStream>, SocketState) {
    span.in_scope(|| {
        info!(%bind, "listening on quic port");
    });
    let server_config = match quic_server_config(tls_config.clone(), limits) {
        Ok(config) => config,
        Err(err) => {
            let _enter = span.enter();
            error!(%bind, %err, "failed to prepare the QUIC server config");
            return (None, SocketState::Error);
        }
    };
    match create_quic_endpoint(bind, server_config) {
        Ok((sock, fd)) => (Some(spawn_accept_loop(sock, fd)), SocketState::Listening),
        Err(err) => {
            let _enter = span.enter();
            error!(%bind, %err, "failed to listen on quic port");
            (None, socket_state_of(&err))
        }
    }
}

/// The state that a port shows when its socket fails to open.
pub fn socket_state_of(err: &io::Error) -> SocketState {
    match err.kind() {
        io::ErrorKind::AddrInUse => SocketState::AddressAlreadyInUse,
        io::ErrorKind::PermissionDenied => SocketState::PermissionDenied,
        io::ErrorKind::AddrNotAvailable => SocketState::AddressNotAvailable,
        _ => SocketState::Error,
    }
}

/// Accepts the connections of the endpoint into a channel until the caller closes the listener.
fn spawn_accept_loop(sock: quinn::Endpoint, fd: OwnedFd) -> QuicListenerStream {
    let local_addr = sock.local_addr().unwrap();
    let (send, recv) = tokio::sync::mpsc::channel(1);
    let (close_send, mut close_recv) = tokio::sync::mpsc::channel::<()>(1);
    let (closed_send, closed_recv) = tokio::sync::mpsc::channel::<()>(1);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = close_recv.recv() => break,
                conn = sock.accept() => {
                    let Some(conn) = conn else { break };
                    if send.send(conn).await.is_err() {
                        break;
                    }
                }
            }
        }
        sock.close(1001u16.into(), &[]);
        sock.wait_idle().await;
        std::mem::drop(send);
        let _ = closed_send.send(()).await;
    });
    QuicListenerStream {
        config_index: 0,
        local_addr,
        inner: recv,
        close: close_send,
        closed: closed_recv,
        fd,
    }
}

/// Wraps the TLS config into the QUIC server config with the transport limits.
fn quic_server_config(
    tls_config: ServerConfig,
    limits: &r3v3rs3_api::app::Http3Limits,
) -> io::Result<quinn::ServerConfig> {
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(tls_config)
            .map_err(|_| io::Error::other("the QUIC TLS config has no cipher suite"))?,
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(limits.max_concurrent_bidi_streams.into());
    transport.max_concurrent_uni_streams(limits.max_concurrent_uni_streams.into());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

fn create_quic_endpoint(
    addr: SocketAddr,
    server_config: quinn::ServerConfig,
) -> io::Result<(quinn::Endpoint, OwnedFd)> {
    let socket = bound_socket(addr)?;
    let fd = socket.try_clone()?.into();
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("quinn runtime not available"))?;
    let endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(server_config),
        runtime.wrap_udp_socket(socket.into())?,
        runtime,
    )?;
    Ok((endpoint, fd))
}

/// The reusable UDP socket of a QUIC endpoint.
pub fn bound_socket(addr: SocketAddr) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::DGRAM,
        None,
    )?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket)
}

#[derive(Debug)]
struct QuicListenerStream {
    config_index: usize,
    local_addr: SocketAddr,
    inner: Receiver<Incoming>,
    close: Sender<()>,
    closed: Receiver<()>,
    /// A duplicate of the file descriptor of the endpoint's UDP socket.
    fd: OwnedFd,
}

impl Stream for QuicListenerStream {
    type Item = (usize, Incoming);

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<(usize, Incoming)>> {
        match self.inner.poll_recv(cx) {
            Poll::Ready(Some(incoming)) => Poll::Ready(Some((self.config_index, incoming))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}
