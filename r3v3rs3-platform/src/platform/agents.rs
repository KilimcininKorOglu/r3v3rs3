//! The agent targets of the platform: the enrollment of an agent and the port that the agents
//! connect to.

use super::store::Write;
use super::{Platform, new_id, not_found};
use crate::agent::listener::{AgentDirectory, AgentListener, LinkTiming};
use crate::agent::pki::{AgentPki, fingerprint, pem_certificates};
use crate::agent::protocol::{AgentOutput, AgentRequest, EnrollRequest, Enrolled};
use crate::agent::token::{EnrollmentToken, secret_hash};
use crate::audit::AuditRecord;
use crate::config::version_of;
use crate::notify::NotificationEvent;
use anyhow::{Context, anyhow, bail};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AgentLinkQuality, TargetEntry, TargetKind, TargetRequest, TargetToken,
};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{error, info};

impl Platform {
    /// Listens for agents on `port` of every IPv4 address until the platform shuts down.
    pub(super) async fn start_agent_listener(self: &Arc<Self>, port: u16) -> anyhow::Result<()> {
        let pki = self.pki.as_ref().context("the agent CA is not loaded")?;
        let acceptor = TlsAcceptor::from(Arc::new(pki.server_config()?));
        let socket = TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("cannot listen for agents on port {port}"))?;
        info!(port, "listening for agents");
        let directory: Arc<dyn AgentDirectory> = self.clone();
        let listener = AgentListener::new(
            acceptor,
            directory,
            self.agents.clone(),
            LinkTiming::default(),
        );
        *self.agent_listener.lock().await = Some(tokio::spawn(listener.run(socket)));
        Ok(())
    }

    /// Closes the agent port and the connections of the agents. The port is free when this
    /// returns, so the next platform can open it, and the agents connect to that one.
    pub(super) async fn stop_agent_listener(&self) {
        let Some(listener) = self.agent_listener.lock().await.take() else {
            return;
        };
        listener.abort();
        if let Err(err) = listener.await
            && !err.is_cancelled()
        {
            error!(%err, "the task of the agent port failed");
        }
    }

    /// The targets with the state of their agents.
    pub async fn targets(&self) -> anyhow::Result<Vec<TargetEntry>> {
        let mut targets = self.store.targets().await?;
        for target in &mut targets {
            if target.kind == TargetKind::Local {
                target.online = true;
            } else if let Some(status) = self.agents.status(target.id) {
                target.online = true;
                target.version = Some(status.version);
                target.last_seen_at = Some(status.last_seen_at);
                target.latency_ms = status.latency_ms;
                target.jitter_ms = status.jitter_ms;
                target.packet_loss_percent = status.packet_loss_percent;
                target.quality = Some(status.quality);
                target.latency_samples = status.samples;
            } else {
                target.online = false;
                target.quality = Some(AgentLinkQuality::Offline);
            }
        }
        Ok(targets)
    }

    pub async fn target(&self, id: ShortId) -> anyhow::Result<TargetEntry> {
        self.targets()
            .await?
            .into_iter()
            .find(|target| target.id == id)
            .ok_or_else(|| not_found(id))
    }

    /// Adds an agent target and returns its first enrollment token.
    pub async fn add_target(
        &self,
        request: TargetRequest,
        now: u64,
    ) -> anyhow::Result<TargetToken> {
        let pki = self.agent_pki()?;
        let token = EnrollmentToken::new(pki.ca_hash());
        let id = self.free_target_id().await?;
        let name = request.name.as_str();
        let region = clean_region(request.region.as_deref());
        match self
            .store
            .add_agent_target(id, (name, region.as_deref()), &token.secret_hash(), now)
            .await?
        {
            Write::Done => self.target_token(id, &token).await,
            Write::NameTaken => Err(Error::TargetNameExists {
                name: name.to_string(),
            }
            .into()),
            _ => Err(anyhow!("the target was not stored")),
        }
    }

    /// Replaces the enrollment token of an agent target. The enrolled agent keeps working until
    /// an agent enrolls with the new token.
    pub async fn new_target_token(&self, id: ShortId) -> anyhow::Result<TargetToken> {
        let pki = self.agent_pki()?;
        self.agent_target(id).await?;
        let token = EnrollmentToken::new(pki.ca_hash());
        if !self
            .store
            .set_target_token(id, &token.secret_hash())
            .await?
        {
            return Err(not_found(id));
        }
        self.target_token(id, &token).await
    }

    /// Sets the drained state of a target for maintenance and updates the proxy routes.
    pub async fn set_target_drained(
        &self,
        id: ShortId,
        drained: bool,
    ) -> anyhow::Result<TargetEntry> {
        if !self.store.set_target_drained(id, drained).await? {
            return Err(not_found(id));
        }
        self.publish().await;
        self.target(id).await
    }

    /// Sets or clears the geographical region of a target and updates the proxy routes.
    pub async fn set_target_region(
        &self,
        id: ShortId,
        region: Option<String>,
    ) -> anyhow::Result<TargetEntry> {
        let region = clean_region(region.as_deref());
        if !self.store.set_target_region(id, region.as_deref()).await? {
            return Err(not_found(id));
        }
        self.publish().await;
        self.target(id).await
    }

    /// Deletes an agent target without apps and closes the connection of its agent.
    pub async fn delete_target(&self, id: ShortId) -> anyhow::Result<TargetEntry> {
        let target = self.agent_target(id).await?;
        if self.store.target_has_apps(id).await? {
            return Err(Error::TargetInUse { id }.into());
        }
        if !self.store.delete_target(id).await? {
            return Err(not_found(id));
        }
        self.agents.disconnect(id);
        self.forwarders.close_target(id);
        Ok(target)
    }

    /// Pushes the current r3v3rs3 binary to an online agent target to upgrade it.
    pub async fn upgrade_target(&self, id: ShortId) -> anyhow::Result<TargetEntry> {
        self.agent_target(id).await?;
        let link = self.agents.link(id).ok_or(Error::AgentOffline { id })?;
        let current_exe = std::env::current_exe().context("failed to determine executable path")?;
        let binary = tokio::fs::read(&current_exe)
            .await
            .context("failed to read executable binary")?;
        let version = crate::release::version()?.to_string();

        let output = link
            .request_with_payload(
                &AgentRequest::Upgrade {
                    version: version.clone(),
                },
                &binary,
            )
            .await?;
        match output {
            AgentOutput::Done => {}
            other => bail!("unexpected response from agent: {other:?}"),
        }

        self.target(id).await
    }

    /// Pushes the current r3v3rs3 binary to all online agent targets that have an older version.
    pub async fn upgrade_all_targets(&self) -> anyhow::Result<Vec<TargetEntry>> {
        let targets = self.targets().await?;
        let current_version = crate::release::version()?;
        let mut upgraded = Vec::new();
        for target in targets {
            if target.kind != TargetKind::Agent
                || !target.online
                || !is_older(
                    target.version.as_deref().unwrap_or_default(),
                    current_version,
                )
            {
                continue;
            }
            match self.upgrade_target(target.id).await {
                Ok(entry) => upgraded.push(entry),
                Err(err) => {
                    tracing::warn!(target = %target.id, "the agent upgrade failed: {err:#}");
                }
            }
        }
        Ok(upgraded)
    }

    async fn auto_upgrade(&self, target: ShortId) {
        let Some(status) = self.agents.status(target) else {
            return;
        };
        let current_version = match crate::release::version() {
            Ok(version) => version,
            Err(err) => {
                tracing::error!(%target, "the agent version check failed: {err:#}");
                return;
            }
        };
        if !is_older(&status.version, current_version) {
            return;
        }
        if !self.allow_upgrade_attempt(target) {
            return;
        }
        tracing::info!(%target, agent_version = status.version, current_version, "auto-upgrading outdated agent");
        match self.upgrade_target(target).await {
            Ok(entry) => {
                if let Some(audit) = &self.audit {
                    let record = AuditRecord::new(AuditAction::UpgradeTarget)
                        .id(entry.id)
                        .summary(format!("{} -> {current_version}", entry.name));
                    audit.record("", None, record);
                }
            }
            Err(err) => {
                tracing::warn!(%target, %err, "auto-upgrade failed for agent target");
            }
        }
    }

    fn allow_upgrade_attempt(&self, target: ShortId) -> bool {
        let mut attempts = self
            .agent_upgrade_attempts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(last) = attempts.get(&target)
            && last.elapsed() < std::time::Duration::from_secs(300)
        {
            return false;
        }
        attempts.insert(target, std::time::Instant::now());
        true
    }

    async fn target_token(
        &self,
        id: ShortId,
        token: &EnrollmentToken,
    ) -> anyhow::Result<TargetToken> {
        Ok(TargetToken {
            target: self.target(id).await?,
            token: token.to_string(),
            agent_port: self
                .config
                .agent_port
                .context("the agent port is not set")?,
            agent_host: self.config.agent_host.clone(),
        })
    }

    /// A target that an agent runs. The local target cannot change.
    async fn agent_target(&self, id: ShortId) -> anyhow::Result<TargetEntry> {
        let target = self.target(id).await?;
        if target.kind == TargetKind::Local {
            return Err(Error::TargetReadOnly { id }.into());
        }
        Ok(target)
    }

    fn agent_pki(&self) -> Result<&AgentPki, Error> {
        self.pki.as_ref().ok_or(Error::AgentPortMissing)
    }

    /// A new id that no target uses.
    async fn free_target_id(&self) -> anyhow::Result<ShortId> {
        for _ in 0..16 {
            let id = new_id()?;
            if !self.store.has_target(id).await? {
                return Ok(id);
            }
        }
        Err(anyhow!("no free target id"))
    }

    fn record_enrollment(&self, target: &TargetEntry, version: &str, client: IpAddr) {
        if let Some(audit) = &self.audit {
            let record = AuditRecord::new(AuditAction::EnrollAgent)
                .id(target.id)
                .summary(format!("{} ({version})", target.name));
            audit.record("", Some(client), record);
        }
    }
}

/// Signs the CSR of an agent for `target`, and returns the certificate with its fingerprint.
fn sign(pki: &AgentPki, csr: &str, target: ShortId) -> anyhow::Result<(String, String)> {
    let certificate = pki.sign(csr, target)?;
    let signed = pem_certificates(&certificate)?;
    let signed = signed.first().context("the signed certificate is empty")?;
    let fingerprint = fingerprint(signed);
    Ok((certificate, fingerprint))
}

#[async_trait::async_trait]
impl AgentDirectory for Platform {
    async fn target_of(&self, fingerprint: &str) -> anyhow::Result<Option<ShortId>> {
        self.store.target_by_fingerprint(fingerprint).await
    }

    async fn enroll(&self, request: &EnrollRequest, client: IpAddr) -> anyhow::Result<Enrolled> {
        let pki = self.pki.as_ref().context("the agent CA is not loaded")?;
        let token_hash = secret_hash(&request.secret);
        let target = self
            .store
            .target_by_token(&token_hash)
            .await?
            .ok_or(Error::InvalidEnrollmentToken)?;
        let (certificate, fingerprint) = sign(pki, &request.csr, target)?;
        if !self
            .store
            .enroll_target(target, &token_hash, &fingerprint)
            .await?
        {
            return Err(Error::InvalidEnrollmentToken.into());
        }
        // The certificate of an earlier enrollment no longer matches the target.
        self.agents.disconnect(target);
        self.record_enrollment(&self.target(target).await?, &request.version, client);
        Ok(Enrolled {
            target,
            certificate,
            ca: pki.ca_pem()?,
        })
    }

    async fn seen(&self, target: ShortId, now: u64) -> anyhow::Result<()> {
        self.store.target_seen(target, now).await
    }

    async fn online(&self, target: ShortId) {
        self.notify_agent(NotificationEvent::AgentOnline, target)
            .await;
        self.auto_upgrade(target).await;
    }

    async fn offline(&self, target: ShortId) {
        self.notify_agent(NotificationEvent::AgentOffline, target)
            .await;
    }
}

/// The one form in which a region is stored: trimmed and in lower case, and a blank one is none.
fn clean_region(region: Option<&str>) -> Option<String> {
    region
        .map(str::trim)
        .filter(|region| !region.is_empty())
        .map(str::to_lowercase)
}

/// Whether an agent runs a release before the one of this server. An agent that is as new or
/// newer gets no binary, because the push would downgrade it.
fn is_older(agent: &str, server: &str) -> bool {
    version_of(agent) < version_of(server)
}

#[cfg(test)]
mod tests {
    use super::super::PlatformHandle;
    use super::super::tests::{api_error, platform_with, request};
    use super::*;
    use crate::agent::client::{AgentClient, AgentTiming};
    use crate::agent::link::Link;
    use crate::agent::pki::new_agent_key;
    use crate::agent::tests::executor;
    use crate::audit::AuditLog;
    use crate::command::ServerCommand;
    use r3v3rs3_api::app::AppConfig;
    use r3v3rs3_api::platform::{LOCAL_TARGET, PlatformConfig};
    use std::time::Duration;
    use tokio::sync::mpsc;
    use tokio_util::compat::TokioAsyncReadCompatExt;

    /// The order is the one of Semantic Versioning (section 11): the numbers compare as numbers.
    #[test]
    fn only_an_older_agent_is_outdated() {
        assert!(is_older("3.9.9", "3.10.0"));
        assert!(is_older("3.10.2", "3.10.3"));
        assert!(!is_older("3.10.3", "3.10.3"));
        assert!(!is_older("3.10.3", "3.9.9"));
        assert!(!is_older("4.0.0", "3.10.3"));
    }

    /// A platform with one online agent of a release after the one of this server, and the end
    /// of the link that the agent holds. Nobody answers there, so a pushed binary never ends.
    async fn newer_agent() -> anyhow::Result<(
        Arc<Platform>,
        ShortId,
        tokio::io::DuplexStream,
        super::super::tests::TempDir,
    )> {
        let (platform, dir) = agent_platform().await?;
        let edge = platform.add_target(target_request("edge"), 1).await?.target;
        let (master, agent) = tokio::io::duplex(64);
        let (link, task) = Link::spawn(master.compat());
        platform
            .agents
            .insert(edge.id, link, "9.9.9".into(), task.abort_handle(), 1);
        let shown = platform.target(edge.id).await?;
        assert!(shown.online);
        assert_eq!(shown.version.as_deref(), Some("9.9.9"));
        Ok((platform, edge.id, agent, dir))
    }

    /// A server that was rolled back must not take its agents back with it: an older binary may
    /// not read what the newer one wrote.
    #[tokio::test]
    async fn a_newer_agent_is_not_downgraded_when_it_connects() -> anyhow::Result<()> {
        let (platform, edge, _agent, _dir) = newer_agent().await?;
        tokio::time::timeout(Duration::from_secs(10), platform.online(edge))
            .await
            .context("the server pushed its older binary")?;
        Ok(())
    }

    #[tokio::test]
    async fn an_upgrade_of_all_agents_skips_a_newer_one() -> anyhow::Result<()> {
        let (platform, _edge, _agent, _dir) = newer_agent().await?;
        let upgraded =
            tokio::time::timeout(Duration::from_secs(10), platform.upgrade_all_targets())
                .await
                .context("the server pushed its older binary")??;
        assert_eq!(upgraded, vec![]);
        Ok(())
    }

    /// A platform with the agent port, so it loads the agent CA.
    async fn agent_platform() -> anyhow::Result<(Arc<Platform>, super::super::tests::TempDir)> {
        let (command, _) = mpsc::channel(1);
        let config = PlatformConfig {
            agent_port: Some(0),
            ..Default::default()
        };
        let (platform, _, dir) = platform_with(&config, command).await?;
        Ok((Arc::new(platform), dir))
    }

    type AgentEvents = Arc<std::sync::Mutex<Vec<NotificationEvent>>>;

    /// Reads the commands of the platforms like the server, and keeps the agent notifications.
    fn agent_events(mut commands: mpsc::Receiver<ServerCommand>) -> AgentEvents {
        let events = AgentEvents::default();
        let kept = events.clone();
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                if let ServerCommand::Notify { notification } = command
                    && notification.target.is_some()
                {
                    kept.lock().unwrap().push(notification.event);
                }
            }
        });
        events
    }

    fn config_dir() -> anyhow::Result<super::super::tests::TempDir> {
        let name = format!("r3v3rs3-agents-{}", hex::encode(rand::random::<[u8; 8]>()));
        let dir = super::super::tests::TempDir(std::env::temp_dir().join(name));
        std::fs::create_dir_all(&dir.0)?;
        Ok(dir)
    }

    /// A port that nothing listens on.
    async fn free_port() -> anyhow::Result<u16> {
        let socket = TcpListener::bind(("0.0.0.0", 0)).await?;
        Ok(socket.local_addr()?.port())
    }

    /// Opens the platform of `dir` as the server does. No Docker Engine answers it.
    async fn start_platform(
        dir: &std::path::Path,
        port: u16,
        command: mpsc::Sender<ServerCommand>,
    ) -> PlatformHandle {
        let mut config = AppConfig::default();
        config.platform.enabled = true;
        config.platform.docker = format!("unix://{}", dir.join("docker.sock").display());
        config.platform.agent_port = Some(port);
        let audit = Arc::new(AuditLog::new(
            Arc::new(crate::audit::SqliteAuditStore::new(dir.join("audit.db"))),
            String::new(),
        ));
        PlatformHandle::start(&config, dir, command, audit, None).await
    }

    /// Waits until the agent of `target` answers a request of `platform`.
    async fn wait_for_answer(platform: &PlatformHandle, target: ShortId) -> anyhow::Result<()> {
        let platform = platform.get()?;
        let answered = async {
            loop {
                if let Some(link) = platform.agents.link(target)
                    && link.request(&AgentRequest::Ping).await.is_ok()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), answered)
            .await
            .context("the agent answers no request")
    }

    /// Waits until nothing holds the platform any more.
    async fn wait_until_dropped(platform: &std::sync::Weak<Platform>) -> anyhow::Result<()> {
        let dropped = async {
            while platform.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), dropped)
            .await
            .context("the old platform still runs")
    }

    /// Adds a target, enrolls an agent for it over the port and keeps the agent connected.
    async fn add_agent(
        platform: &PlatformHandle,
        dir: &std::path::Path,
        port: u16,
    ) -> anyhow::Result<(ShortId, tokio::task::JoinHandle<anyhow::Result<()>>)> {
        let added = platform
            .get()?
            .add_target(target_request("edge"), 1)
            .await?;
        let token: EnrollmentToken = added.token.parse()?;
        let timing = AgentTiming {
            connect: Duration::from_secs(5),
            backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            ..Default::default()
        };
        let agent = AgentClient::new(
            format!("127.0.0.1:{port}"),
            dir.join("agent"),
            timing,
            executor(dir),
        );
        let identity = agent.identity(Some(&token)).await?;
        let running = tokio::spawn(async move { agent.run(&identity).await });
        Ok((added.target.id, running))
    }

    /// The decision of the owner: saved platform settings close the agent connections, and the
    /// agents connect to the new platform on the same port. The agent did not fail, so no
    /// notification says that it is offline. The old platform is gone, so nothing of it can send
    /// one later.
    #[tokio::test]
    async fn an_agent_moves_to_the_platform_that_replaces_its_own() -> anyhow::Result<()> {
        let dir = config_dir()?;
        let port = free_port().await?;
        let (command, commands) = mpsc::channel(64);
        let events = agent_events(commands);
        let old = start_platform(&dir.0, port, command.clone()).await;
        let (edge, agent) = add_agent(&old, &dir.0, port).await?;
        wait_for_answer(&old, edge)
            .await
            .context("the first platform")?;

        let replaced = Arc::downgrade(old.get()?);
        old.shutdown(Duration::from_secs(5)).await;
        drop(old);
        let new = start_platform(&dir.0, port, command).await;
        wait_for_answer(&new, edge)
            .await
            .context("the new platform")?;
        wait_until_dropped(&replaced).await?;

        agent.abort();
        new.shutdown(Duration::from_secs(5)).await;
        let sent = events.lock().unwrap().clone();
        assert!(!sent.contains(&NotificationEvent::AgentOffline), "{sent:?}");
        Ok(())
    }

    /// The platform closes every connection of its agent port, also one that has no session yet:
    /// it would hold the old platform until the handshake times out after 10 seconds.
    #[tokio::test]
    async fn a_shutdown_closes_a_connection_without_a_session() -> anyhow::Result<()> {
        use tokio::io::AsyncReadExt;
        let dir = config_dir()?;
        let port = free_port().await?;
        let (command, commands) = mpsc::channel(64);
        let _events = agent_events(commands);
        let platform = start_platform(&dir.0, port, command).await;
        let mut silent = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        platform.shutdown(Duration::from_secs(5)).await;
        let mut buf = [0u8; 1];
        let closed = tokio::time::timeout(Duration::from_secs(3), silent.read(&mut buf))
            .await
            .context("the connection stays open")?;
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
        Ok(())
    }

    fn target_request(name: &str) -> TargetRequest {
        TargetRequest {
            name: name.parse().unwrap(),
            region: None,
        }
    }

    #[tokio::test]
    async fn a_target_needs_the_agent_port() -> anyhow::Result<()> {
        let (command, _) = mpsc::channel(1);
        let (platform, _, _dir) = platform_with(&PlatformConfig::default(), command).await?;
        let err = platform
            .add_target(target_request("edge"), 1)
            .await
            .unwrap_err();
        assert!(matches!(api_error(err), Error::AgentPortMissing));
        Ok(())
    }

    #[tokio::test]
    async fn a_target_is_added_with_a_token_that_a_new_token_replaces() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        let added = platform.add_target(target_request("edge"), 1).await?;
        let target = &added.target;
        assert_eq!(target.kind, TargetKind::Agent);
        assert!(!target.enrolled && !target.online);
        let pki = platform.agent_pki()?;
        let token: EnrollmentToken = added.token.parse()?;
        assert_eq!(token.ca_hash, pki.ca_hash());

        let err = platform
            .add_target(target_request("edge"), 2)
            .await
            .unwrap_err();
        assert!(matches!(api_error(err), Error::TargetNameExists { .. }));

        let renewed = platform.new_target_token(target.id).await?;
        let renewed: EnrollmentToken = renewed.token.parse()?;
        let store = &platform.store;
        assert_eq!(store.target_by_token(&token.secret_hash()).await?, None);
        let found = store.target_by_token(&renewed.secret_hash()).await?;
        assert_eq!(found, Some(target.id));
        Ok(())
    }

    /// The request of a new target takes a region, and the region has one form, whichever request
    /// sets it: without spaces around it and in lower case. A blank region is none.
    #[tokio::test]
    async fn a_new_target_keeps_its_region() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        for (name, region, stored) in [
            ("edge", Some(" EU "), Some("eu")),
            ("blank", Some("  "), None),
            ("none", None, None),
        ] {
            let mut request = target_request(name);
            request.region = region.map(str::to_string);
            let added = platform.add_target(request, 1).await?.target;
            assert_eq!(added.region.as_deref(), stored, "{name}");
            let listed = platform.target(added.id).await?;
            assert_eq!(listed.region.as_deref(), stored, "{name}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_local_target_stays() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        let local: ShortId = LOCAL_TARGET.parse()?;
        let err = platform.new_target_token(local).await.unwrap_err();
        assert!(matches!(api_error(err), Error::TargetReadOnly { .. }));
        let err = platform.delete_target(local).await.unwrap_err();
        assert!(matches!(api_error(err), Error::TargetReadOnly { .. }));
        let err = platform
            .delete_target("bcd-fgh".parse()?)
            .await
            .unwrap_err();
        assert!(matches!(api_error(err), Error::IdNotFound { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn a_target_with_an_app_is_not_deleted() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        let edge = platform.add_target(target_request("edge"), 1).await?.target;
        let mut shop = request("shop");
        shop.target = edge.id;
        let shop = platform.add_app(shop, 1).await?;
        let err = platform.delete_target(edge.id).await.unwrap_err();
        assert!(matches!(api_error(err), Error::TargetInUse { .. }));

        platform.delete_app(shop.id).await?;
        assert_eq!(platform.delete_target(edge.id).await?.name, "edge");
        let ids = platform.targets().await?.into_iter().map(|t| t.id);
        assert_eq!(ids.collect::<Vec<_>>(), vec![LOCAL_TARGET.parse()?]);
        Ok(())
    }

    /// A target in the `targets` list of an app runs a replica of the app, so the rule that a
    /// target with apps is not deleted covers it like the first target of an app.
    #[tokio::test]
    async fn a_replica_target_of_an_app_is_not_deleted() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        let edge = platform.add_target(target_request("edge"), 1).await?.target;
        let mut listed = request("shop");
        listed.spec.targets = vec![LOCAL_TARGET.parse()?, edge.id];
        let shop = platform.add_app(listed, 1).await?;
        let err = platform.delete_target(edge.id).await.unwrap_err();
        assert!(matches!(api_error(err), Error::TargetInUse { .. }));
        assert_eq!(platform.target(edge.id).await?.name, "edge");

        platform.update_app(shop.id, request("shop"), 2).await?;
        assert_eq!(platform.delete_target(edge.id).await?.name, "edge");
        Ok(())
    }

    /// The ids of the replica targets come from the API caller. An id that names no target must
    /// be refused like an unknown first target, and nothing may be stored.
    #[tokio::test]
    async fn an_unknown_replica_target_is_refused() -> anyhow::Result<()> {
        let (platform, _dir) = agent_platform().await?;
        let mut listed = request("shop");
        listed.spec.targets = vec![LOCAL_TARGET.parse()?, "bcd-fgh".parse()?];
        let err = platform.add_app(listed.clone(), 1).await.unwrap_err();
        assert!(matches!(api_error(err), Error::IdNotFound { .. }));
        assert!(platform.apps().await?.is_empty());

        let shop = platform.add_app(request("shop"), 1).await?;
        let err = platform.update_app(shop.id, listed, 2).await.unwrap_err();
        assert!(matches!(api_error(err), Error::IdNotFound { .. }));
        assert!(platform.app(shop.id).await?.spec.targets.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn an_agent_enrolls_with_the_token_of_its_target() -> anyhow::Result<()> {
        let (command, _) = mpsc::channel(1);
        let config = PlatformConfig {
            agent_port: Some(0),
            ..Default::default()
        };
        let (platform, _, _dir) = platform_with(&config, command).await?;
        let pki = platform.pki.as_ref().context("pki")?;
        let token = EnrollmentToken::new(pki.ca_hash());
        let edge: ShortId = "fzn-txd".parse()?;
        platform
            .store
            .add_agent_target(edge, ("edge", None), &token.secret_hash(), 1)
            .await?;

        let (_, csr) = new_agent_key()?;
        let request = EnrollRequest {
            secret: token.secret.clone(),
            csr,
            version: "1.0.0".into(),
        };
        let client = IpAddr::from([192, 0, 2, 7]);
        let enrolled = platform.enroll(&request, client).await?;
        assert_eq!(enrolled.target, edge);
        let signed = pem_certificates(&enrolled.certificate)?;
        assert_eq!(
            platform.target_of(&fingerprint(&signed[0])).await?,
            Some(edge)
        );

        let again = platform.enroll(&request, client).await.unwrap_err();
        assert!(matches!(
            again.downcast_ref::<Error>(),
            Some(Error::InvalidEnrollmentToken)
        ));
        Ok(())
    }
}
