//! Sends the proxies of the running apps to the server.

use super::proxy::{self, HostServer, LiveApp};
use super::store::RunningDeployment;
use super::{Platform, is_local};
use crate::agent::forward::ForwardKey;
use crate::agent::remote::RemoteRuntime;
use crate::command::ServerCommand;
use crate::discovery::DiscoveredProxy;
use r3v3rs3_api::discovery::DiscoveryIssue;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::firewall::HostPort;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AgentLinkQuality, AppEntry, AppRequest};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Weak;
use std::time::Duration;
use tokio::sync::mpsc::error::SendTimeoutError;
use tokio::sync::oneshot;

/// The time between two reads of the running containers. A restart of the Docker Engine can give
/// a container a new published port, and the next read sends it to the server.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// The longest wait for the server loop to take or to answer a command.
const COMMAND_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    crate::command::SERVER_TIMEOUT
};

/// Whether the server still runs after a failed delivery. The next read sends the change again.
fn is_stalled(err: &SendTimeoutError<()>) -> bool {
    let stalled = matches!(err, SendTimeoutError::Timeout(()));
    if stalled {
        tracing::warn!("the server did not take the changes of the apps in time");
    }
    stalled
}

/// The proxies and the issues of one read.
pub type Published = (Vec<DiscoveredProxy>, Vec<DiscoveryIssue>);

/// The host ports that the running apps of each target need open.
pub type TargetPorts = BTreeMap<ShortId, BTreeSet<HostPort>>;

/// Groups the host ports of the running deployments by the targets that run them. A stopped
/// app runs no container, so its ports stay closed until it starts.
pub fn host_ports_by_target(deployments: &[RunningDeployment]) -> TargetPorts {
    let mut ports = TargetPorts::new();
    for deployment in deployments.iter().filter(|d| !d.stopped) {
        for target in deployment.spec.targets_or_default(deployment.target) {
            ports
                .entry(target)
                .or_default()
                .extend(deployment.spec.host_ports.iter().copied());
        }
    }
    ports.retain(|_, set| !set.is_empty());
    ports
}

/// The firewall that an agent host should have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFirewall {
    pub enabled: bool,
    pub ports: BTreeSet<HostPort>,
}

/// Whether the agent must get `wanted`. An agent whose table was never set needs no removal
/// while the firewall is off, because it has no table.
pub fn needs_update(previous: Option<&AgentFirewall>, wanted: &AgentFirewall) -> bool {
    match previous {
        Some(previous) => previous != wanted,
        None => wanted.enabled,
    }
}

/// The host ports of the local target, which this server's own firewall opens.
pub fn local_ports(ports: &TargetPorts) -> Vec<HostPort> {
    ports
        .iter()
        .filter(|(target, _)| is_local(**target))
        .flat_map(|(_, set)| set.iter().copied())
        .collect()
}

impl Platform {
    /// Reads the running containers and sends their proxies to the server when they changed.
    /// Returns false when the server stopped or the platform closed.
    ///
    /// The server loop must not call it, because it waits for the server loop to take the
    /// snapshot.
    pub async fn publish(&self) -> bool {
        if !self.publish_host_ports().await {
            return false;
        }
        let mut sent = self.sent.lock().await;
        let (current, snapshot) = match self.read_proxies().await {
            Ok(current) if sent.as_ref() == Some(&current) => return true,
            Ok(current) => {
                let snapshot = proxy::snapshot(current.0.clone(), current.1.clone());
                (Some(current), snapshot)
            }
            // The next successful read is sent even when it did not change.
            Err(err) => (None, proxy::error_snapshot(format!("{err:#}"))),
        };
        // The next read sends them again when the server does not take them.
        *sent = None;
        match self.deliver(ServerCommand::SetDiscovery { snapshot }).await {
            Ok(()) => {
                *sent = current;
                true
            }
            Err(err) => is_stalled(&err),
        }
    }

    /// Sends a command to the server loop, which can hang. A closed platform sends nothing: the
    /// server already uses the lists of the platform that replaced it.
    async fn deliver(&self, command: ServerCommand) -> Result<(), SendTimeoutError<()>> {
        // `close` waits for this guard, so no command is on its way when it returns.
        let closed = self.closed.read().await;
        if *closed {
            return Err(SendTimeoutError::Closed(()));
        }
        let sent = self.command.send_timeout(command, COMMAND_TIMEOUT).await;
        sent.map_err(|err| match err {
            SendTimeoutError::Timeout(_) => SendTimeoutError::Timeout(()),
            SendTimeoutError::Closed(_) => SendTimeoutError::Closed(()),
        })
    }

    /// Makes the next read send the proxies again even when they did not change. The server asks
    /// for it when it could not use the last snapshot.
    pub async fn resend_proxies(&self) {
        *self.sent.lock().await = None;
    }

    /// Whether `request` changes a setting that the proxy of `current` follows as soon as it is
    /// saved.
    ///
    /// The server must accept the changed proxy first: it drops an invalid proxy of a snapshot,
    /// and the domains of a running app would stop answering.
    pub(super) async fn check_live_fields(
        &self,
        current: &AppEntry,
        request: &AppRequest,
    ) -> anyhow::Result<bool> {
        let mut live = current.spec.clone();
        live.apply_live_fields(&request.spec);
        if live == current.spec {
            return Ok(false);
        }
        let app = LiveApp {
            id: current.id,
            name: request.name.as_str(),
            spec: &live,
            // The check does not reach the container, so its port stands for the published one.
            host_ports: vec![live.port.into()],
        };
        if let Some(proxy) = proxy::app_proxy(&app, &self.config)? {
            self.check_proxy(proxy).await?;
        }
        Ok(true)
    }

    async fn check_proxy(&self, proxy: DiscoveredProxy) -> anyhow::Result<()> {
        let (reply, answer) = oneshot::channel();
        let command = ServerCommand::CheckDiscoveredProxy {
            proxy: Box::new(proxy),
            reply,
        };
        self.deliver(command)
            .await
            .map_err(|_| Error::FailedToInvokeRpc)?;
        let accepted = tokio::time::timeout(COMMAND_TIMEOUT, answer)
            .await
            .map_err(|_| Error::FailedToInvokeRpc)?
            .map_err(|_| Error::FailedToInvokeRpc)?;
        Ok(accepted.map_err(|reason| Error::InvalidContainerSpec { reason })?)
    }

    /// Sends the host ports of the local target to the server and those of each agent target to
    /// its agent, when they changed. Returns false when the server stopped or the platform closed.
    async fn publish_host_ports(&self) -> bool {
        let deployments = match self.store.running_deployments().await {
            Ok(deployments) => deployments,
            Err(err) => {
                tracing::error!(%err, "cannot read the host ports of the running apps");
                return true;
            }
        };
        let ports = host_ports_by_target(&deployments);
        self.sync_agent_firewalls(&ports).await;
        let local = local_ports(&ports);
        let mut sent = self.sent_host_ports.lock().await;
        if *sent == local {
            return true;
        }
        let ports = local.clone();
        match self.deliver(ServerCommand::SetAppHostPorts { ports }).await {
            Ok(()) => {
                *sent = local;
                true
            }
            Err(err) => is_stalled(&err),
        }
    }

    /// Whether r3v3rs3 manages the host firewalls of the agent targets.
    pub fn firewall_enabled(&self) -> bool {
        self.firewall_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Follows `[firewall] enabled`; the next read updates the agent hosts.
    pub fn set_firewall_enabled(&self, enabled: bool) {
        self.firewall_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sends each agent target whose wanted firewall changed its ports. A failed agent keeps
    /// its old entry, so the next read tries again.
    async fn sync_agent_firewalls(&self, ports: &TargetPorts) {
        let enabled = self.firewall_enabled();
        let mut sent = self.agent_firewalls.lock().await;
        let targets: BTreeSet<ShortId> = ports
            .keys()
            .chain(sent.keys())
            .copied()
            .filter(|target| !is_local(*target))
            .collect();
        for target in targets {
            let wanted = AgentFirewall {
                enabled,
                ports: ports.get(&target).cloned().unwrap_or_default(),
            };
            let previous = sent.get(&target);
            if !needs_update(previous, &wanted) {
                sent.insert(target, wanted);
                continue;
            }
            let remote = RemoteRuntime::new(target, self.agents.clone(), self.forwarders.clone());
            let list = wanted.ports.iter().copied().collect();
            match remote.set_firewall(enabled, list).await {
                Ok(()) => {
                    sent.insert(target, wanted);
                }
                Err(err) => tracing::warn!(%target, %err, "cannot update the agent firewall"),
            }
        }
    }

    pub(super) async fn read_proxies(&self) -> anyhow::Result<Published> {
        let mut proxies = Vec::new();
        let mut issues = Vec::new();
        for deployment in self.store.running_deployments().await? {
            if deployment.stopped {
                proxies.extend(proxy::stopped_app_proxy(
                    deployment.app,
                    deployment.app_name.as_str(),
                    &deployment.spec,
                    &self.config,
                ));
                continue;
            }
            let (host_ports, app_issues) = self.deployment_ports(&deployment).await?;
            issues.extend(app_issues);
            if !host_ports.is_empty() {
                let app = LiveApp {
                    id: deployment.app,
                    name: deployment.app_name.as_str(),
                    spec: &deployment.spec,
                    host_ports,
                };
                proxies.extend(proxy::app_proxy(&app, &self.config)?);
            }
        }
        Ok((proxies, issues))
    }

    async fn deployment_ports(
        &self,
        deployment: &RunningDeployment,
    ) -> anyhow::Result<(Vec<HostServer>, Vec<DiscoveryIssue>)> {
        let mut host_ports = Vec::new();
        let mut issues = Vec::new();
        let targets = self.store.targets().await.unwrap_or_default();
        let drained: std::collections::HashSet<_> =
            targets.iter().filter(|t| t.drained).map(|t| t.id).collect();
        let regions: std::collections::HashMap<_, _> = targets
            .iter()
            .filter_map(|t| t.region.as_ref().map(|r| (t.id, r.clone())))
            .collect();
        for target in deployment.spec.targets_or_default(deployment.target) {
            if drained.contains(&target) {
                continue;
            }
            let weight = self.target_weight(target);
            let region = regions.get(&target).cloned();
            match self.published_port(deployment, target).await? {
                Ok(port) => host_ports.push(HostServer::with_region(port, weight, region)),
                Err(message) => issues.push(DiscoveryIssue {
                    resource: deployment.app_name.to_string(),
                    message,
                }),
            }
        }
        Ok((host_ports, issues))
    }

    fn target_weight(&self, target: ShortId) -> u16 {
        if is_local(target) {
            return AgentLinkQuality::Excellent.default_weight();
        }
        self.agents
            .status(target)
            .map_or(AgentLinkQuality::Offline.default_weight(), |status| {
                status.quality.default_weight()
            })
    }

    /// The port of 127.0.0.1 that reaches the app port of a running deployment, or the reason why
    /// the container has none.
    async fn published_port(
        &self,
        deployment: &RunningDeployment,
        target: ShortId,
    ) -> anyhow::Result<Result<u16, String>> {
        let name = proxy::container_name(deployment.app, deployment.id)?;
        let port = deployment.spec.port;
        let info = match self.runtime(target).inspect_container(&name).await {
            Ok(info) => info,
            // The app of an unreachable agent keeps its route, and its forwarder closes every
            // connection until the agent is back, so the proxy answers 502.
            Err(err) if !is_local(target) => {
                let key = ForwardKey {
                    target,
                    container: name,
                    port,
                };
                return Ok(self.forwarders.existing(&key).ok_or(format!("{err:#}")));
            }
            Err(err) => return Err(err),
        };
        Ok(match info {
            Some(info) if info.running => info
                .port_on_host(port)
                .ok_or_else(|| format!("the container {name} does not publish port {port}")),
            Some(_) => Err(format!("the container {name} is not running")),
            None => Err(format!("the container {name} does not exist")),
        })
    }
}

/// Sends the proxies at the start and after each interval, until the platform or the server stops.
pub async fn refresh(platform: Weak<Platform>) {
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    loop {
        let cancel = match platform.upgrade() {
            Some(p) => p.shutdown_token().clone(),
            None => return,
        };
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = interval.tick() => {}
        }
        let Some(platform) = platform.upgrade() else {
            return;
        };
        let round = async {
            if let Err(err) = platform.keep_stopped_apps_down().await {
                tracing::error!(error = %format!("{err:#}"), "cannot read the stopped apps");
            }
            platform.publish().await
        };
        if cancel.run_until_cancelled(round).await != Some(true) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::FakeRuntime;
    use super::super::store::NewDeployment;
    use super::super::tests::{platform_with, request};
    use super::*;
    use crate::discovery::DiscoverySnapshot;
    use anyhow::Context as _;
    use r3v3rs3_api::container::ContainerName;
    use r3v3rs3_api::discovery::DiscoveryState;
    use r3v3rs3_api::platform::{DeploymentTrigger, PlatformConfig};
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct Setup {
        platform: Platform,
        runtime: Arc<FakeRuntime>,
        commands: mpsc::Receiver<ServerCommand>,
        _dir: super::super::tests::TempDir,
    }

    async fn setup() -> anyhow::Result<Setup> {
        let config = PlatformConfig {
            proxy_ports: vec!["http".into()],
            ..Default::default()
        };
        let (command, commands) = mpsc::channel(1);
        let (platform, runtime, dir) = platform_with(&config, command).await?;
        Ok(Setup {
            platform,
            runtime,
            commands,
            _dir: dir,
        })
    }

    /// Adds an app with a domain and a running deployment, and returns its container name.
    async fn deploy(platform: &Platform, name: &str) -> anyhow::Result<ContainerName> {
        let mut app = request(name);
        app.spec.domains = vec![format!("{name}.example.com").parse()?];
        let app = platform.add_app(app, 1).await?;
        let mut deployment =
            NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        let id = deployment.id;
        deployment.started_at = 2;
        platform.store.insert_deployment(&deployment).await?;
        platform.store.finish_deployment(app.id, id, 3).await?;
        proxy::container_name(app.id, id)
    }

    fn take(commands: &mut mpsc::Receiver<ServerCommand>) -> Option<DiscoverySnapshot> {
        match commands.try_recv() {
            Ok(ServerCommand::SetDiscovery { snapshot }) => Some(snapshot),
            _ => None,
        }
    }

    fn resources(snapshot: &DiscoverySnapshot) -> Vec<String> {
        snapshot
            .proxies
            .iter()
            .flatten()
            .map(|proxy| proxy.source.resource.clone())
            .collect()
    }

    /// The requirement: after a restart of the platform the server uses the lists of the new one.
    /// A job of the closed platform that ends late must not send its old lists over them.
    #[tokio::test]
    async fn a_closed_platform_sends_no_list() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        setup.platform.close().await;
        assert!(!setup.platform.publish().await);
        assert!(setup.commands.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_running_container_gets_a_proxy_and_a_missing_one_an_issue() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        let blog = deploy(&setup.platform, "blog").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        setup.runtime.set(&blog, false, &[]);

        assert!(setup.platform.publish().await);
        let snapshot = take(&mut setup.commands).expect("a snapshot");
        assert_eq!(snapshot.state, DiscoveryState::Running);
        assert_eq!(resources(&snapshot), ["shop"]);
        let proxy = &snapshot.proxies.as_ref().unwrap()[0];
        assert_eq!(proxy.definition.ports, ["http"]);
        assert_eq!(
            crate::discovery::first_route_servers(proxy),
            ["http://127.0.0.1:49153/"]
        );
        let issues = snapshot
            .issues
            .iter()
            .map(|issue| issue.resource.as_str())
            .collect::<Vec<_>>();
        assert_eq!(issues, ["blog"]);

        // An unchanged read sends nothing.
        assert!(setup.platform.publish().await);
        assert!(take(&mut setup.commands).is_none());

        // A new published port is sent.
        setup.runtime.set(&blog, true, &[(80, 49154)]);
        assert!(setup.platform.publish().await);
        let snapshot = take(&mut setup.commands).expect("a snapshot");
        assert_eq!(resources(&snapshot), ["blog", "shop"]);
        assert!(snapshot.issues.is_empty());
        Ok(())
    }

    /// Runs a server that answers every proxy check with `refusal`, or accepts the proxy without
    /// one, and passes on the snapshots it gets.
    fn serve(
        mut commands: mpsc::Receiver<ServerCommand>,
        refusal: Option<&'static str>,
    ) -> mpsc::UnboundedReceiver<DiscoverySnapshot> {
        let (snapshots, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                match command {
                    ServerCommand::SetDiscovery { snapshot } => {
                        snapshots.send(snapshot).expect("the test reads snapshots");
                    }
                    ServerCommand::CheckDiscoveredProxy { reply, .. } => {
                        let answer = refusal.map_or(Ok(()), |reason| Err(reason.to_string()));
                        reply.send(answer).expect("the platform waits");
                    }
                    other => panic!("unexpected command: {other:?}"),
                }
            }
        });
        received
    }

    /// The only proxy of the next snapshot.
    async fn next_proxy(
        snapshots: &mut mpsc::UnboundedReceiver<DiscoverySnapshot>,
    ) -> anyhow::Result<DiscoveredProxy> {
        let snapshot = tokio::time::timeout(Duration::from_secs(5), snapshots.recv())
            .await
            .context("no snapshot was sent")?
            .context("the server stopped")?;
        let mut proxies = snapshot.proxies.context("a failed read")?;
        anyhow::ensure!(proxies.len() == 1, "{} proxies", proxies.len());
        Ok(proxies.remove(0))
    }

    fn http(proxy: &DiscoveredProxy) -> &r3v3rs3_api::proxy::HttpProxy {
        match &proxy.definition.kind {
            r3v3rs3_api::proxy::ProxyKind::Http(http) => http,
            _ => panic!("not an HTTP proxy"),
        }
    }

    /// The only app of the platform with the request that saves it unchanged.
    async fn saved(platform: &Platform) -> anyhow::Result<(ShortId, AppRequest)> {
        let app = platform.apps().await?.pop().context("no app")?;
        let request = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        Ok((app.id, request))
    }

    /// The request of the user: the settings of an app that concern only its proxy apply when
    /// they are saved, without a deployment.
    #[tokio::test]
    async fn a_saved_domain_and_timeout_apply_without_a_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        let mut snapshots = serve(setup.commands, None);

        let (id, mut change) = saved(&setup.platform).await?;
        change.spec.domains = vec!["new.example.com".parse()?];
        change.spec.request_timeout = Some(Duration::from_secs(300));
        setup.platform.update_app(id, change, 5).await?;

        let proxy = next_proxy(&mut snapshots).await?;
        assert_eq!(http(&proxy).vhosts, ["new.example.com".parse()?]);
        assert_eq!(http(&proxy).timeouts.request, Duration::from_secs(300));
        Ok(())
    }

    /// The request of the user: a setting of the container waits for the deployment. The proxy
    /// must keep the port that the running container publishes and the health check path that
    /// its image serves, or a save would take the app off the air.
    #[tokio::test]
    async fn a_saved_container_setting_waits_for_the_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        let mut snapshots = serve(setup.commands, None);

        let (id, mut change) = saved(&setup.platform).await?;
        change.spec.domains = vec!["new.example.com".parse()?];
        change.spec.port = 8080;
        change.spec.health_check_path = Some("/only-in-the-new-image".into());
        setup.platform.update_app(id, change, 5).await?;

        let proxy = next_proxy(&mut snapshots).await?;
        assert_eq!(http(&proxy).vhosts, ["new.example.com".parse()?]);
        assert_eq!(
            crate::discovery::first_route_servers(&proxy),
            ["http://127.0.0.1:49153/"]
        );
        assert_eq!(http(&proxy).health_check.path, "");
        Ok(())
    }

    /// The server drops a proxy it cannot take, and the domains of the app would stop
    /// answering. So a save that leads to one is refused, and nothing changes.
    #[tokio::test]
    async fn a_setting_the_server_refuses_is_not_saved() -> anyhow::Result<()> {
        let setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        let mut snapshots = serve(setup.commands, Some("port not found: nowhere"));
        assert!(setup.platform.publish().await);
        next_proxy(&mut snapshots).await?;

        let (id, before) = saved(&setup.platform).await?;
        let mut change = before.clone();
        change.spec.ports = vec!["nowhere".into()];
        let refused = setup.platform.update_app(id, change, 5).await;
        let err = refused.expect_err("the save passed").downcast::<Error>()?;
        assert!(
            matches!(&err, Error::InvalidContainerSpec { reason } if reason.contains("nowhere")),
            "{err:?}"
        );
        assert_eq!(saved(&setup.platform).await?.1.spec, before.spec);

        // The next read finds the proxy that is live already, so it sends nothing.
        assert!(setup.platform.publish().await);
        assert!(snapshots.try_recv().is_err(), "the proxy changed");
        Ok(())
    }

    /// A stopped app takes a new domain at once too, and the domain answers the 503 page of a
    /// stopped app instead of reaching a container that does not run.
    #[tokio::test]
    async fn a_domain_saved_for_a_stopped_app_answers_503() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup.platform, "shop").await?;
        let mut snapshots = serve(setup.commands, None);
        let (id, mut change) = saved(&setup.platform).await?;
        assert!(setup.platform.store.set_app_stopped(id, true).await?);

        change.spec.domains = vec!["new.example.com".parse()?];
        setup.platform.update_app(id, change, 5).await?;

        let proxy = next_proxy(&mut snapshots).await?;
        assert_eq!(http(&proxy).vhosts, ["new.example.com".parse()?]);
        assert!(http(&proxy).maintenance.enabled);
        assert!(crate::discovery::first_route_servers(&proxy).is_empty());
        Ok(())
    }

    /// A running app with host ports makes the server open them; an unchanged read sends no
    /// second update, and an app that no longer runs closes them again.
    #[tokio::test]
    async fn the_host_ports_of_running_local_apps_reach_the_server() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let app = run_turn_server(&setup.platform).await?;

        assert!(setup.platform.publish_host_ports().await);
        assert_eq!(
            sent_ports(&mut setup.commands)?,
            ["udp/3478", "udp/49160-49240"]
        );

        assert!(setup.platform.publish_host_ports().await);
        assert!(setup.commands.try_recv().is_err(), "an unchanged read sent");

        assert!(setup.platform.store.delete_app(app).await?);
        assert!(setup.platform.publish_host_ports().await);
        assert!(sent_ports(&mut setup.commands)?.is_empty());
        Ok(())
    }

    /// Adds an app with two host ports and a running deployment on the local target.
    async fn run_turn_server(platform: &Platform) -> anyhow::Result<ShortId> {
        let mut app = request("turn");
        app.spec.host_ports = vec!["udp/3478".parse()?, "udp/49160-49240".parse()?];
        let app = platform.add_app(app, 1).await?;
        let mut deployment =
            NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        let id = deployment.id;
        deployment.started_at = 2;
        platform.store.insert_deployment(&deployment).await?;
        platform.store.finish_deployment(app.id, id, 3).await?;
        Ok(app.id)
    }

    /// The host ports of the next command, which must be a host port update.
    fn sent_ports(commands: &mut mpsc::Receiver<ServerCommand>) -> anyhow::Result<Vec<String>> {
        match commands.try_recv() {
            Ok(ServerCommand::SetAppHostPorts { ports }) => {
                Ok(ports.iter().map(ToString::to_string).collect())
            }
            other => anyhow::bail!("expected the host ports, got {other:?}"),
        }
    }

    /// An agent gets a message only when its wanted firewall changes; an agent without a table
    /// needs no removal while the firewall is off, but one with a table must lose it.
    #[test]
    fn an_agent_is_updated_only_when_its_firewall_changes() -> anyhow::Result<()> {
        let open = |enabled, ports: &[&str]| -> anyhow::Result<AgentFirewall> {
            Ok(AgentFirewall {
                enabled,
                ports: ports.iter().map(|p| p.parse()).collect::<Result<_, _>>()?,
            })
        };
        assert!(!needs_update(None, &open(false, &[])?));
        assert!(needs_update(None, &open(true, &[])?));
        let current = open(true, &["udp/3478"])?;
        assert!(!needs_update(Some(&current), &current));
        assert!(needs_update(Some(&current), &open(true, &["udp/3479"])?));
        assert!(needs_update(Some(&current), &open(false, &["udp/3478"])?));
        Ok(())
    }

    /// An app on an agent target needs its ports open on the agent host, not on this server.
    #[test]
    fn host_ports_belong_to_the_targets_that_run_the_app() -> anyhow::Result<()> {
        let agent: ShortId = "abc-def".parse()?;
        let mut spec = request("turn").spec;
        spec.host_ports = vec!["udp/3478".parse()?];
        let running = |target| RunningDeployment {
            id: ShortId::default(),
            app: ShortId::default(),
            target,
            app_name: "turn".parse().unwrap(),
            spec: spec.clone(),
            stopped: false,
        };
        let ports = host_ports_by_target(&[running(agent)]);
        assert_eq!(ports.keys().collect::<Vec<_>>(), [&agent]);
        assert!(local_ports(&ports).is_empty(), "an agent port opened here");
        let local_target: ShortId = r3v3rs3_api::platform::LOCAL_TARGET.parse()?;
        let local = host_ports_by_target(&[running(local_target), running(agent)]);
        assert_eq!(local_ports(&local), [spec.host_ports[0]]);
        let mut plain = running(agent);
        plain.spec.host_ports.clear();
        assert!(host_ports_by_target(&[plain]).is_empty());
        Ok(())
    }

    /// Source: a firewall opens only what is in use (least privilege). A stopped app runs no
    /// container, so another process that takes its port must not be reachable through it.
    #[test]
    fn a_stopped_app_keeps_no_host_port_open() -> anyhow::Result<()> {
        let local: ShortId = r3v3rs3_api::platform::LOCAL_TARGET.parse()?;
        let agent: ShortId = "abc-def".parse()?;
        let deployment = |name: &str, port: &str, target, stopped| -> anyhow::Result<_> {
            let mut spec = request(name).spec;
            spec.host_ports = vec![port.parse()?];
            Ok(RunningDeployment {
                id: ShortId::default(),
                app: ShortId::default(),
                target,
                app_name: name.parse()?,
                spec,
                stopped,
            })
        };
        let ports = host_ports_by_target(&[
            deployment("turn", "udp/3478", local, true)?,
            deployment("relay", "udp/3479", agent, true)?,
            deployment("game", "udp/3480", local, false)?,
        ]);
        assert_eq!(local_ports(&ports), ["udp/3480".parse()?]);
        assert!(!ports.contains_key(&agent), "{ports:?}");
        Ok(())
    }

    /// Longer than a request may wait for a server loop that hangs.
    const STALLED_LIMIT: Duration = Duration::from_secs(20);

    /// The requirement: a server loop that hangs must not hold the save of an app for ever, and
    /// a save that the server did not check must change nothing.
    #[tokio::test]
    async fn a_save_does_not_wait_for_ever_for_a_stalled_server() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup.platform, "shop").await?;
        let (id, before) = saved(&setup.platform).await?;
        let mut change = before.clone();
        change.spec.domains = vec!["new.example.com".parse()?];

        let save = setup.platform.update_app(id, change, 5);
        let refused = tokio::time::timeout(STALLED_LIMIT, save).await?;
        let err = refused.expect_err("the save passed").downcast::<Error>()?;
        assert!(matches!(err, Error::FailedToInvokeRpc), "{err:?}");
        assert_eq!(saved(&setup.platform).await?.1.spec, before.spec);
        Ok(())
    }

    /// The requirement: proxies that a hanging server loop did not take are not lost. The next
    /// read sends them.
    #[tokio::test]
    async fn proxies_that_a_stalled_server_did_not_take_are_sent_again() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        // The first snapshot fills the channel, because nothing reads it.
        assert!(setup.platform.publish().await);

        setup.runtime.set(&shop, true, &[(80, 49154)]);
        let publish = setup.platform.publish();
        assert!(tokio::time::timeout(STALLED_LIMIT, publish).await?);

        assert!(take(&mut setup.commands).is_some());
        assert!(take(&mut setup.commands).is_none());
        assert!(setup.platform.publish().await);
        let snapshot = take(&mut setup.commands).expect("the lost snapshot");
        let proxy = &snapshot.proxies.as_ref().context("a failed read")?[0];
        assert_eq!(
            crate::discovery::first_route_servers(proxy),
            ["http://127.0.0.1:49154/"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_proxies_and_the_next_read_sends_them() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let shop = deploy(&setup.platform, "shop").await?;
        setup.runtime.set(&shop, true, &[(80, 49153)]);
        assert!(setup.platform.publish().await);
        assert!(take(&mut setup.commands).is_some());

        setup.runtime.state().broken = true;
        assert!(setup.platform.publish().await);
        let snapshot = take(&mut setup.commands).expect("an error snapshot");
        assert_eq!(snapshot.state, DiscoveryState::Error);
        assert!(snapshot.proxies.is_none());

        setup.runtime.state().broken = false;
        assert!(setup.platform.publish().await);
        let snapshot = take(&mut setup.commands).expect("a snapshot");
        assert_eq!(resources(&snapshot), ["shop"]);

        // The server stopped.
        drop(setup.commands);
        setup.runtime.set(&shop, true, &[(80, 49155)]);
        assert!(!setup.platform.publish().await);
        Ok(())
    }
}
