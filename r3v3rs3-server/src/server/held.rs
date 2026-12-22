//! The listening sockets that a master in the workers mode opens for its worker.
//!
//! The master binds the addresses, reports the state of the ports and hands the sockets to the
//! worker. It never accepts or reads on them, so a client waits in the queue of the socket until
//! the worker serves it.

use super::quic::{self, socket_state_of};
use super::{tcp, udp};
use crate::fdmanifest::{ListenerFd, ListenerProto};
use crate::ipc::ListenerMeta;
use crate::proxy::{PortContext, PortContextEvent, PortContextKind};
use r3v3rs3_api::port::SocketState;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{error, info};

#[derive(Debug, Default)]
pub struct HeldListeners {
    /// The sockets that the ports and the ACME challenges use.
    active: Vec<Held>,
    /// The sockets that nothing uses any more, but that the worker can still hold. A second socket
    /// of such an address fails to open, so a port that comes back takes its old socket.
    retired: Vec<Held>,
}

#[derive(Debug)]
struct Held {
    listener: Arc<ListenerFd>,
    /// Whether the supervisor got the socket, so the worker can have it.
    handed_over: bool,
}

impl HeldListeners {
    pub fn new(listeners: Vec<ListenerFd>) -> Self {
        let active = listeners.into_iter().map(Held::new).collect();
        Self {
            active,
            retired: Vec::new(),
        }
    }

    /// The sockets of the ports and of the challenges, for the worker.
    pub fn hand_over(&mut self) -> Vec<Arc<ListenerFd>> {
        self.active
            .iter_mut()
            .map(|held| {
                held.handed_over = true;
                held.listener.clone()
            })
            .collect()
    }

    /// Opens the missing sockets of the ports and of the challenge addresses, and tells each port
    /// the state of its socket. A socket that the worker never got closes at once when nothing
    /// uses it.
    pub fn update(&mut self, ports: &mut [PortContext], challenge_addrs: &[SocketAddr]) {
        let mut free = std::mem::take(&mut self.active);
        free.append(&mut self.retired);
        for ctx in ports {
            let Some(wanted) = Wanted::of(ctx) else {
                continue;
            };
            let state = if ctx.entry.port.active {
                self.hold(&mut free, &wanted)
            } else {
                SocketState::Inactive
            };
            ctx.event(PortContextEvent::SocketStateUpdated(state));
        }
        for addr in challenge_addrs {
            self.hold(&mut free, &Wanted::challenge(*addr));
        }
        free.retain(|held| held.handed_over);
        self.retired = free;
    }

    /// Moves the socket of the address from `free` to the active sockets, or opens it.
    fn hold(&mut self, free: &mut Vec<Held>, wanted: &Wanted) -> SocketState {
        let kept = free.iter().position(|held| wanted.fits(&held.listener));
        let held = match kept {
            Some(index) => free.swap_remove(index),
            None => match wanted.open() {
                Ok(listener) => Held::new(listener),
                Err(err) => {
                    error!(addr = %wanted.addr, proto = ?wanted.proto, %err, "failed to open the socket of a port");
                    return socket_state_of(&err);
                }
            },
        };
        self.active.push(held);
        SocketState::Listening
    }

    /// Closes the unused sockets that are not among `listeners`, the sockets that the worker holds.
    /// Returns whether one closed.
    pub fn release(&mut self, listeners: &[ListenerMeta]) -> bool {
        let before = self.retired.len();
        self.retired
            .retain(|held| listeners.contains(&ListenerMeta::from(&*held.listener)));
        self.retired.len() != before
    }
}

impl Held {
    fn new(listener: ListenerFd) -> Self {
        Self {
            listener: Arc::new(listener),
            handed_over: false,
        }
    }
}

/// The socket that a port needs.
struct Wanted {
    proto: ListenerProto,
    addr: SocketAddr,
    /// Whether TPROXY sends a whole port range to the socket.
    range: bool,
}

impl Wanted {
    fn of(ctx: &PortContext) -> Option<Self> {
        let (proto, addr, range) = match ctx.kind() {
            PortContextKind::Tcp(state) => {
                let range = state.ports.port_count() > 1;
                (ListenerProto::Tcp, state.listen, range)
            }
            PortContextKind::Http(state) => (ListenerProto::Tcp, state.listen, false),
            PortContextKind::Udp(state) => {
                let range = state.ports.port_count() > 1;
                (ListenerProto::Udp, state.listen, range)
            }
            PortContextKind::Http3(state) => (ListenerProto::Quic, state.listen, false),
            PortContextKind::Reserved => return None,
        };
        Some(Self { proto, addr, range })
    }

    /// The socket of an ACME challenge whose port no port of the server uses.
    fn challenge(addr: SocketAddr) -> Self {
        Self {
            proto: ListenerProto::Tcp,
            addr,
            range: false,
        }
    }

    fn fits(&self, listener: &ListenerFd) -> bool {
        listener.proto == self.proto && listener.addr == self.addr
    }

    fn open(&self) -> io::Result<ListenerFd> {
        info!(addr = %self.addr, proto = ?self.proto, range = self.range, "opening a socket for the worker");
        let socket = match self.proto {
            ListenerProto::Tcp => tcp::listening_socket(self.addr, self.range)?,
            ListenerProto::Udp => udp::bound_socket(self.addr, self.range)?,
            ListenerProto::Quic => quic::bound_socket(self.addr)?,
        };
        Ok(ListenerFd::new(self.proto, self.addr, socket.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refuses(addr: SocketAddr) -> bool {
        let connected = std::net::TcpStream::connect(addr);
        connected.is_err_and(|err| err.kind() == io::ErrorKind::ConnectionRefused)
    }

    /// An address on the loopback that is free now.
    fn free_addr() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    }

    /// The kernel refuses the clients of a deleted port only after every process closed its socket
    /// (RFC 9293 section 3.5.2). The master closes its own as soon as the worker let go, and keeps
    /// it until then, because a second socket of the address fails while the worker has the first.
    #[test]
    fn an_unused_socket_closes_when_the_worker_let_it_go() {
        let addr = free_addr();
        let mut held = HeldListeners::default();
        held.update(&mut [], &[addr]);
        // The supervisor keeps no socket after it sent them to the worker.
        let sent = held.hand_over().into_iter();
        let worker = sent.map(|listener| ListenerMeta::from(&*listener));
        let worker = worker.collect::<Vec<_>>();

        held.update(&mut [], &[]);
        assert!(!held.release(&worker));
        assert!(!refuses(addr), "the socket closed while the worker had it");
        assert!(held.release(&[]));
        assert!(refuses(addr), "the unused socket still takes connections");
        assert!(!held.release(&[]));
    }

    /// No answer of the worker comes for a socket that the worker never got, so nothing would
    /// close it later.
    #[test]
    fn an_unused_socket_that_the_worker_never_got_closes_at_once() {
        let addr = free_addr();
        let mut held = HeldListeners::default();
        held.update(&mut [], &[addr]);
        assert!(!refuses(addr));
        held.update(&mut [], &[]);
        assert!(refuses(addr), "the unused socket still takes connections");
    }
}
