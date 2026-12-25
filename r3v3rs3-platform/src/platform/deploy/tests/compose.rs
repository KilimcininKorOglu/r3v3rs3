//! Tests of Compose deployments.

use super::container::deploy_mode;
use super::*;

/// The app `stack` whose service `web` of `compose.yaml` on the branch `release` receives
/// the requests.
pub(super) fn compose_request() -> anyhow::Result<AppRequest> {
    let mut stack = request("stack");
    stack.spec.source = compose_source()?;
    Ok(stack)
}

fn compose_source() -> anyhow::Result<AppSource> {
    Ok(AppSource::Compose {
        connection: None,
        repository: Some("https://git.example.com/team/stack.git".parse()?),
        branch: "release".parse()?,
        file: None,
        service: "web".parse()?,
        compose_yaml: None,
    })
}

pub(super) fn project(setup: &Setup) -> String {
    format!("r3v3rs3-{}", setup.app.id)
}

pub(super) fn checkout_dir(setup: &Setup, deployment: &DeploymentEntry) -> std::path::PathBuf {
    let app = setup.platform.compose_dir.join(setup.app.id.to_string());
    app.join(deployment.id.to_string())
}

#[tokio::test]
async fn a_compose_deployment_recreates_the_traffic_service() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy_mode(&setup, "blue").await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    assert_eq!(first.commit_sha.as_deref(), Some(COMMIT));
    assert!(first.image_digest.is_none());
    let project = project(&setup);
    {
        let compose = setup.compose.state();
        let calls = [format!("config {project}"), format!("up {project}")];
        assert_eq!(compose.calls, calls);
        assert_eq!(compose.env, [("MODE".to_string(), "blue".to_string())]);
    }
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
    let written = std::fs::read(checkout_dir(&setup, &first).join(OVERRIDE_FILE))?;
    assert!(!String::from_utf8(written)?.contains("blue"));

    let second = deploy_mode(&setup, "green").await?;
    assert_eq!(second.status, DeploymentStatus::Running);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);
    let first = setup.platform.deployment(first.id).await?;
    assert_eq!(first.status, DeploymentStatus::Superseded);
    assert!(!checkout_dir(&setup, &first).exists());
    assert!(
        checkout_dir(&setup, &second)
            .join("src/compose.yaml")
            .exists()
    );
    assert!(setup.runtime.state().pruned.contains(&(project, false)));
    Ok(())
}

#[tokio::test]
async fn a_failed_compose_deployment_rolls_back_to_previous_checkout_and_container()
-> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy_mode(&setup, "blue").await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
    assert!(checkout_dir(&setup, &first).exists());

    setup.runtime.state().host_port = app_server(503).await?;
    let failed = deploy_mode(&setup, "green").await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);

    let first = setup.platform.deployment(first.id).await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
    assert!(checkout_dir(&setup, &first).exists());
    assert!(!checkout_dir(&setup, &failed).exists());
    Ok(())
}

#[tokio::test]
async fn a_compose_file_that_publishes_a_port_fails_before_up() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let published = ComposePort {
        target: 5432,
        published: Some("5432".into()),
        host_ip: None,
    };
    setup.compose.state().extra_ports = vec![("db".into(), published)];
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    let message = failed.message.clone().context("message")?;
    assert!(
        message.contains("the service db publishes its port 5432"),
        "{message}"
    );
    assert_eq!(setup.compose.state().calls.len(), 1);
    assert!(!checkout_dir(&setup, &failed).exists());

    setup.compose.state().extra_ports.clear();
    setup.compose.state().up_error = Some("pull access denied".into());
    let failed = deploy(&setup).await?;
    let message = failed.message.context("message")?;
    assert!(message.contains("pull access denied"), "{message}");
    assert!(setup.runtime.names().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_compose_rollback_checks_out_the_old_commit() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy_mode(&setup, "blue").await?;
    deploy_mode(&setup, "green").await?;
    let rollback = setup.platform.rollback(first.id, "bob").await?;
    let rollback = finished(&setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running);
    assert_eq!(rollback.commit_sha, first.commit_sha);
    let revisions = setup
        .fetcher
        .state()
        .fetched
        .iter()
        .map(|(_, revision, _)| revision.clone())
        .collect::<Vec<_>>();
    assert_eq!(revisions, ["release", "release", COMMIT]);
    assert_eq!(setup.compose.state().env[0].1, "blue");

    setup.fetcher.state().error = Some("repository not found".into());
    let failed = deploy(&setup).await?;
    assert!(failed.commit_sha.is_none());
    let err = setup.platform.rollback(failed.id, "bob").await.unwrap_err();
    assert!(matches!(
        err.downcast::<Error>()?,
        Error::RollbackUnavailable { .. }
    ));
    Ok(())
}

/// The services that the architecture graph of the app shows, in the order of their names.
async fn graph_services(setup: &Setup) -> anyhow::Result<Vec<String>> {
    let graph = setup.platform.app_topology(setup.app.id).await?;
    let nodes = graph.nodes.into_iter();
    let services = nodes.filter(|node| node.kind == ComposeNodeKind::Service);
    let mut names = services.map(|node| node.name).collect::<Vec<_>>();
    names.sort();
    Ok(names)
}

/// Gives the repository a Compose file with the services `web` and `db`, and a link at `path`
/// to a Compose file of the host.
fn link_host_file(setup: &Setup, path: &str) -> std::io::Result<()> {
    let host = setup.dir.0.join("host.yaml");
    std::fs::write(&host, "services:\n  leaked: {}\n")?;
    let mut fetch = setup.fetcher.state();
    fetch.compose_file = Some("services:\n  web: {}\n  db: {}\n".into());
    fetch.links = vec![(path.into(), host)];
    Ok(())
}

/// Saves another Compose file of the repository without a deployment.
async fn save_compose_file(setup: &Setup, path: &str) -> anyhow::Result<()> {
    let mut app = compose_request()?;
    if let AppSource::Compose { file, .. } = &mut app.spec.source {
        *file = Some(path.parse()?);
    }
    setup.platform.update_app(setup.app.id, app, 2).await?;
    Ok(())
}

/// Requirement: the graph shows the running services, so a Compose file of a repository comes
/// from the checkout that runs. A saved `file` that did not deploy yet is not read, also when
/// it is a link to a file of the host, because every account can read the graph.
#[tokio::test]
async fn the_graph_shows_the_compose_file_of_the_running_checkout() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    assert!(graph_services(&setup).await?.is_empty());

    link_host_file(&setup, "link.yaml").expect("a link to a file of the host");
    let running = deploy(&setup).await?;
    assert_eq!(graph_services(&setup).await?, ["db", "web"]);

    save_compose_file(&setup, "link.yaml").await?;
    assert_eq!(graph_services(&setup).await?, ["db", "web"]);

    // A restored server has the app and its deployment, but no checkout.
    std::fs::remove_dir_all(checkout_dir(&setup, &running))?;
    assert!(graph_services(&setup).await?.is_empty());
    Ok(())
}

/// The attack: a service can mount its checkout and replace the Compose file after the
/// deployment with a link to a file of the host, which every account could then read in the
/// graph.
#[tokio::test]
async fn the_graph_does_not_follow_a_link_out_of_the_checkout() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let running = deploy(&setup).await?;
    let host = setup.dir.0.join("host.yaml");
    std::fs::write(&host, "services:\n  leaked: {}\n")?;
    let file = checkout_dir(&setup, &running).join("src/compose.yaml");
    std::fs::remove_file(&file)?;
    std::os::unix::fs::symlink(&host, &file)?;

    let graph = graph_services(&setup).await;
    let message = format!("{:#}", graph.expect_err("a refused Compose file"));
    assert!(!message.contains("leaked"), "{message}");
    Ok(())
}

#[tokio::test]
async fn deleting_a_compose_app_takes_its_project_down() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    deploy(&setup).await?;
    setup.platform.delete_app(setup.app.id).await?;
    let project = project(&setup);
    assert!(
        setup
            .compose
            .state()
            .calls
            .contains(&format!("down {project}"))
    );
    assert!(setup.runtime.state().pruned.contains(&(project, true)));
    assert!(setup.runtime.names().is_empty());
    let app_dir = setup.platform.compose_dir.join(setup.app.id.to_string());
    assert!(!app_dir.exists());
    Ok(())
}

#[tokio::test]
async fn a_new_source_kind_removes_the_containers_of_the_old_one() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    let mut app = request("shop");
    app.spec.health_check_path = Some("/healthz".into());
    app.spec.source = compose_source()?;
    setup
        .platform
        .update_app(setup.app.id, app.clone(), 2)
        .await?;
    let stack = deploy(&setup).await?;
    assert_eq!(setup.runtime.names(), [container_of(&setup, &stack)]);

    app.spec.source = request("shop").spec.source;
    setup.platform.update_app(setup.app.id, app, 3).await?;
    let image = deploy(&setup).await?;
    assert_eq!(setup.runtime.names(), [container_of(&setup, &image)]);
    let down = format!("down {}", project(&setup));
    assert!(setup.compose.state().calls.contains(&down));
    Ok(())
}

/// A Compose file whose traffic service publishes a port itself, which the override replaces.
/// The image comes from the repository's GHCR mirror, which `mirror-images.yml` fills, so
/// the CI runners stay below the unauthenticated Docker Hub pull rate limit.
const DOCKER_COMPOSE_FILE: &str = "services:\n  web:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n    ports: [\"18080:80\"]\n  sidecar:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n";

/// The app `stack` on the real Docker Engine, with a checkout that holds
/// [`DOCKER_COMPOSE_FILE`].
async fn docker_setup() -> anyhow::Result<Setup> {
    docker_setup_with(DOCKER_COMPOSE_FILE, 80).await
}

/// The app `stack` on the real Docker Engine, serving `port` of the service `web` of `file`.
async fn docker_setup_with(file: &str, port: u16) -> anyhow::Result<Setup> {
    let (command, _) = mpsc::channel(1);
    let (mut platform, runtime, dir) = platform_with(&PlatformConfig::default(), command).await?;
    let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
    platform.local = Arc::new(super::super::super::docker_runtime(&host)?);
    platform.compose = Arc::new(DockerCompose::new(host));
    platform.timing.health_timeout = Duration::from_secs(60);
    let fetcher = Arc::new(FakeFetcher::default());
    fetcher.state().compose_file = Some(file.into());
    platform.fetcher = fetcher.clone();
    let compose = Arc::new(FakeCompose::new(runtime.clone()));
    let platform = Arc::new(platform);
    let mut app = compose_request()?;
    app.spec.port = port;
    app.spec.health_check_path = Some("/health".into());
    let app = platform.add_app(app, 1).await?;
    Ok(Setup {
        platform,
        runtime,
        fetcher,
        compose,
        app,
        dir,
    })
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_compose_app_runs_on_the_docker_engine() -> anyhow::Result<()> {
    let setup = docker_setup().await?;
    let result = compose_on_docker(&setup).await;
    let deleted = setup.platform.delete_app(setup.app.id).await;
    result?;
    deleted?;
    let app_dir = setup.platform.compose_dir.join(setup.app.id.to_string());
    assert!(!app_dir.exists());
    Ok(())
}

/// Saves `command` as the pre-deploy command of the app of `setup`.
async fn set_pre_deploy(setup: &Setup, command: &str) -> anyhow::Result<()> {
    let mut spec = setup.app.spec.clone();
    spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
        pre_deploy: Some(command.into()),
        post_deploy: None,
    });
    let request = AppRequest {
        name: setup.app.name.clone(),
        target: setup.app.target,
        spec,
    };
    setup.platform.update_app(setup.app.id, request, 3).await?;
    Ok(())
}

/// The pre-deploy command of an app runs before its new version starts. For a Compose app
/// that is before `up`, in a one-off container of the traffic service that has the name of
/// the hook container of the deployment.
#[tokio::test]
async fn a_compose_deployment_runs_its_pre_deploy_command_before_the_services() -> anyhow::Result<()>
{
    let setup = setup_with(compose_request()?).await?;
    set_pre_deploy(&setup, "bin/migrate --force").await?;
    let entry = deploy(&setup).await?;
    assert_eq!(entry.status, DeploymentStatus::Running, "{entry:?}");
    let project = project(&setup);
    let calls = ["config", "run", "up"].map(|call| format!("{call} {project}"));
    let compose = setup.compose.state();
    assert_eq!(compose.calls, calls);
    let hook = format!("r3v3rs3-hook-{}-{}", setup.app.id, entry.id);
    assert_eq!(compose.runs, [format!("web {hook} bin/migrate --force")]);
    Ok(())
}

/// A pre-deploy command that fails stops the deployment: the new services never start and
/// the services of the previous deployment keep running.
#[tokio::test]
async fn a_failed_pre_deploy_command_keeps_the_previous_compose_services() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");

    set_pre_deploy(&setup, "bin/migrate --force").await?;
    setup.compose.state().run_error = Some("exit status 3".into());
    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Failed, "{second:?}");
    let message = second.message.clone().unwrap_or_default();
    assert!(message.contains("pre-deploy hook"), "{message}");
    let names = setup.runtime.names();
    assert!(names.contains(&container_of(&setup, &first)), "{names:?}");
    assert!(!names.contains(&container_of(&setup, &second)), "{names:?}");
    Ok(())
}

/// A web server of busybox that answers the health check, with a shell for the command.
const HOOK_COMPOSE_FILE: &str = "services:\n  web:\n    image: mirror.gcr.io/library/busybox:1.38.0\n    command: [\"sh\", \"-c\", \"mkdir -p /www && echo ok > /www/health && exec httpd -f -p 8080 -h /www\"]\n";

/// `docker compose run` must give the command the variables of the deployment and report
/// its exit code: a command that fails stops the deployment before a service starts and
/// leaves no container, and one that passes lets the deployment serve.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_compose_pre_deploy_command_runs_on_the_docker_engine() -> anyhow::Result<()> {
    let setup = docker_setup_with(HOOK_COMPOSE_FILE, 8080).await?;
    let result = pre_deploy_on_docker(&setup).await;
    let deleted = setup.platform.delete_app(setup.app.id).await;
    result?;
    deleted?;
    Ok(())
}

async fn pre_deploy_on_docker(setup: &Setup) -> anyhow::Result<()> {
    set_pre_deploy(setup, "test \"$MODE\" = green").await?;
    let blue = deploy_mode(setup, "blue").await?;
    anyhow::ensure!(blue.status == DeploymentStatus::Failed, "{blue:?}");
    let message = blue.message.clone().unwrap_or_default();
    anyhow::ensure!(message.contains("pre-deploy hook"), "{message}");
    let docker = &setup.platform.local;
    let hook: ContainerName = format!("r3v3rs3-hook-{}-{}", setup.app.id, blue.id).parse()?;
    let web: ContainerName = container_of(setup, &blue).parse()?;
    anyhow::ensure!(docker.inspect_container(&hook).await?.is_none(), "hook");
    anyhow::ensure!(docker.inspect_container(&web).await?.is_none(), "web");

    let green = deploy_mode(setup, "green").await?;
    anyhow::ensure!(green.status == DeploymentStatus::Running, "{green:?}");
    Ok(())
}

/// A traffic service that needs the network of the host, such as a TURN server, runs with
/// `network_mode: host`. Docker publishes none of its ports, so the deployment must check
/// and route the app port on 127.0.0.1 itself.
const HOST_NETWORK_COMPOSE_FILE: &str = "services:\n  web:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n    network_mode: host\n    command: [\"--port\", \"18181\"]\n";

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_host_network_compose_service_passes_its_health_check_on_the_docker_engine()
-> anyhow::Result<()> {
    let setup = docker_setup_with(HOST_NETWORK_COMPOSE_FILE, 18181).await?;
    let result = deploy(&setup).await;
    let deleted = setup.platform.delete_app(setup.app.id).await;
    let deployment = result?;
    deleted?;
    anyhow::ensure!(
        deployment.status == DeploymentStatus::Running,
        "{deployment:?}"
    );
    Ok(())
}

async fn compose_on_docker(setup: &Setup) -> anyhow::Result<()> {
    let blue = deploy_mode(setup, "blue").await?;
    anyhow::ensure!(blue.status == DeploymentStatus::Running, "{blue:?}");
    check_whoami(setup, &blue, "MODE=blue").await?;
    let green = deploy_mode(setup, "green").await?;
    anyhow::ensure!(green.status == DeploymentStatus::Running, "{green:?}");
    check_whoami(setup, &green, "MODE=green").await?;
    let blue = container_of(setup, &blue).parse()?;
    anyhow::ensure!(
        setup
            .platform
            .local
            .inspect_container(&blue)
            .await?
            .is_none()
    );
    Ok(())
}

/// Checks that the traffic container publishes only its port on 127.0.0.1, and that the
/// variable of the app reached it.
async fn check_whoami(
    setup: &Setup,
    deployment: &DeploymentEntry,
    expected: &str,
) -> anyhow::Result<()> {
    let name = container_of(setup, deployment).parse()?;
    let info = setup
        .platform
        .local
        .inspect_container(&name)
        .await?
        .context("the traffic container")?;
    anyhow::ensure!(info.published.len() == 1, "{:?}", info.published);
    let port = info.published[&80];
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET /?env=true HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    anyhow::ensure!(reply.contains(expected), "{reply}");
    Ok(())
}
