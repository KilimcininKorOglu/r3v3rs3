use super::quic::socket_state_of;
use crate::fdmanifest::{ListenerFd, ListenerProto};
use crate::proxy::{PortContext, PortContextEvent, PortContextKind};
use futures::{Stream, StreamExt};
use r3v3rs3_api::port::SocketState;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::os::fd::OwnedFd;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::net::{TcpListener, TcpStream};
use tracing::{Level, error, info, span};

const SOCKET_BACKLOG_SIZE: i32 = 128;

#[derive(Debug)]
pub struct TcpListenerPool {
    listeners: Vec<TcpListenerStream>,
    /// The listening addresses of the active ACME challenges.
    challenge_addrs: Vec<SocketAddr>,
    /// Whether this pool opens the missing sockets.
    opens: bool,
}

impl TcpListenerPool {
    pub fn new() -> Self {
        Self {
            listeners: Vec::new(),
            challenge_addrs: Vec::new(),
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

    pub fn set_challenge_addrs(&mut self, addrs: Vec<SocketAddr>) {
        self.challenge_addrs = addrs;
    }

    pub fn has_active_listeners(&self) -> bool {
        !self.listeners.is_empty()
    }

    /// Adds a listener that another process opened. The next `update` keeps it, because its
    /// address is among the addresses that the ports use.
    pub fn adopt(&mut self, listener: TcpListener) {
        self.listeners.push(TcpListenerStream {
            index: 0,
            inner: listener,
        });
    }

    /// Duplicates of the file descriptors of the listening sockets.
    pub fn listener_fds(&self) -> io::Result<Vec<ListenerFd>> {
        self.listeners
            .iter()
            .map(|listener| {
                let addr = listener.inner.local_addr()?;
                let fd = listener.dup_fd()?;
                Ok(ListenerFd::new(ListenerProto::Tcp, addr, fd))
            })
            .collect()
    }

    pub async fn remove_unused_ports(&mut self, ports: &[PortContext]) {
        let used_addrs = ports
            .iter()
            .filter_map(listen_addr)
            .chain(reserved_addrs(&self.challenge_addrs, ports))
            .collect::<HashSet<_>>();

        self.listeners.retain(|listener| {
            if let Ok(addr) = listener.inner.local_addr() {
                used_addrs.contains(&addr)
            } else {
                false
            }
        });
    }

    pub async fn update(&mut self, ports: &mut [PortContext]) {
        let reserved_addrs = reserved_addrs(&self.challenge_addrs, ports);
        let mut reserved_ports = reserved_addrs
            .iter()
            .map(|_| PortContext::reserved())
            .collect::<Vec<_>>();
        // The bind address of each port, then of each reserved port, in the order of the loop.
        let bind_addrs = ports
            .iter()
            .map(listen_addr)
            .chain(reserved_addrs.into_iter().map(Some))
            .collect::<Vec<_>>();
        let used_addrs = bind_addrs.iter().flatten().copied().collect::<HashSet<_>>();

        let mut listeners: HashMap<_, _> = self
            .listeners
            .drain(..)
            .filter_map(|listener| {
                listener
                    .inner
                    .local_addr()
                    .ok()
                    .map(|addr| (addr, listener))
            })
            .filter(|(addr, _)| used_addrs.contains(addr))
            .collect();

        for (index, ctx) in ports
            .iter_mut()
            .chain(reserved_ports.iter_mut())
            .enumerate()
        {
            let span = span!(Level::INFO, "port", resource_id = ctx.entry.id.to_string());
            let Some(bind) = bind_addrs.get(index).copied().flatten() else {
                continue;
            };
            let (listener, state) = if !ctx.entry.port.active {
                (None, SocketState::Inactive)
            } else if let Some(listener) = listeners.remove(&bind) {
                (Some(listener), SocketState::Listening)
            } else if self.opens {
                open_listener(bind, is_range(ctx), &span)
            } else {
                (None, SocketState::Unknown)
            };
            if let Some(mut sock) = listener {
                sock.index = index;
                self.listeners.push(sock);
            }
            ctx.event(PortContextEvent::SocketStateUpdated(state));
        }
    }

    pub async fn select(&mut self) -> Option<(usize, TcpStream)> {
        let streams = &mut self.listeners;
        match futures::stream::select_all(streams).next().await {
            Some((index, Ok(sock))) => Some((index, sock)),
            _ => None,
        }
    }
}

/// The listening address of a TCP or HTTP port. `None` for another port.
fn listen_addr(ctx: &PortContext) -> Option<SocketAddr> {
    match ctx.kind() {
        PortContextKind::Tcp(state) => Some(state.listen),
        PortContextKind::Http(state) => Some(state.listen),
        _ => None,
    }
}

/// Whether the port is a TCP range, which TPROXY sends to one transparent listener.
fn is_range(ctx: &PortContext) -> bool {
    matches!(ctx.kind(), PortContextKind::Tcp(state) if state.ports.port_count() > 1)
}

/// The challenge addresses that need their own listener, because no port uses their port.
pub fn reserved_addrs(challenge_addrs: &[SocketAddr], ports: &[PortContext]) -> Vec<SocketAddr> {
    let used_ports = ports
        .iter()
        .filter_map(listen_addr)
        .map(|listen| listen.port())
        .collect::<HashSet<_>>();
    challenge_addrs
        .iter()
        .copied()
        .filter(|addr| !used_ports.contains(&addr.port()))
        .collect()
}

/// Opens the listener of the address. A failed bind gives the socket state of its error.
fn open_listener(
    bind: SocketAddr,
    range: bool,
    span: &tracing::Span,
) -> (Option<TcpListenerStream>, SocketState) {
    let _enter = span.enter();
    info!(%bind, range, "listening on tcp port");
    let listener =
        listening_socket(bind, range).and_then(|socket| TcpListener::from_std(socket.into()));
    match listener {
        Ok(inner) => (
            Some(TcpListenerStream { index: 0, inner }),
            SocketState::Listening,
        ),
        Err(err) => {
            error!(%bind, %err, "failed to listen on tcp port");
            (None, socket_state_of(&err))
        }
    }
}

/// A TCP listening socket. A range socket is transparent, so it takes the connections that
/// TPROXY sends it for every port of the range (needs `CAP_NET_ADMIN`); the accepted socket
/// keeps the port the client connected to as its local address.
pub fn listening_socket(addr: SocketAddr, range: bool) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        None,
    )?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    if range {
        crate::proxy::transparent::set_transparent(&socket, addr.is_ipv6())?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(SOCKET_BACKLOG_SIZE)?;
    Ok(socket)
}

#[derive(Debug)]
struct TcpListenerStream {
    index: usize,
    inner: TcpListener,
}

impl TcpListenerStream {
    /// A duplicate of the file descriptor of the listener.
    fn dup_fd(&self) -> io::Result<OwnedFd> {
        use std::os::fd::AsFd;
        self.inner.as_fd().try_clone_to_owned()
    }
}

impl Stream for TcpListenerStream {
    type Item = (usize, io::Result<TcpStream>);

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<(usize, io::Result<TcpStream>)>> {
        match self.inner.poll_accept(cx) {
            Poll::Ready(Ok((stream, _))) => Poll::Ready(Some((self.index, Ok(stream)))),
            Poll::Ready(Err(err)) => Poll::Ready(Some((self.index, Err(err)))),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use r3v3rs3_api::port::{Port, PortEntry};

    #[tokio::test]
    async fn only_the_reserved_port_listens_on_the_challenge_address() {
        let entry = PortEntry {
            id: "udp".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: "/ip4/127.0.0.1/udp/5353".parse().unwrap(),
                opts: Default::default(),
            },
            status: None,
        };
        let mut ports =
            [PortContext::new(entry, &Default::default(), &Default::default()).unwrap()];
        let mut pool = TcpListenerPool::new();
        // The HTTP-01 and the TLS-ALPN-01 challenges each get a listener.
        let addr = "127.0.0.1:0".parse().unwrap();
        pool.set_challenge_addrs(vec![addr, addr]);
        pool.update(&mut ports).await;

        assert_eq!(ports[0].status().state.socket, SocketState::Unknown);
        assert_eq!(pool.listeners.len(), 2);

        pool.set_challenge_addrs(Vec::new());
        pool.update(&mut ports).await;
        assert!(pool.listeners.is_empty());
    }
}
