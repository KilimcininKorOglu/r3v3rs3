//! The control channel between the master process and a worker process.
//!
//! A frame is a little-endian `u32` byte length followed by that many bytes of JSON. The
//! listening sockets travel out of band as file descriptors, so a frame carries only their
//! addresses.

use crate::certs::challenges::ServedChallenges;
use crate::fdmanifest::ListenerFd;
use crate::worker_stats::ProcessCounters;
use r3v3rs3_api::access_list::AccessListEntry;
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::event::ServerEvent;
use r3v3rs3_api::port::PortEntry;
use r3v3rs3_api::proxy::ProxyEntry;
use r3v3rs3_api::quarantine::QuarantinedIpEntry;
use serde_derive::{Deserialize, Serialize};
use std::io::{Read, Result, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// The version of the frame layout and of the messages. A peer that reads another version
/// refuses the channel, so an old master and a new worker never mix their state.
pub const PROTOCOL_VERSION: u32 = 2;

const MAX_FRAME_SIZE: u32 = 64 * 1024 * 1024;

/// The metadata of one listening socket that travels with its file descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerMeta {
    pub proto: crate::fdmanifest::ListenerProto,
    pub addr: SocketAddr,
}

impl From<&ListenerFd> for ListenerMeta {
    fn from(listener: &ListenerFd) -> Self {
        Self {
            proto: listener.proto,
            addr: listener.addr,
        }
    }
}

/// What a master hands to its worker: the configuration, the listening sockets and the quarantined
/// addresses.
#[derive(Debug)]
pub struct WorkerSnapshot {
    pub config: WorkerConfig,
    pub listeners: Vec<Arc<ListenerFd>>,
    /// Only a worker that starts takes them. A running worker gets every change as a command.
    pub quarantined: Vec<QuarantinedIpEntry>,
}

/// The first frame of the channel. The descriptors of `listeners` arrive over the same socket
/// as ancillary data right after this frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handshake {
    pub protocol: u32,
    pub listeners: Vec<ListenerMeta>,
    /// The addresses that the new process refuses from its first connection on. A process of an
    /// older version sends none.
    #[serde(default)]
    pub quarantined: Vec<QuarantinedIpEntry>,
}

/// What the master tells a worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerCommand {
    /// Replaces the configuration that the worker serves.
    Config(Box<WorkerConfig>),
    /// Stops accepting and waits for the open connections.
    Drain,
    /// Drops the connections and exits.
    Shutdown,
    /// The worker answers with [`WorkerEvent::Pong`] after it applied every earlier configuration.
    Ping,
    /// The worker answers with [`WorkerEvent::Status`].
    Status,
    /// Blocks an address that the master quarantined.
    Quarantine(Box<QuarantinedIpEntry>),
    /// Releases an address that the master released.
    Unquarantine(IpAddr),
    /// Loads the GeoIP database again, because the master replaced its file.
    ReloadGeoIp,
    /// Hands more listening sockets over. Their descriptors arrive as ancillary data right after
    /// this frame, and the worker serves them from the next configuration on.
    Listeners(Vec<ListenerMeta>),
}

/// The configuration that a worker needs. It reads nothing from the storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerConfig {
    pub ports: Vec<PortEntry>,
    pub proxies: Vec<ProxyEntry>,
    pub access_lists: Vec<AccessListEntry>,
    /// The certificates as PEM, from which the worker rebuilds the parsed certificates.
    pub certs: Vec<WorkerCert>,
    pub app: AppConfig,
    /// The ACME challenges that the worker answers on its ports. A master of an older version
    /// sends none.
    #[serde(default)]
    pub challenges: ServedChallenges,
    /// The addresses of the panel that the master serves. A request to one of them keeps the
    /// session cookie of the panel. A master of an older version sends none.
    #[serde(default)]
    pub panels: Vec<std::net::SocketAddr>,
}

/// One certificate of a worker configuration in its stored PEM form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCert {
    pub kind: r3v3rs3_api::cert::CertKind,
    pub pem_chain: Vec<u8>,
    pub pem_key: Option<Vec<u8>>,
}

impl WorkerCert {
    /// Parses the PEM into the certificate of the server.
    pub fn into_cert(self) -> std::result::Result<crate::certs::Cert, r3v3rs3_api::error::Error> {
        crate::certs::Cert::new(self.kind, self.pem_chain, self.pem_key)
    }
}

/// What a worker tells the master.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WorkerEvent {
    Pong,
    /// The worker gave up. The master restarts it.
    Fatal(String),
    /// The runtime state that the worker serves, the answer to [`WorkerCommand::Status`].
    Status(Box<WorkerStatus>),
    /// A server event of the worker, for example a status update.
    Event(ServerEvent),
    /// The worker quarantined an address, so the master lists it and sends the webhook.
    Quarantined(Box<QuarantinedIpEntry>),
}

/// A quarantine change that one process of this server passes to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantineChange {
    Add(Box<QuarantinedIpEntry>),
    Remove(IpAddr),
}

/// The live state of a worker process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub pid: u32,
    /// Seconds since the worker process started.
    pub uptime_secs: u64,
    pub open_connections: u64,
    /// What the worker counted since its start. A worker of an older version sends none.
    #[serde(default)]
    pub counters: ProcessCounters,
}

/// Writes one JSON frame.
pub fn write_frame<T: serde::ser::Serialize>(stream: &mut impl Write, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    let len = u32::try_from(bytes.len()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "the frame is too long")
    })?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(&bytes)
}

/// Reads one JSON frame.
pub fn read_frame<T: serde::de::DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the frame length exceeds the limit",
        ));
    }
    let mut bytes = vec![0u8; len as usize];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn config() -> WorkerConfig {
        WorkerConfig {
            ports: Vec::new(),
            proxies: Vec::new(),
            access_lists: Vec::new(),
            certs: Vec::new(),
            app: AppConfig::default(),
            panels: vec![([127, 0, 0, 1], 46492).into()],
            challenges: ServedChallenges {
                http: [("token".to_string(), "token.key".to_string())].into(),
                tls_alpn: vec![crate::certs::alpn::TlsAlpnChallenge {
                    domain: "app.example.com".to_string(),
                    digest: [7; 32],
                }],
            },
        }
    }

    /// An upgrade replaces the binary while the old master still runs, so that master can start a
    /// worker of the new version. Its configuration names no challenges.
    #[test]
    fn a_configuration_of_an_older_master_holds_no_challenges() {
        let mut value = serde_json::to_value(config()).unwrap();
        value.as_object_mut().unwrap().remove("challenges").unwrap();
        let read: WorkerConfig = serde_json::from_value(value).unwrap();
        assert!(read.challenges.is_empty());
    }

    /// An upgrade starts the new binary from a process of the old version, whose handshake names no
    /// quarantined addresses. The new process must read it, or the upgrade fails.
    #[test]
    fn a_handshake_of_an_older_version_holds_no_quarantined_addresses() {
        let older = r#"{"protocol":2,"listeners":[]}"#;
        let read: Handshake = serde_json::from_str(older).unwrap();
        assert!(read.quarantined.is_empty());
    }

    #[test]
    fn a_command_round_trips_through_a_socket() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        let command = WorkerCommand::Config(Box::new(config()));
        let expected = command.clone();
        let writer = std::thread::spawn(move || {
            write_frame(&mut sender, &command).unwrap();
        });
        let received: WorkerCommand = read_frame(&mut receiver).unwrap();
        writer.join().unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    fn the_forwarded_commands_round_trip() {
        let entry = QuarantinedIpEntry {
            ip: "203.0.113.83".parse().unwrap(),
            reason: "manual".into(),
            violations: 1,
            banned_at: 0,
            banned_until: 0,
            remaining_seconds: 60,
        };
        for command in [
            WorkerCommand::Quarantine(Box::new(entry.clone())),
            WorkerCommand::Unquarantine(entry.ip),
            WorkerCommand::ReloadGeoIp,
        ] {
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &command).unwrap();
            let read: WorkerCommand = read_frame(&mut bytes.as_slice()).unwrap();
            assert_eq!(read, command);
        }
    }

    #[test]
    fn a_truncated_frame_is_an_error() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        let bytes = serde_json::to_vec(&WorkerCommand::Ping).unwrap();
        sender
            .write_all(&(bytes.len() as u32 + 1).to_le_bytes())
            .unwrap();
        sender.write_all(&bytes).unwrap();
        // The reader blocks on the missing byte until the sender hangs up.
        std::mem::drop(sender);
        let result: Result<WorkerCommand> = read_frame(&mut receiver);
        assert!(result.is_err());
    }

    #[test]
    fn an_overlong_frame_length_is_an_error() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        sender.write_all(&u32::MAX.to_le_bytes()).unwrap();
        let result: Result<WorkerCommand> = read_frame(&mut receiver);
        assert!(result.is_err());
    }
}
