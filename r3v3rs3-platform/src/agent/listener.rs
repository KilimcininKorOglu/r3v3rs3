//! The agent port of the master. A connection with a client certificate of the agent CA becomes
//! the session of its target. A connection without one may send one enrollment frame.

use super::frame::{read_frame, write_frame};
use super::link::Link;
use super::pki::fingerprint;
use super::protocol::{AgentOutput, AgentRequest, EnrollRequest, EnrollResponse, Enrolled};
use super::registry::AgentRegistry;
use crate::clock::unix_ms;
use anyhow::{anyhow, bail};
use r3v3rs3_api::id::ShortId;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use tracing::{error, info, warn};

/// The targets and the enrollment of the agents.
#[async_trait::async_trait]
pub trait AgentDirectory: Send + Sync {
    /// The target of the agent certificate with the SHA-256 `fingerprint`.
    async fn target_of(&self, fingerprint: &str) -> anyhow::Result<Option<ShortId>>;

    /// Checks the token secret, signs the certificate and stores its fingerprint. `client` is the
    /// address of the agent.
    async fn enroll(&self, request: &EnrollRequest, client: IpAddr) -> anyhow::Result<Enrolled>;

    /// Records the time of the last contact with the agent of `target`.
    async fn seen(&self, target: ShortId, now: u64) -> anyhow::Result<()>;

    /// The agent of `target` connected, and no earlier session of it was open.
    async fn online(&self, _target: ShortId) {}

    /// The session of the agent of `target` ended, and no later session replaced it.
    async fn offline(&self, _target: ShortId) {}
}

/// The durations of the link.
#[derive(Debug, Clone, Copy)]
pub struct LinkTiming {
    /// The longest TLS handshake and enrollment frame.
    pub handshake: Duration,
    /// The pause between two pings of a connected agent.
    pub ping_interval: Duration,
    /// The longest wait for a pong. An agent that does not answer is offline.
    pub ping_timeout: Duration,
}

impl Default for LinkTiming {
    fn default() -> Self {
        Self {
            handshake: Duration::from_secs(10),
            ping_interval: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(20),
        }
    }
}

/// Closes the link of a session when the session ends, also when its task is aborted. The task
/// that drives a link runs on its own and would keep the connection open.
struct CloseOnDrop(AbortHandle);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct AgentListener {
    acceptor: TlsAcceptor,
    directory: Arc<dyn AgentDirectory>,
    registry: Arc<AgentRegistry>,
    timing: LinkTiming,
}

impl AgentListener {
    pub fn new(
        acceptor: TlsAcceptor,
        directory: Arc<dyn AgentDirectory>,
        registry: Arc<AgentRegistry>,
        timing: LinkTiming,
    ) -> Arc<Self> {
        Arc::new(Self {
            acceptor,
            directory,
            registry,
            timing,
        })
    }

    /// Accepts agents on `listener` until the task is aborted. The task owns the port and every
    /// connection, so its end closes them all, and no session reports its agent offline.
    pub async fn run(self: Arc<Self>, listener: TcpListener) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        connections.spawn(self.clone().connection(stream, peer));
                    }
                    Err(err) => warn!(%err, "failed to accept an agent connection"),
                },
                Some(ended) = connections.join_next() => {
                    if let Err(err) = ended {
                        error!(%err, "the task of an agent connection failed");
                    }
                }
            }
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream, peer: SocketAddr) {
        if let Err(err) = self.serve(stream, peer.ip()).await {
            warn!(%peer, err = format!("{err:#}"), "an agent connection failed");
        }
    }

    async fn serve(&self, stream: TcpStream, client: IpAddr) -> anyhow::Result<()> {
        let tls = timeout(self.timing.handshake, self.acceptor.accept(stream)).await??;
        let certificate = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|der| fingerprint(der));
        match certificate {
            Some(certificate) => self.session(tls, &certificate).await,
            None => self.enroll(tls, client).await,
        }
    }

    async fn enroll(&self, mut tls: TlsStream<TcpStream>, client: IpAddr) -> anyhow::Result<()> {
        let request: EnrollRequest = timeout(self.timing.handshake, read_frame(&mut tls)).await??;
        let response = match self.directory.enroll(&request, client).await {
            Ok(enrolled) => {
                info!(target = %enrolled.target, version = request.version, "an agent enrolled");
                EnrollResponse::Enrolled(enrolled)
            }
            Err(err) => {
                warn!(err = format!("{err:#}"), "an agent enrollment was refused");
                EnrollResponse::Refused {
                    message: refusal(&err),
                }
            }
        };
        write_frame(&mut tls, &response).await?;
        tls.shutdown().await?;
        Ok(())
    }

    async fn session(&self, tls: TlsStream<TcpStream>, certificate: &str) -> anyhow::Result<()> {
        let Some(target) = self.directory.target_of(certificate).await? else {
            bail!("the agent certificate belongs to no target");
        };
        let (link, task) = Link::spawn(tls.compat());
        let _closed_at_end = CloseOnDrop(task.abort_handle());
        let ping_start = Instant::now();
        let version = self.ping(&link).await?;
        let current_target = self.directory.target_of(certificate).await?;
        if current_target != Some(target) {
            bail!("the agent certificate is no longer valid for target {target}");
        }
        let initial_latency_ms = ping_start.elapsed().as_secs_f64() * 1000.0;
        info!(%target, version, "an agent connected");
        let now = unix_ms();
        // A reconnect that replaces a session is no change of the connection state: the replaced
        // session reports no offline, even when its link closed already.
        let (generation, replaced) =
            self.registry
                .insert(target, link.clone(), version, task.abort_handle(), now);
        self.registry
            .record_ping(target, generation, initial_latency_ms, now);
        self.record_contact(target, now).await;
        if !replaced {
            self.directory.online(target).await;
        }
        self.heartbeat(target, generation, &link).await;
        let ended = self.registry.remove(target, generation);
        self.record_contact(target, unix_ms()).await;
        info!(%target, "an agent disconnected");
        if ended {
            self.directory.offline(target).await;
        }
        Ok(())
    }

    /// Pings the agent until it stops answering or its session ends.
    async fn heartbeat(&self, target: ShortId, generation: u64, link: &Link) {
        loop {
            tokio::time::sleep(self.timing.ping_interval).await;
            let ping_start = Instant::now();
            match self.ping(link).await {
                Ok(_) => {
                    let latency_ms = ping_start.elapsed().as_secs_f64() * 1000.0;
                    self.registry
                        .record_ping(target, generation, latency_ms, unix_ms());
                }
                Err(_) => {
                    self.registry.record_ping_failure(target, generation);
                    return;
                }
            }
        }
    }

    /// Pings the agent and returns its version.
    async fn ping(&self, link: &Link) -> anyhow::Result<String> {
        let output = timeout(self.timing.ping_timeout, link.request(&AgentRequest::Ping))
            .await
            .map_err(|_| anyhow!("the agent did not answer a ping"))??;
        match output {
            AgentOutput::Pong { version } => Ok(version),
            other => Err(anyhow!("the agent answered a ping with {other:?}")),
        }
    }

    async fn record_contact(&self, target: ShortId, now: u64) {
        if let Err(err) = self.directory.seen(target, now).await {
            warn!(%target, err = format!("{err:#}"), "failed to record the contact of an agent");
        }
    }
}

/// The reason of a refused enrollment for the agent. Only an API error travels; any other failure
/// can hold file paths of the master.
fn refusal(err: &anyhow::Error) -> String {
    match err.downcast_ref::<r3v3rs3_api::error::Error>() {
        Some(err) => err.to_string(),
        None => "the enrollment failed, see the log of the master".to_string(),
    }
}
