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
use tokio::sync::mpsc::Receiver;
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

        for listener in &self.listeners {
            if !used_addrs.contains(&listener.local_addr) {
                listener.close();
                listener.endpoint.wait_idle().await;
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
                open_listener(bind, &tls_config, &span)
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

    /// Refuses every new connection. The running connections use the sockets of the listeners, so
    /// they stay open until the pool drops.
    pub fn drain(&mut self) {
        for listener in &mut self.listeners {
            listener.inner.close();
            while listener.inner.try_recv().is_ok() {}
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
        let server_config = quic_server_config(tls_config)?;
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
        self.listeners.push(spawn_accept_loop(endpoint, fd)?);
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
    span: &tracing::Span,
) -> (Option<QuicListenerStream>, SocketState) {
    span.in_scope(|| {
        info!(%bind, "listening on quic port");
    });
    let server_config = match quic_server_config(tls_config.clone()) {
        Ok(config) => config,
        Err(err) => {
            let _enter = span.enter();
            error!(%bind, %err, "failed to prepare the QUIC server config");
            return (None, SocketState::Error);
        }
    };
    let listener = create_quic_endpoint(bind, server_config)
        .and_then(|(endpoint, fd)| spawn_accept_loop(endpoint, fd));
    match listener {
        Ok(listener) => (Some(listener), SocketState::Listening),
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

/// Accepts the connections of the endpoint into a channel until the listener closes.
fn spawn_accept_loop(endpoint: quinn::Endpoint, fd: OwnedFd) -> io::Result<QuicListenerStream> {
    let local_addr = endpoint.local_addr()?;
    let (send, inner) = tokio::sync::mpsc::channel(1);
    let accepting = endpoint.clone();
    tokio::spawn(async move {
        while let Some(conn) = accepting.accept().await {
            // A pool that drains takes no connection. The drop of the returned one refuses it
            // (RFC 9000 section 5.2.2).
            drop(send.send(conn).await);
        }
    });
    Ok(QuicListenerStream {
        config_index: 0,
        local_addr,
        inner,
        endpoint,
        fd,
    })
}

/// Wraps the TLS config into the QUIC server config of an endpoint. The port accepts each
/// connection with its own config, which carries the certificates and the stream limits.
fn quic_server_config(tls_config: ServerConfig) -> io::Result<quinn::ServerConfig> {
    let crypto = QuicServerConfig::try_from(tls_config)
        .map_err(|_| io::Error::other("the QUIC TLS config has no cipher suite"))?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(crypto)))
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
    endpoint: quinn::Endpoint,
    /// A duplicate of the file descriptor of the endpoint's UDP socket.
    fd: OwnedFd,
}

impl QuicListenerStream {
    /// Closes every connection of the endpoint and accepts no further one.
    fn close(&self) {
        self.endpoint.close(1001u16.into(), &[]);
    }
}

impl Drop for QuicListenerStream {
    fn drop(&mut self) {
        self.close();
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use quinn::crypto::rustls::QuicClientConfig;
    use std::time::Duration;
    use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};

    /// The longest time that a step of the pool may take in these tests.
    const LIMIT: Duration = Duration::from_secs(5);

    /// A pool with one listener on a free port.
    fn listening_pool() -> anyhow::Result<QuicListenerPool> {
        // An error means that another test of this binary installed the provider first.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let tls_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(CertResolver::default()));
        let bind = "127.0.0.1:0".parse()?;
        let (listener, state) = open_listener(bind, &tls_config, &tracing::Span::none());
        let mut pool = QuicListenerPool::new();
        pool.listeners
            .push(listener.with_context(|| format!("no listener: {state:?}"))?);
        Ok(pool)
    }

    fn client_endpoint() -> anyhow::Result<quinn::Endpoint> {
        let mut tls = ClientConfig::builder()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let crypto = QuicClientConfig::try_from(tls)?;
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(crypto)));
        Ok(endpoint)
    }

    /// The server loop removes a port and takes no connection meanwhile. Any client can open
    /// connections at that moment, and they must not hold the loop up.
    #[tokio::test]
    async fn a_port_with_waiting_connections_closes() -> anyhow::Result<()> {
        let mut pool = listening_pool()?;
        let addr = pool.listeners[0].local_addr;
        let client = client_endpoint()?;
        let waiting = (0..5)
            .map(|_| client.connect(addr, "localhost"))
            .collect::<Result<Vec<_>, _>>()?;
        for _ in 0..3 {
            let accepted = tokio::time::timeout(LIMIT, pool.select()).await?;
            accepted.context("the listener ended")?;
        }
        // Lets the listener take the last two connections, which nothing accepts any more.
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }

        let removed = tokio::time::timeout(LIMIT, pool.remove_unused_ports(&[])).await;
        assert!(
            removed.is_ok(),
            "the waiting connections keep the port open"
        );
        assert!(!pool.has_active_listeners());
        drop(waiting);
        Ok(())
    }
}
