//! The deployment of an app on an agent target, with an agent in memory.

use super::Platform;
use super::fake::{COMMIT, FakeFetcher, FakeRuntime};
use super::tests::{TempDir, api_error, platform_with, request};
use crate::agent::forward::ForwardKey;
use crate::agent::testing::TestAgent;
use crate::command::ServerCommand;
use anyhow::{Context as _, bail};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppEntry, AppRequest, AppSource, DeploymentEntry, DeploymentStatus, DeploymentTrigger,
    LOCAL_TARGET, PlatformConfig,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

struct Setup {
    platform: Arc<Platform>,
    local: Arc<FakeRuntime>,
    agent: TestAgent,
    app: AppEntry,
    commands: mpsc::Receiver<ServerCommand>,
    _dir: TempDir,
}

/// An app server on 127.0.0.1 of the agent host that answers every request with 200.
async fn app_server() -> anyhow::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            });
        }
    });
    Ok(port)
}

/// A platform with the agent target `edge`, its connected agent and the image app `shop` on it.
async fn setup() -> anyhow::Result<Setup> {
    setup_with(request("shop")).await
}

/// A platform with the agent target `edge`, its connected agent and the app of `shop` on it.
async fn setup_with(mut shop: AppRequest) -> anyhow::Result<Setup> {
    let config = PlatformConfig {
        proxy_ports: vec!["http".into()],
        ..Default::default()
    };
    // Each deployment sends a snapshot and two notifications, and the tests read them later.
    let (command, commands) = mpsc::channel(64);
    let (mut platform, local, dir) = platform_with(&config, command).await?;
    platform.fetcher = Arc::new(FakeFetcher::default());
    let edge: ShortId = "fzn-txd".parse()?;
    platform
        .store
        .add_agent_target(edge, ("edge", None), "hash", 1)
        .await?;
    let agent = TestAgent::connect(&platform.agents, edge);
    agent.runtime.state().host_port = app_server().await?;
    shop.target = edge;
    shop.spec.domains = vec!["shop.example.com".parse()?];
    shop.spec.health_check_path = Some("/healthz".into());
    let app = platform.add_app(shop, 1).await?;
    Ok(Setup {
        platform: Arc::new(platform),
        local,
        agent,
        app,
        commands,
        _dir: dir,
    })
}

async fn deploy(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
    let entry = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    for _ in 0..500 {
        if !setup.platform.busy_apps().contains(&setup.app.id) {
            return setup.platform.deployment(entry.id).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the deployment {} did not end", entry.id)
}

/// The port of the first route server of the last proxy snapshot. The notifications between the
/// snapshots do not matter here.
pub(super) fn route_port(commands: &mut mpsc::Receiver<ServerCommand>) -> anyhow::Result<u16> {
    let mut last = None;
    while let Ok(command) = commands.try_recv() {
        if let ServerCommand::SetDiscovery { snapshot } = command {
            last = Some(snapshot);
        }
    }
    let snapshot = last.context("no snapshot")?;
    let proxies = snapshot.proxies.context("proxies")?;
    let servers = crate::discovery::first_route_servers(proxies.first().context("proxy")?);
    let server = servers.first().context("server")?;
    let port = server
        .trim_start_matches("http://127.0.0.1:")
        .trim_end_matches('/');
    Ok(port.parse()?)
}

async fn get(port: u16) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: shop.example.com\r\nConnection: close\r\n\r\n")
        .await?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await?;
    Ok(answer)
}

#[tokio::test]
async fn an_app_on_an_agent_runs_there_and_serves_through_a_forwarder() -> anyhow::Result<()> {
    let mut setup = setup().await?;
    let deployment = deploy(&setup).await?;
    assert_eq!(
        deployment.status,
        DeploymentStatus::Running,
        "{deployment:?}"
    );
    let container = format!("r3v3rs3-{}-{}", setup.app.id, deployment.id);
    assert_eq!(
        setup.agent.runtime.names(),
        std::slice::from_ref(&container)
    );
    assert!(setup.local.names().is_empty());

    assert!(setup.platform.publish().await);
    let port = route_port(&mut setup.commands)?;
    assert_ne!(port, setup.agent.runtime.state().host_port);
    assert!(get(port).await?.starts_with("HTTP/1.1 200"));

    let log = setup.platform.app_log(setup.app.id, 10, None).await?;
    assert_eq!(log.log, format!("the log of {container}\n"));
    Ok(())
}

#[tokio::test]
async fn an_offline_agent_keeps_the_route_and_fails_new_deployments() -> anyhow::Result<()> {
    let mut setup = setup().await?;
    deploy(&setup).await?;
    assert!(setup.platform.publish().await);
    let port = route_port(&mut setup.commands)?;
    setup.agent.stop().await;

    // The snapshot does not change, and the forwarder closes every connection.
    assert!(setup.platform.publish().await);
    assert!(setup.commands.try_recv().is_err());
    // The forwarder closes the connection, which the client can see as a reset.
    let answer = get(port).await;
    assert!(answer.as_ref().map_or(true, String::is_empty), "{answer:?}");

    let err = setup
        .platform
        .app_log(setup.app.id, 10, None)
        .await
        .unwrap_err();
    assert!(matches!(api_error(err), Error::AgentOffline { .. }));
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    let message = failed.message.context("message")?;
    assert!(message.contains("not connected"), "{message}");
    Ok(())
}

/// Adds the connected agent target `west` and deploys the app of the setup on its own target
/// and on `west`. Returns the agent of `west` and the request that stored the two targets.
async fn deploy_on_two_targets(setup: &Setup) -> anyhow::Result<(TestAgent, AppRequest)> {
    let west: ShortId = "bcd-fgh".parse()?;
    let store = &setup.platform.store;
    store
        .add_agent_target(west, ("west", None), "hash-west", 1)
        .await?;
    let agent = TestAgent::connect(&setup.platform.agents, west);
    agent.runtime.state().host_port = app_server().await?;
    let mut both = AppRequest {
        name: setup.app.name.clone(),
        target: setup.app.target,
        spec: setup.app.spec.clone(),
    };
    both.spec.targets = vec![setup.app.target, west];
    let id = setup.app.id;
    setup.platform.update_app(id, both.clone(), 2).await?;
    let deployment = deploy(setup).await?;
    assert_eq!(
        deployment.status,
        DeploymentStatus::Running,
        "{deployment:?}"
    );
    assert_eq!(agent.runtime.names().len(), 1);
    Ok((agent, both))
}

/// The containers of an app must not stay on a target that left its `targets` list. They run
/// there until the next deployment, so the target counts as in use until then, and that
/// deployment removes them.
#[tokio::test]
async fn the_next_deployment_removes_the_app_from_a_target_that_left_its_list() -> anyhow::Result<()>
{
    let setup = setup().await?;
    let (west, mut request) = deploy_on_two_targets(&setup).await?;
    let west_id = request.spec.targets[1];
    request.spec.targets = Vec::new();
    let id = setup.app.id;
    setup.platform.update_app(id, request, 3).await?;
    assert_eq!(west.runtime.names().len(), 1);
    let in_use = setup.platform.delete_target(west_id).await;
    assert!(matches!(
        api_error(in_use.unwrap_err()),
        Error::TargetInUse { .. }
    ));

    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Running, "{second:?}");
    assert!(west.runtime.names().is_empty());
    let container = format!("r3v3rs3-{id}-{}", second.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    assert_eq!(setup.platform.delete_target(west_id).await?.name, "west");
    Ok(())
}

/// A Compose app leaves a target like an image app: its project goes down there and its files
/// go from that agent. The checkout of the server must stay, because the other target of the
/// app runs from it.
#[tokio::test]
async fn a_compose_app_leaves_a_target_and_keeps_the_checkout_of_the_server() -> anyhow::Result<()>
{
    let setup = setup_with(compose_request()?).await?;
    let (west, mut request) = deploy_on_two_targets(&setup).await?;
    request.spec.targets = Vec::new();
    let id = setup.app.id;
    setup.platform.update_app(id, request, 3).await?;
    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Running, "{second:?}");
    let calls = west.compose.state().calls.clone();
    assert_eq!(calls.last(), Some(&format!("down r3v3rs3-{id}")));
    assert!(!west.dir.join(id.to_string()).exists());
    let app_dir = setup.platform.compose_dir.join(id.to_string());
    assert!(app_dir.join(second.id.to_string()).is_dir());
    let container = format!("r3v3rs3-{id}-{}", second.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    Ok(())
}

/// The deletion of an app must leave no container on any target, also not on a target that
/// left the `targets` list after the last deployment.
#[tokio::test]
async fn a_deleted_app_leaves_nothing_on_a_target_that_left_its_list() -> anyhow::Result<()> {
    let setup = setup().await?;
    let (west, mut request) = deploy_on_two_targets(&setup).await?;
    request.spec.targets = Vec::new();
    let id = setup.app.id;
    setup.platform.update_app(id, request, 3).await?;
    setup.platform.delete_app(id).await?;
    assert!(west.runtime.names().is_empty());
    assert!(setup.agent.runtime.names().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_deleted_app_leaves_nothing_on_the_agent() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let key = ForwardKey {
        target: setup.app.target,
        container: format!("r3v3rs3-{}-{}", setup.app.id, deployment.id).parse()?,
        port: setup.app.spec.port,
    };
    assert!(setup.platform.forwarders.existing(&key).is_some());

    // The containers stay on the target of their deployments.
    let mut moved = request("shop");
    moved.target = LOCAL_TARGET.parse()?;
    let err = setup.platform.update_app(setup.app.id, moved, 2).await;
    assert!(matches!(
        api_error(err.unwrap_err()),
        Error::AppTargetFixed { .. }
    ));

    setup.platform.delete_app(setup.app.id).await?;
    assert!(setup.agent.runtime.names().is_empty());
    // Only the shared network of the target stays.
    let networks = setup.agent.runtime.state().networks.clone();
    assert_eq!(
        networks.into_iter().collect::<Vec<_>>(),
        [crate::platform::deploy::SHARED_NETWORK.to_string()]
    );
    assert_eq!(setup.platform.forwarders.existing(&key), None);
    Ok(())
}

#[tokio::test]
async fn a_rollback_on_an_agent_starts_the_old_image_there() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;
    deploy(&setup).await?;
    let rollback = setup.platform.rollback(first.id, "bob").await?;
    for _ in 0..500 {
        if !setup.platform.busy_apps().contains(&setup.app.id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rollback = setup.platform.deployment(rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running, "{rollback:?}");
    assert_eq!(rollback.image_digest, first.image_digest);
    let container = format!("r3v3rs3-{}-{}", setup.app.id, rollback.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    Ok(())
}

fn compose_request() -> anyhow::Result<AppRequest> {
    let mut stack = request("stack");
    stack.spec.source = AppSource::Compose {
        connection: None,
        repository: Some("https://git.example.com/team/stack.git".parse()?),
        branch: "release".parse()?,
        file: None,
        service: "web".parse()?,
        compose_yaml: None,
    };
    Ok(stack)
}

#[tokio::test]
async fn a_compose_app_on_an_agent_runs_from_its_files_there() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
    assert_eq!(first.commit_sha.as_deref(), Some(COMMIT));
    let project = format!("r3v3rs3-{}", setup.app.id);
    let calls = [format!("config {project}"), format!("up {project}")];
    assert_eq!(setup.agent.compose.state().calls, calls);
    let container = format!("r3v3rs3-{}-{}", setup.app.id, first.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    let app_dir = setup.agent.dir.join(setup.app.id.to_string());
    let first_dir = app_dir.join(first.id.to_string());
    assert!(first_dir.join("src/compose.yaml").is_file());
    assert!(first_dir.join(super::compose::OVERRIDE_FILE).is_file());

    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Running, "{second:?}");
    assert!(!first_dir.exists());
    assert!(app_dir.join(second.id.to_string()).is_dir());

    setup.platform.delete_app(setup.app.id).await?;
    let calls = setup.agent.compose.state().calls.clone();
    assert_eq!(calls.last(), Some(&format!("down {project}")));
    assert!(!app_dir.exists());
    let master_dir = setup.platform.compose_dir.join(setup.app.id.to_string());
    assert!(!master_dir.exists());
    Ok(())
}

/// The pre-deploy command of a Compose app on an agent target runs on the agent, where the
/// services run, before `up`. An app without the command sends no such request, so it deploys
/// on an agent that does not know the request (the test above).
#[tokio::test]
async fn a_compose_app_on_an_agent_runs_its_pre_deploy_command_there() -> anyhow::Result<()> {
    let setup = setup_with(compose_request_with_hook()?).await?;
    let entry = deploy(&setup).await?;
    assert_eq!(entry.status, DeploymentStatus::Running, "{entry:?}");
    let project = format!("r3v3rs3-{}", setup.app.id);
    let calls = ["config", "run", "up"].map(|call| format!("{call} {project}"));
    let compose = setup.agent.compose.state();
    assert_eq!(compose.calls, calls);
    let hook = format!("r3v3rs3-hook-{}-{}", setup.app.id, entry.id);
    assert_eq!(compose.runs, [format!("web {hook} bin/migrate --force")]);
    Ok(())
}

/// The Compose app of `compose_request` with a pre-deploy command.
fn compose_request_with_hook() -> anyhow::Result<AppRequest> {
    let mut stack = compose_request()?;
    stack.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
        pre_deploy: Some("bin/migrate --force".into()),
        post_deploy: None,
    });
    Ok(stack)
}

/// A pre-deploy command such as a migration must run once for a deployment, not once for each
/// target: the app with two targets runs it on its first target only.
#[tokio::test]
async fn a_compose_pre_deploy_command_runs_only_on_the_first_target() -> anyhow::Result<()> {
    let setup = setup_with(compose_request_with_hook()?).await?;
    let (west, _) = deploy_on_two_targets(&setup).await?;
    let project = format!("r3v3rs3-{}", setup.app.id);
    let first = ["config", "run", "up"].map(|call| format!("{call} {project}"));
    assert_eq!(setup.agent.compose.state().calls, first);
    let other = ["config", "up"].map(|call| format!("{call} {project}"));
    assert_eq!(west.compose.state().calls, other);
    Ok(())
}

/// An agent runs the pre-deploy command to its end. A deployment that was cancelled in that
/// time must not start its services after it: the only `up` calls are the one of the first
/// deployment and the one that starts the services of that deployment again.
#[tokio::test]
async fn a_cancel_during_the_pre_deploy_command_on_an_agent_starts_no_new_services()
-> anyhow::Result<()> {
    let setup = setup_with(compose_request_with_hook()?).await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
    let delay = Duration::from_millis(500);
    setup.agent.compose.state().run_delay = Some(delay);
    let (app, manual) = (setup.app.id, DeploymentTrigger::Manual);
    let second = setup.platform.deploy(app, "alice", manual).await?;
    for _ in 0..500 {
        if setup.agent.compose.state().runs.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(setup.agent.compose.state().runs.len(), 2);
    setup.platform.cancel_deployment(second.id, "bob").await?;
    for _ in 0..500 {
        if !setup.platform.busy_apps().contains(&app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!setup.platform.busy_apps().contains(&app));
    let calls = setup.agent.compose.state().calls.clone();
    let ups = calls.iter().filter(|call| call.starts_with("up ")).count();
    assert_eq!(ups, 2, "{calls:?}");
    let container = format!("r3v3rs3-{app}-{}", first.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    Ok(())
}

/// An agent runs a request to its end, also when the server does not wait for the answer. The
/// previous services must start after the cancelled `up` ended, or that `up` replaces them again.
#[tokio::test]
async fn a_cancel_waits_for_compose_up_on_an_agent() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");
    let delay = Duration::from_millis(500);
    setup.agent.compose.state().up_delay = Some(delay);
    let (app, manual) = (setup.app.id, DeploymentTrigger::Manual);
    let second = setup.platform.deploy(app, "alice", manual).await?;
    for _ in 0..500 {
        if setup.agent.runtime.names().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(setup.agent.runtime.names().is_empty());
    setup.platform.cancel_deployment(second.id, "bob").await?;
    for _ in 0..500 {
        if !setup.platform.busy_apps().contains(&app) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!setup.platform.busy_apps().contains(&app));
    // A cancelled `up` that still runs would end in this time.
    tokio::time::sleep(2 * delay).await;
    let container = format!("r3v3rs3-{app}-{}", first.id);
    assert_eq!(setup.agent.runtime.names(), [container]);
    Ok(())
}

#[tokio::test]
async fn a_git_app_on_an_agent_is_built_there() -> anyhow::Result<()> {
    let mut shop = request("shop");
    shop.spec.source = AppSource::Git {
        connection: None,
        repository: "https://git.example.com/team/shop.git".parse()?,
        branch: "main".parse()?,
        context: "app".parse()?,
        dockerfile: "Dockerfile".parse()?,
    };
    let setup = setup_with(shop).await?;
    let deployment = deploy(&setup).await?;
    assert_eq!(
        deployment.status,
        DeploymentStatus::Running,
        "{deployment:?}"
    );
    let builds = setup
        .agent
        .runtime
        .state()
        .builds
        .iter()
        .map(|build| build.tag.clone())
        .collect::<Vec<_>>();
    let tag = format!("r3v3rs3/{}:{}", setup.app.id, deployment.id);
    assert_eq!(builds, [tag]);
    assert!(setup.local.state().builds.is_empty());
    Ok(())
}

/// The platform-wide log vacuum covers every app of the platform (docs: "across the entire
/// platform"), so the rotated logs of an app on an agent go too, on the agent host, and a log
/// under the threshold stays.
#[tokio::test]
async fn the_platform_log_vacuum_reaches_the_apps_on_an_agent() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let name = super::proxy::container_name(setup.app.id, deployment.id)?;
    let sizes = |bytes: u64| {
        setup
            .agent
            .runtime
            .state()
            .log_sizes
            .insert(name.to_string(), bytes);
    };
    sizes(4096);
    let kept = setup.platform.vacuum_all_logs(Some(1)).await?;
    assert_eq!(kept.freed_bytes, 0);
    assert_eq!(setup.agent.runtime.state().log_sizes[name.as_str()], 4096);

    let vacuum = setup.platform.vacuum_all_logs(None).await?;
    assert_eq!(vacuum.freed_bytes, 4096);
    assert_eq!(setup.agent.runtime.state().log_sizes[name.as_str()], 0);
    Ok(())
}

/// An offline agent fails the vacuum of the platform with its error instead of a vacuum that
/// reports nothing freed.
#[tokio::test]
async fn the_log_vacuum_reports_an_offline_agent() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    setup.agent.stop().await;
    let err = setup.platform.vacuum_all_logs(None).await.unwrap_err();
    assert!(matches!(api_error(err), Error::AgentOffline { .. }));
    Ok(())
}

/// The prune cleans the host of the server and the host of each agent target. The agent host
/// gets the platform prune, which keeps what software outside the platform owns.
#[tokio::test]
async fn the_prune_cleans_the_agent_hosts_within_the_platform() -> anyhow::Result<()> {
    let setup = setup().await?;
    let result = setup.platform.run_prune().await?;
    assert_eq!(setup.local.state().host_prunes, [true]);
    assert_eq!(setup.agent.runtime.state().host_prunes, [false]);
    assert_eq!(result.space_reclaimed_bytes, 110);
    Ok(())
}

/// An offline agent fails the prune with its name, but the prune of the server host is saved,
/// so the scheduler does not run it again every minute.
#[tokio::test]
async fn an_offline_agent_fails_the_prune_and_keeps_the_server_run() -> anyhow::Result<()> {
    let setup = setup().await?;
    setup.agent.stop().await;
    let err = setup.platform.run_prune().await.unwrap_err();
    assert!(format!("{err:#}").contains("edge"), "{err:#}");
    let policy = setup.platform.prune_policy().await?;
    assert!(policy.last_pruned_at.is_some());
    assert_eq!(setup.local.state().host_prunes, [true]);
    Ok(())
}

/// The disk pressure of an agent host is measured on that host: a full disk gets one prune of
/// that host, a second check inside the 15 minute cooldown does not prune it again, and the
/// server host is not pruned for the disk of an agent.
#[tokio::test]
async fn a_full_agent_disk_prunes_only_that_agent_once_in_its_cooldown() -> anyhow::Result<()> {
    let setup = setup().await?;
    let policy = setup.platform.prune_policy().await?;
    setup.agent.runtime.state().disk_used_percent = 50;
    let calm = setup
        .platform
        .prune_agents_under_pressure(&policy, 85, 1_000)
        .await?;
    assert!(calm.is_empty());
    assert!(setup.agent.runtime.state().host_prunes.is_empty());

    setup.agent.runtime.state().disk_used_percent = 90;
    let full = setup
        .platform
        .prune_agents_under_pressure(&policy, 85, 2_000)
        .await?;
    assert_eq!(full, ["edge"]);
    let again = setup
        .platform
        .prune_agents_under_pressure(&policy, 85, 2_000 + 899)
        .await?;
    assert!(again.is_empty());
    assert_eq!(setup.agent.runtime.state().host_prunes, [false]);
    assert!(setup.local.state().host_prunes.is_empty());
    let later = setup
        .platform
        .prune_agents_under_pressure(&policy, 85, 2_000 + 900)
        .await?;
    assert_eq!(later, ["edge"]);
    Ok(())
}
