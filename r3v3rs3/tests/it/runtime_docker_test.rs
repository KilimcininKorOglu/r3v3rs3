//! The Docker runtime against a real Docker Engine: pull, network, container lifecycle, logs,
//! image builds, removal, and a Compose project through the `docker` binary.
//!
//! The test needs a Docker Engine. It reads `DOCKER_HOST` and falls back to
//! `unix:///var/run/docker.sock`. `make test-runtime-docker` runs it.

use anyhow::{Context as _, ensure};
use r3v3rs3::build::compose::{ComposeProject, ComposeRunner, DockerCompose};
use r3v3rs3::kv::http::ApiClient;
use r3v3rs3::runtime::ContainerRuntime;
use r3v3rs3::runtime::docker::{DockerCli, DockerRuntime};
use r3v3rs3_api::container::{
    APP_LABEL, AppName, ContainerName, ContainerSpec, EnvVar, ImageRef, NetworkName, ProjectName,
    ResourceLimits, RestartPolicy, VolumeMount,
};
use r3v3rs3_api::discovery::Endpoint;
use r3v3rs3_api::platform::BuildKitConfig;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// A small multi-platform image that serves HTTP on port 80 with its default command.
/// `mirror-images.yml` copies it from Docker Hub into the repository's GHCR mirror, so the
/// CI runners stay below the unauthenticated Docker Hub pull rate limit.
const IMAGE: &str = "ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3";

fn docker_host() -> String {
    std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into())
}

fn runtime() -> anyhow::Result<DockerRuntime> {
    let endpoint = docker_host().parse::<Endpoint>()?;
    let tls = ClientConfig::builder()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    Ok(DockerRuntime::new(ApiClient::new(
        vec![endpoint],
        Arc::new(tls),
    )))
}

/// `assert_eq!` for a function that returns `anyhow::Result`, so a failure still reaches the
/// cleanup of the test.
macro_rules! ensure_eq {
    ($left:expr, $right:expr $(,)?) => {{
        let (left, right) = (&$left, &$right);
        ensure!(left == right, "{:?} != {:?}", left, right);
    }};
}

struct Names {
    app: AppName,
    network: NetworkName,
    container: ContainerName,
}

impl Names {
    fn new() -> anyhow::Result<Self> {
        let app = format!("r3v3rs3-rt-{:08x}", rand::random::<u32>());
        Ok(Self {
            network: app.parse()?,
            container: format!("{app}-web").parse()?,
            app: app.parse()?,
        })
    }
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_container_runs_through_its_lifecycle() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let names = Names::new()?;
    let result = lifecycle(&runtime, &names).await;
    // Clean up whether the checks passed or not, then report the first failure.
    let container = runtime.remove_container(&names.container).await;
    let network = runtime.remove_network(&names.network).await;
    result?;
    container?;
    network
}

async fn lifecycle(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    ensure!(!runtime.version().await?.is_empty());
    let image = pull(runtime).await?;
    runtime.ensure_network(&names.network, &names.app).await?;
    runtime.ensure_network(&names.network, &names.app).await?;
    let id = create_and_start(runtime, names, image).await?;
    check_running(runtime, names, &id).await?;
    check_prefix_is_not_a_name(runtime, &id).await?;
    stop_and_remove(runtime, names).await
}

async fn pull(runtime: &DockerRuntime) -> anyhow::Result<ImageRef> {
    let image: ImageRef = IMAGE.parse()?;
    runtime.pull_image(&image).await?;
    let info = runtime
        .inspect_image(&image)
        .await?
        .context("pulled image")?;
    // The engine records a digest for the repository that it pulled from, and the platform
    // pins a deployment to this digest.
    let prefix = format!("{}@sha256:", image.repository());
    ensure!(
        info.repo_digests
            .iter()
            .any(|digest| digest.starts_with(&prefix)),
        "{:?}",
        info.repo_digests
    );
    Ok(image)
}

fn spec(names: &Names, image: ImageRef) -> anyhow::Result<ContainerSpec> {
    Ok(ContainerSpec {
        name: names.container.clone(),
        image,
        env: vec![EnvVar {
            key: "WHOAMI_NAME".parse()?,
            value: "r3v3rs3".into(),
        }],
        labels: BTreeMap::from([(APP_LABEL.to_string(), names.app.to_string())]),
        network: Some(names.network.clone()),
        volumes: Vec::new(),
        restart: RestartPolicy::No,
        limits: ResourceLimits {
            memory_bytes: Some(64 << 20),
            nano_cpus: Some(500_000_000),
            memory_swap_bytes: None,
            pids_limit: None,
        },
        publish: Some(80),
        host_port: None,
        aliases: Vec::new(),
        extra_networks: Vec::new(),
        log_max_size: None,
        log_max_file: None,
        command: None,
    })
}

/// Creates and starts the container, and returns its id.
async fn create_and_start(
    runtime: &DockerRuntime,
    names: &Names,
    image: ImageRef,
) -> anyhow::Result<String> {
    let spec = spec(names, image)?;
    let id = runtime.create_container(&spec).await?;
    ensure!(
        runtime.create_container(&spec).await.is_err(),
        "a second container with the same name must fail"
    );
    runtime.start_container(&names.container).await?;
    runtime.start_container(&names.container).await?;
    Ok(id)
}

async fn check_running(runtime: &DockerRuntime, names: &Names, id: &str) -> anyhow::Result<()> {
    let running = runtime
        .inspect_container(&names.container)
        .await?
        .context("created container")?;
    ensure_eq!(running.id, id);
    ensure!(running.running);
    ensure_eq!(
        running.labels.get(APP_LABEL).map(String::as_str),
        Some(names.app.as_str())
    );
    ensure!(
        running.addresses.contains_key(names.network.as_str()),
        "{:?}",
        running.addresses
    );
    let list = runtime.list_containers(&names.app).await?;
    let names_and_states = list
        .iter()
        .map(|container| (container.name.as_str(), container.state.as_str()))
        .collect::<Vec<_>>();
    ensure_eq!(names_and_states, [(names.container.as_str(), "running")]);
    let logs = runtime.logs(&names.container, 50).await?;
    ensure!(logs.contains("80"), "{logs}");
    let host_port = running
        .published
        .get(&80)
        .copied()
        .context("published port")?;
    let reply = http_get_ready(host_port, "Name: r3v3rs3").await?;
    ensure!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    Ok(())
}

/// Sends `GET /` to the published port on 127.0.0.1 and returns the whole reply.
async fn http_get(port: u16) -> anyhow::Result<String> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    Ok(reply)
}

/// Sends `GET /` until the reply contains `expected`, for up to 30 seconds, and returns the
/// reply. A container that has just started can refuse the connection, or close it without
/// a reply, before its server listens.
async fn http_get_ready(port: u16, expected: &str) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reply = http_get(port).await;
        if let Ok(text) = &reply
            && text.contains(expected)
        {
            return reply;
        }
        if tokio::time::Instant::now() >= deadline {
            let last = reply.map_err(|err| format!("{err:#}"));
            anyhow::bail!("port {port} never answered with {expected:?}; last reply: {last:?}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A name that is only a prefix of the container id must not find the container.
async fn check_prefix_is_not_a_name(runtime: &DockerRuntime, id: &str) -> anyhow::Result<()> {
    let prefix: ContainerName = id[..12].parse()?;
    ensure!(runtime.inspect_container(&prefix).await?.is_none());
    ensure!(runtime.start_container(&prefix).await.is_err());
    Ok(())
}

async fn stop_and_remove(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    let timeout = Duration::from_secs(5);
    runtime.stop_container(&names.container, timeout).await?;
    runtime.stop_container(&names.container, timeout).await?;
    let stopped = runtime
        .inspect_container(&names.container)
        .await?
        .context("stopped container")?;
    ensure!(!stopped.running);
    runtime.remove_container(&names.container).await?;
    runtime.remove_container(&names.container).await?;
    ensure!(runtime.inspect_container(&names.container).await?.is_none());
    ensure!(runtime.start_container(&names.container).await.is_err());
    Ok(())
}

/// A tar archive with one Dockerfile at `path`.
fn context(path: &str, dockerfile: &str) -> anyhow::Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(dockerfile.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, path, dockerfile.as_bytes())?;
    Ok(builder.into_inner()?)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn an_image_builds_from_a_context_and_is_removed() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let tag: ImageRef = format!("r3v3rs3/rt-build:{:08x}", rand::random::<u32>()).parse()?;
    let result = build(&runtime, &tag).await;
    let removed = runtime.remove_image(&tag).await;
    result?;
    removed?;
    ensure!(runtime.inspect_image(&tag).await?.is_none());
    runtime.remove_image(&tag).await
}

async fn build(runtime: &DockerRuntime, tag: &ImageRef) -> anyhow::Result<()> {
    let dockerfile = format!("FROM {IMAGE}\nLABEL r3v3rs3.test=build\n");
    let archive = context("docker/Dockerfile", &dockerfile)?;
    let id = runtime
        .build_image(archive, &"docker/Dockerfile".parse()?, tag, None)
        .await?;
    let info = runtime.inspect_image(tag).await?.context("built image")?;
    ensure_eq!(info.id, id);

    // The image has no shell, so the RUN step fails.
    let failing = context("Dockerfile", &format!("FROM {IMAGE}\nRUN false\n"))?;
    let error = runtime
        .build_image(failing, &"Dockerfile".parse()?, tag, None)
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    ensure!(message.contains("RUN false"), "{message}");
    Ok(())
}

/// A here-document runs only with BuildKit, so the classic builder refuses the Dockerfile and a
/// BuildKit build through the `docker` binary builds it.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn an_image_builds_with_buildkit_through_the_docker_binary() -> anyhow::Result<()> {
    let work = std::env::temp_dir().join(format!("r3v3rs3-buildkit-{:08x}", rand::random::<u32>()));
    let docker_config = r3v3rs3::build::buildkit::docker_config_dir(&work).await?;
    let runtime = runtime()?.with_cli(DockerCli {
        docker_host: docker_host(),
        work_dir: work.join("builds"),
        docker_config,
    });
    let tag: ImageRef = format!("r3v3rs3/rt-buildkit:{:08x}", rand::random::<u32>()).parse()?;
    let result = buildkit_build(&runtime, &tag).await;
    let removed = runtime.remove_image(&tag).await;
    std::fs::remove_dir_all(&work)?;
    result?;
    removed
}

async fn buildkit_build(runtime: &DockerRuntime, tag: &ImageRef) -> anyhow::Result<()> {
    let dockerfile = format!("FROM {IMAGE}\nCOPY <<EOF /r3v3rs3-test\nbuilt\nEOF\n");
    let dockerfile_path: r3v3rs3_api::git::RelPath = "Dockerfile".parse()?;
    let classic = runtime
        .build_image(
            context("Dockerfile", &dockerfile)?,
            &dockerfile_path,
            tag,
            None,
        )
        .await;
    ensure!(
        classic.is_err(),
        "the classic builder built a here-document"
    );
    let config = BuildKitConfig {
        enabled: true,
        ..Default::default()
    };
    let id = runtime
        .build_image(
            context("Dockerfile", &dockerfile)?,
            &dockerfile_path,
            tag,
            Some(&config),
        )
        .await?;
    let info = runtime.inspect_image(tag).await?.context("built image")?;
    ensure_eq!(info.id, id);
    Ok(())
}

/// The project file and the file that publishes the service on 127.0.0.1, as the platform
/// writes it.
const COMPOSE_FILE: &str = "services:\n  web:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n    environment:\n      WHOAMI_NAME: ${NAME}\n";
const OVERRIDE_FILE: &str = r#"{"services": {"web": {"ports": ["127.0.0.1::80"]}}}"#;

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_compose_project_starts_and_goes_down() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-compose-{:08x}", rand::random::<u32>()));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("compose.yaml"), COMPOSE_FILE)?;
    std::fs::write(dir.join("override.json"), OVERRIDE_FILE)?;
    let compose = DockerCompose::new(docker_host());
    let name: ProjectName = format!("r3v3rs3-rt-{:08x}", rand::random::<u32>()).parse()?;
    let result = compose_up(&compose, &name, &dir).await;
    let down = compose.down(&name).await;
    let _ = std::fs::remove_dir_all(&dir);
    result?;
    down?;
    ensure!(project_containers(&name).await?.is_empty());
    Ok(())
}

async fn compose_up(compose: &DockerCompose, name: &ProjectName, dir: &Path) -> anyhow::Result<()> {
    let files = [dir.join("compose.yaml"), dir.join("override.json")];
    let env = [EnvVar {
        key: "NAME".parse()?,
        value: "compose".into(),
    }];
    let project = ComposeProject {
        name,
        dir,
        files: &files,
        env: &env,
    };
    let model = compose.config(&project).await?;
    let ports = &model.services.get("web").context("web service")?.ports;
    ensure_eq!(ports.len(), 1);
    ensure_eq!(ports[0].host_ip.as_deref(), Some("127.0.0.1"));
    compose.up(&project).await?;
    check_answer(name).await?;
    stop_and_start(compose, name).await
}

/// Stop keeps the container of the project but stops it; Start runs the same container again.
async fn stop_and_start(compose: &DockerCompose, name: &ProjectName) -> anyhow::Result<()> {
    let before = project_containers(name).await?;
    compose.stop(name).await?;
    let container = runtime()?
        .inspect_container(&before[0].parse()?)
        .await?
        .context("the stopped container is gone")?;
    ensure!(!container.running, "the container still runs");
    compose.start(name).await?;
    ensure_eq!(project_containers(name).await?, before);
    check_answer(name).await
}

/// Checks that the one container of the project answers with the interpolated name.
async fn check_answer(name: &ProjectName) -> anyhow::Result<()> {
    let containers = project_containers(name).await?;
    ensure_eq!(containers.len(), 1);
    let container = runtime()?
        .inspect_container(&containers[0].parse()?)
        .await?
        .context("the web container")?;
    let host_port = container.published.get(&80).copied().context("port")?;
    http_get_ready(host_port, "Name: compose").await?;
    Ok(())
}

/// The names of the containers of a Compose project.
async fn project_containers(name: &ProjectName) -> anyhow::Result<Vec<String>> {
    let output = tokio::process::Command::new("docker")
        .args(["ps", "--all", "--format", "{{.Names}}", "--filter"])
        .arg(format!("label=com.docker.compose.project={name}"))
        .output()
        .await?;
    ensure!(output.status.success(), "docker ps failed");
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_string)
        .collect())
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_missing_image_fails_the_pull() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let image: ImageRef = "r3v3rs3/does-not-exist:missing".parse()?;
    let error = runtime.pull_image(&image).await.unwrap_err().to_string();
    assert!(error.contains("r3v3rs3/does-not-exist"), "{error}");
    assert!(runtime.inspect_image(&image).await?.is_none());
    Ok(())
}

/// A limit that is saved for a running app must give the same container as the next deployment.
/// The Docker documentation of `--memory-swap` says that a memory limit without a swap limit
/// allows as much swap as memory, so the engine refuses a new memory limit alone when it is
/// above the present swap limit.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_live_memory_limit_equals_the_limit_of_a_new_container() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let (live, new) = (Names::new()?, Names::new()?);
    let result = compare_memory_limits(&runtime, &live, &new).await;
    let removed = [
        runtime.remove_container(&live.container).await,
        runtime.remove_container(&new.container).await,
    ];
    result?;
    removed.into_iter().collect()
}

/// Starts a container without a limit, then sets, raises and lowers its memory limit, and
/// compares it each time with a new container of that limit.
async fn compare_memory_limits(
    runtime: &DockerRuntime,
    live: &Names,
    new: &Names,
) -> anyhow::Result<()> {
    let image = pull(runtime).await?;
    runtime
        .create_container(&memory_spec(live, &image, None)?)
        .await?;
    runtime.start_container(&live.container).await?;
    for memory in [64 << 20, 256 << 20, 32 << 20] {
        let spec = memory_spec(new, &image, Some(memory))?;
        compare_with_new(runtime, live, &spec, memory).await?;
    }
    Ok(())
}

/// Gives the limit of the spec to the running container and to a new one, and compares both.
async fn compare_with_new(
    runtime: &DockerRuntime,
    live: &Names,
    spec: &ContainerSpec,
    memory: u64,
) -> anyhow::Result<()> {
    let taken = runtime
        .update_container_limits(&live.container, &spec.limits)
        .await?;
    ensure!(taken, "the running container did not take {memory}");
    runtime.create_container(spec).await?;
    let expected = memory_and_swap(&spec.name).await?;
    ensure!(expected.starts_with(&format!("{memory} ")), "{expected}");
    ensure_eq!(memory_and_swap(&live.container).await?, expected);
    runtime.remove_container(&spec.name).await
}

/// The Docker API reference of `POST /containers/{id}/update` says that a `PidsLimit` of 0 is
/// unlimited and that a missing one changes nothing. An app without a process limit must run
/// without one, so the kernel must report `max` for its container after the update.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_removed_process_limit_leaves_the_running_container() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let names = Names::new()?;
    let result = remove_process_limit(&runtime, &names).await;
    let removed = runtime.remove_container(&names.container).await;
    result?;
    removed
}

/// Starts a container with a process limit and removes the limit while it runs.
async fn remove_process_limit(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    // The image needs `cat`, which the whoami image does not have.
    let image: ImageRef = "redis:8-alpine".parse()?;
    runtime.pull_image(&image).await?;
    let mut spec = redis_spec(names, image);
    spec.network = None;
    spec.limits.pids_limit = Some(100);
    runtime.create_container(&spec).await?;
    runtime.start_container(&names.container).await?;
    ensure_eq!(process_limit(&names.container).await?, "100");
    let taken = runtime
        .update_container_limits(&names.container, &ResourceLimits::default())
        .await?;
    ensure!(taken, "the running container did not take the limits");
    ensure_eq!(process_limit(&names.container).await?, "max");
    Ok(())
}

/// The process limit that the kernel applies to the container.
async fn process_limit(name: &ContainerName) -> anyhow::Result<String> {
    let output = tokio::process::Command::new("docker")
        .args(["exec", name.as_str(), "cat", "/sys/fs/cgroup/pids.max"])
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "docker exec failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// A container without a network and a published port, with only a memory limit.
fn memory_spec(
    names: &Names,
    image: &ImageRef,
    memory: Option<u64>,
) -> anyhow::Result<ContainerSpec> {
    Ok(ContainerSpec {
        network: None,
        publish: None,
        limits: ResourceLimits {
            memory_bytes: memory,
            ..ResourceLimits::default()
        },
        ..spec(names, image.clone())?
    })
}

/// The memory limit and the limit of memory and swap together, as the engine reports them.
async fn memory_and_swap(name: &ContainerName) -> anyhow::Result<String> {
    let output = tokio::process::Command::new("docker")
        .args(["inspect", "--format"])
        .arg("{{.HostConfig.Memory}} {{.HostConfig.MemorySwap}}")
        .arg(name.as_str())
        .output()
        .await?;
    ensure!(output.status.success(), "docker inspect failed");
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// The spec of a Redis container on the network of the names, without a published port.
fn redis_spec(names: &Names, image: ImageRef) -> ContainerSpec {
    ContainerSpec {
        name: names.container.clone(),
        image,
        env: Vec::new(),
        labels: BTreeMap::from([(APP_LABEL.to_string(), names.app.to_string())]),
        network: Some(names.network.clone()),
        volumes: Vec::new(),
        restart: RestartPolicy::No,
        limits: ResourceLimits {
            memory_bytes: Some(64 << 20),
            nano_cpus: Some(500_000_000),
            memory_swap_bytes: None,
            pids_limit: None,
        },
        publish: None,
        host_port: None,
        aliases: Vec::new(),
        extra_networks: Vec::new(),
        log_max_size: None,
        log_max_file: None,
        command: None,
    }
}

/// Creates the network, pulls Redis, and creates and starts the Redis container.
async fn start_redis(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    let image: ImageRef = "redis:8-alpine".parse()?;
    runtime.ensure_network(&names.network, &names.app).await?;
    let spec = redis_spec(names, image.clone());
    runtime.pull_image(&image).await?;
    runtime.create_container(&spec).await?;
    runtime.start_container(&names.container).await?;
    Ok(())
}

/// A container that joins the network of another app reaches it by its alias, the way an
/// app reaches the database that it uses.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_container_reaches_another_network_by_its_alias() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let (database, app) = (Names::new()?, Names::new()?);
    let result = reach_by_alias(&runtime, &database, &app).await;
    let removed = [
        runtime.remove_container(&app.container).await,
        runtime.remove_container(&database.container).await,
        runtime.remove_network(&app.network).await,
        runtime.remove_network(&database.network).await,
    ];
    result?;
    removed.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
    Ok(())
}

/// Starts a Redis "database" with an alias on its own network and a Redis "app" on another
/// network that joins the first, then pings the database by its alias from the app.
async fn reach_by_alias(
    runtime: &DockerRuntime,
    database: &Names,
    app: &Names,
) -> anyhow::Result<()> {
    let image: ImageRef = "redis:8-alpine".parse()?;
    runtime.pull_image(&image).await?;
    let mut db_spec = redis_spec(database, image.clone());
    db_spec.aliases = vec![database.app.to_string()];
    start_on_network(runtime, database, &db_spec).await?;
    let mut app_spec = redis_spec(app, image);
    app_spec.extra_networks = vec![database.network.clone()];
    start_on_network(runtime, app, &app_spec).await?;
    ping_alias(runtime, database, app).await
}

/// Creates the network of the names and starts the container of the spec on it.
async fn start_on_network(
    runtime: &DockerRuntime,
    names: &Names,
    spec: &ContainerSpec,
) -> anyhow::Result<()> {
    runtime.ensure_network(&names.network, &names.app).await?;
    runtime.create_container(spec).await?;
    runtime.start_container(&names.container).await
}

/// Pings the alias of the database from the app until Redis answers, for up to 30 seconds.
async fn ping_alias(runtime: &DockerRuntime, database: &Names, app: &Names) -> anyhow::Result<()> {
    let ping = vec![
        "redis-cli".to_string(),
        "-h".to_string(),
        database.app.to_string(),
        "ping".to_string(),
    ];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let output = runtime
            .exec_capture(&app.container, ping.clone(), Vec::new())
            .await?;
        if String::from_utf8_lossy(&output).contains("PONG") {
            return Ok(());
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "no answer from the alias: {}",
            String::from_utf8_lossy(&output)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Redis stays up and carries a shell, so the exec session can run a command in it.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn an_exec_session_runs_a_command() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let names = Names::new()?;
    start_redis(&runtime, &names).await?;

    let result = exec_echo(&runtime, &names).await;
    let container = runtime.remove_container(&names.container).await;
    let network = runtime.remove_network(&names.network).await;
    result?;
    container?;
    network?;
    Ok(())
}

/// Redis stays up and carries `/data`, so the archive calls run against a real directory.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_file_round_trips_through_the_archive() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let names = Names::new()?;
    start_redis(&runtime, &names).await?;

    let result = file_round_trip(&runtime, &names).await;
    let container = runtime.remove_container(&names.container).await;
    let network = runtime.remove_network(&names.network).await;
    result?;
    container?;
    network?;
    Ok(())
}

/// The path of the file that the archive test writes into the Redis container.
const ROUND_TRIP_PATH: &str = "/data/r3v3rs3-test.txt";

/// Uploads a file, checks that it is listed with its size, downloads it, removes it and checks
/// that it is no longer listed.
async fn file_round_trip(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    let content = b"r3v3rs3 files ok".to_vec();
    upload_and_list(runtime, names, &content).await?;
    let downloaded = read_back(runtime, &names.container, ROUND_TRIP_PATH).await?;
    ensure_eq!(downloaded, content);
    remove_and_list(runtime, names).await
}

/// The content of a small file inside the container.
async fn read_back(
    runtime: &DockerRuntime,
    name: &ContainerName,
    path: &str,
) -> anyhow::Result<Vec<u8>> {
    use futures::TryStreamExt as _;
    let (_, archive) = runtime.read_file(name, path).await?;
    let pieces: Vec<bytes::Bytes> = archive.try_collect().await?;
    let bytes = pieces.concat();
    let mut archive = tar::Archive::new(&bytes[..]);
    let mut entry = archive.entries()?.next().context("an empty archive")??;
    let mut content = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut content)?;
    Ok(content)
}

/// Uploads the file and checks that the directory lists it as a file of its size.
async fn upload_and_list(
    runtime: &DockerRuntime,
    names: &Names,
    content: &[u8],
) -> anyhow::Result<()> {
    use r3v3rs3_api::platform::FileEntry;
    runtime
        .upload_file(&names.container, ROUND_TRIP_PATH, content.to_vec())
        .await?;
    // The platform reaches the runtime only through the trait, as the file browser does.
    let entries = ContainerRuntime::list_dir(runtime, &names.container, "/data").await?;
    let found = entries
        .iter()
        .find(|FileEntry { name, .. }| name == "r3v3rs3-test.txt")
        .context("the uploaded file is not listed")?;
    ensure_eq!(found.dir, false);
    ensure_eq!(found.size, content.len() as u64);
    Ok(())
}

/// Removes the file and checks that the directory no longer lists it.
async fn remove_and_list(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    use r3v3rs3_api::platform::FileEntry;
    runtime
        .remove_path(&names.container, ROUND_TRIP_PATH)
        .await?;
    let entries = ContainerRuntime::list_dir(runtime, &names.container, "/data").await?;
    ensure!(
        entries
            .iter()
            .all(|FileEntry { name, .. }| name != "r3v3rs3-test.txt"),
        "the removed file is still listed"
    );
    Ok(())
}

/// The answer of the shell to [`EXEC_COMMAND`]. The TTY echoes the typed line back, so the
/// answer must not appear in the typed line: only a shell that runs the command prints it.
const EXEC_ANSWER: &[u8] = b"r3v3rs3-exec-42";
const EXEC_COMMAND: &[u8] = b"echo r3v3rs3-exec-$((40+2))\n";

/// Opens a terminal in the container, runs `echo` through it and reads the answer back.
async fn exec_echo(runtime: &DockerRuntime, names: &Names) -> anyhow::Result<()> {
    use tokio::io::{AsyncRead, AsyncWrite};
    let mut handle = runtime.exec(&names.container, 80, 24, &[]).await?;
    handle.stream.write_all(EXEC_COMMAND).await?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 512];
    let read = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let size = handle.stream.read(&mut chunk).await?;
            buffer.extend_from_slice(&chunk[..size]);
            if window_contains(&buffer, EXEC_ANSWER) {
                return Ok::<_, std::io::Error>(());
            }
        }
    })
    .await;
    let resized = handle.resize(120, 40).await;
    read??;
    resized?;
    // The stream types satisfy the bounds that the terminal bridge needs.
    fn bounds<T: AsyncRead + AsyncWrite + Unpin + Send>(_: &T) {}
    bounds(&handle.stream);
    ensure!(
        window_contains(&buffer, EXEC_ANSWER),
        "the exec output has no answer: {:?}",
        String::from_utf8_lossy(&buffer)
    );
    Ok(())
}

/// A search that tolerates the prompt and the echo of the typed line around the answer.
fn window_contains(data: &[u8], needle: &[u8]) -> bool {
    data.windows(needle.len()).any(|window| window == needle)
}

/// Starts the container with the fixed host port and checks that port 80 is published on it.
async fn publish_fixed_port(
    runtime: &DockerRuntime,
    names: &Names,
    host_port: u16,
) -> anyhow::Result<()> {
    let image: ImageRef = IMAGE.parse()?;
    runtime.pull_image(&image).await?;
    runtime.ensure_network(&names.network, &names.app).await?;
    let mut one = spec(names, image.clone())?;
    one.host_port = Some(host_port);
    runtime.create_container(&one).await?;
    runtime.start_container(&names.container).await?;
    wait_for_published_port(runtime, names, host_port).await
}

/// Waits up to 30 seconds until the container publishes port 80, and checks the host port.
async fn wait_for_published_port(
    runtime: &DockerRuntime,
    names: &Names,
    host_port: u16,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let info = runtime
            .inspect_container(&names.container)
            .await?
            .context("created container")?;
        if let Some(published) = info.published.get(&80) {
            ensure_eq!(*published, host_port);
            break;
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "the container published no port in time"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

/// A fixed host port publishes the container on the same port of `127.0.0.1` on every run.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_fixed_host_port_publishes_the_same_port() -> anyhow::Result<()> {
    use std::net::TcpListener;

    let runtime = runtime()?;
    let names = Names::new()?;
    let host_port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let result = publish_fixed_port(&runtime, &names, host_port).await;
    let container = runtime.remove_container(&names.container).await;
    let network = runtime.remove_network(&names.network).await;
    result?;
    container?;
    network
}

/// The prune of an agent host removes the stopped containers of the platform and keeps a
/// stopped container without the app label, which belongs to software outside the platform,
/// and the stopped container of a stopped app, which a start runs again. Only the container
/// switch is on, so the test deletes no image or build cache of the host.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn the_agent_prune_keeps_the_containers_outside_the_platform() -> anyhow::Result<()> {
    let runtime = runtime()?;
    let image = pull(&runtime).await?;
    let names = [Names::new()?, Names::new()?, Names::new()?];
    let result = prune_stopped_containers(&runtime, &names, image).await;
    let _ = runtime.remove_container(&names[0].container).await;
    let _ = runtime.remove_container(&names[2].container).await;
    runtime.remove_container(&names[1].container).await?;
    result
}

/// Creates a stopped platform container, a stopped container without the app label and a
/// stopped platform container of a stopped app, runs the agent prune with only the container
/// switch on, and checks what stays.
async fn prune_stopped_containers(
    runtime: &DockerRuntime,
    [platform, outside, stopped_app]: &[Names; 3],
    image: ImageRef,
) -> anyhow::Result<()> {
    let mut owned = spec(platform, image.clone())?;
    owned.network = None;
    let mut foreign = spec(outside, image.clone())?;
    foreign.network = None;
    foreign.labels.clear();
    let mut kept = spec(stopped_app, image)?;
    kept.network = None;
    for spec in [&owned, &foreign, &kept] {
        runtime.create_container(spec).await?;
    }
    let policy = r3v3rs3_api::platform::PrunePolicy {
        prune_containers: true,
        prune_images: false,
        prune_build_cache: false,
        ..Default::default()
    };
    let keep = r3v3rs3::runtime::PruneKeep {
        containers: vec![stopped_app.container.clone()],
        ..Default::default()
    };
    let result = runtime.prune_platform(&policy, &keep).await?;
    ensure!(result.containers_deleted >= 1, "{result:?}");
    let owned_left = runtime.inspect_container(&platform.container).await?;
    ensure!(
        owned_left.is_none(),
        "the stopped platform container stayed"
    );
    let foreign_left = runtime.inspect_container(&outside.container).await?;
    ensure!(
        foreign_left.is_some(),
        "the container outside the platform was deleted"
    );
    let kept_left = runtime.inspect_container(&stopped_app.container).await?;
    ensure!(
        kept_left.is_some(),
        "the container of a stopped app was deleted"
    );
    Ok(())
}

/// The path that the test image declares as a `VOLUME` and the spec does not mount.
const UNMOUNTED_PATH: &str = "/scratch";

/// A path that an image declares as a `VOLUME` and the spec does not mount gets an anonymous
/// volume, a new one for every container. Removing the container must remove it as well
/// (`DELETE /containers/{id}?v=true` of the Docker Engine API), or every deployment leaves one
/// behind on the disk. A named volume of the spec holds the data of the app: it must stay, with
/// its files, for the next container.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn removing_a_container_removes_its_anonymous_volumes_and_keeps_the_named_ones()
-> anyhow::Result<()> {
    let runtime = runtime()?;
    let names = Names::new()?;
    let tag: ImageRef = format!("r3v3rs3/rt-volume:{:08x}", rand::random::<u32>()).parse()?;
    let named = format!("{}-data", names.app);
    let mut anonymous = None;
    let result = check_volume_removal(&runtime, &names, &tag, &named, &mut anonymous).await;
    let cleanup = clean_volume_test(&runtime, &names, &tag, [Some(named), anonymous]).await;
    result?;
    cleanup
}

/// Builds the image with the unmounted `VOLUME`, creates a container that also mounts a named
/// volume, writes a file into the named volume, removes the container and checks the volumes.
async fn check_volume_removal(
    runtime: &DockerRuntime,
    names: &Names,
    tag: &ImageRef,
    named: &str,
    anonymous: &mut Option<String>,
) -> anyhow::Result<()> {
    let dockerfile = format!("FROM {IMAGE}\nVOLUME {UNMOUNTED_PATH}\n");
    let archive = context("Dockerfile", &dockerfile)?;
    runtime
        .build_image(archive, &"Dockerfile".parse()?, tag, None)
        .await?;
    check_image_volumes(runtime, tag).await?;
    let spec = volume_spec(names, tag.clone(), named)?;
    runtime.create_container(&spec).await?;
    let unmounted = anonymous.insert(mount_name(&names.container, UNMOUNTED_PATH).await?);
    runtime
        .upload_file(&names.container, "/data/kept.txt", b"kept".to_vec())
        .await?;
    runtime.remove_container(&names.container).await?;
    check_volumes_left(runtime, &spec, named, unmounted).await
}

/// Checks that the inspect result names the `VOLUME` path of the image, because the deployment
/// warning reads the paths from it.
async fn check_image_volumes(runtime: &DockerRuntime, tag: &ImageRef) -> anyhow::Result<()> {
    let info = runtime.inspect_image(tag).await?.context("image")?;
    ensure!(
        info.volumes == [UNMOUNTED_PATH],
        "the image declares {:?}, not {UNMOUNTED_PATH}",
        info.volumes
    );
    Ok(())
}

/// Checks that the anonymous volume is gone and that a new container of the same spec reads the
/// file of the named volume.
async fn check_volumes_left(
    runtime: &DockerRuntime,
    spec: &ContainerSpec,
    named: &str,
    anonymous: &str,
) -> anyhow::Result<()> {
    ensure!(
        !volume_exists(anonymous).await?,
        "the anonymous volume {anonymous} stayed after the container was removed"
    );
    ensure!(
        volume_exists(named).await?,
        "the named volume {named} was removed with the container"
    );
    runtime.create_container(spec).await?;
    let kept = read_back(runtime, &spec.name, "/data/kept.txt").await?;
    ensure_eq!(kept, b"kept".to_vec());
    Ok(())
}

/// The spec of a stopped container without a network that mounts the named volume at `/data`.
fn volume_spec(names: &Names, image: ImageRef, named: &str) -> anyhow::Result<ContainerSpec> {
    let mut spec = spec(names, image)?;
    spec.network = None;
    spec.publish = None;
    spec.volumes = vec![VolumeMount {
        volume: named.parse()?,
        target: "/data".parse()?,
        read_only: false,
    }];
    Ok(spec)
}

/// Removes the container, the volumes that still exist and the image of the volume test.
async fn clean_volume_test(
    runtime: &DockerRuntime,
    names: &Names,
    tag: &ImageRef,
    volumes: [Option<String>; 2],
) -> anyhow::Result<()> {
    runtime.remove_container(&names.container).await?;
    for volume in volumes.iter().flatten() {
        if volume_exists(volume).await? {
            docker_ok(&["volume", "rm", volume]).await?;
        }
    }
    runtime.remove_image(tag).await
}

/// The name of the volume that the container mounts at the destination.
async fn mount_name(container: &ContainerName, destination: &str) -> anyhow::Result<String> {
    let format = format!(
        "{{{{range .Mounts}}}}{{{{if eq .Destination \"{destination}\"}}}}{{{{.Name}}}}{{{{end}}}}{{{{end}}}}"
    );
    let name = docker_ok(&[
        "container",
        "inspect",
        "--format",
        &format,
        &container.to_string(),
    ])
    .await?
    .trim()
    .to_string();
    ensure!(!name.is_empty(), "no volume is mounted at {destination}");
    Ok(name)
}

/// Whether a volume of exactly this name exists.
async fn volume_exists(name: &str) -> anyhow::Result<bool> {
    let filter = format!("name=^{name}$");
    let listed = docker_ok(&["volume", "ls", "--quiet", "--filter", &filter]).await?;
    Ok(listed.lines().any(|line| line == name))
}

/// Runs the `docker` binary and returns its output, or an error when it fails.
async fn docker_ok(args: &[&str]) -> anyhow::Result<String> {
    let output = tokio::process::Command::new("docker")
        .args(args)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "docker {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
