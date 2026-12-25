//! Tests of the deploy pipeline, with their shared helpers.

mod approval;
mod cancel;
mod clone;
mod compose;
mod container;
mod databases;
mod deploy_needed;
mod environment;
mod git;

use super::super::build::KEPT_BUILDS;
use super::super::compose::OVERRIDE_FILE;
use super::super::fake::{COMMIT, DIGEST, FakeCompose, FakeFetcher, FakeRuntime};
use super::super::remote_tests::route_port;
use super::super::tests::{TempDir, platform_with, request};
use super::*;
use crate::build::compose::{ComposePort, DockerCompose};
use crate::command::ServerCommand;
use compose::project;
use r3v3rs3_api::platform::{
    AppDashboardSection, AppRequest, ComposeNodeKind, EnvEntry, PlatformConfig,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Installs the embedded engine catalog for the tests that connect apps to a database.
fn catalog() {
    let catalog: r3v3rs3_api::platform::EnginesCatalog =
        serde_json::from_str(include_str!("../../../../../r3v3rs3/data/engines.json")).unwrap();
    r3v3rs3_api::platform::install_engines(catalog);
}

/// An app server on 127.0.0.1 that answers every request with `status`.
async fn app_server(status: u16) -> anyhow::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    Ok(port)
}

struct Setup {
    platform: Arc<Platform>,
    runtime: Arc<FakeRuntime>,
    fetcher: Arc<FakeFetcher>,
    compose: Arc<FakeCompose>,
    app: AppEntry,
    dir: TempDir,
}

/// A platform with the image app `shop`, whose container answers its health check.
async fn setup() -> anyhow::Result<Setup> {
    setup_with(request("shop")).await
}

/// A platform with the app of `request`, whose container answers its health check.
async fn setup_with(app: AppRequest) -> anyhow::Result<Setup> {
    setup_timed(app, |_| ()).await
}

/// `setup_with` with the test durations that `change` sets.
async fn setup_timed(app: AppRequest, change: impl FnOnce(&mut Timing)) -> anyhow::Result<Setup> {
    // Most tests read no proxy snapshots.
    let (command, _) = mpsc::channel(1);
    setup_on(command, app, change).await
}

/// `setup_timed` on a platform that sends its proxies and its notifications to `command`.
async fn setup_on(
    command: mpsc::Sender<ServerCommand>,
    mut app: AppRequest,
    change: impl FnOnce(&mut Timing),
) -> anyhow::Result<Setup> {
    let config = PlatformConfig {
        proxy_ports: vec!["http".into()],
        ..Default::default()
    };
    let (mut platform, runtime, dir) = platform_with(&config, command).await?;
    change(&mut platform.timing);
    let fetcher = Arc::new(FakeFetcher::default());
    platform.fetcher = fetcher.clone();
    let compose = Arc::new(FakeCompose::new(runtime.clone()));
    platform.compose = compose.clone();
    let platform = Arc::new(platform);
    runtime.state().host_port = app_server(200).await?;
    app.spec.health_check_path = Some("/healthz".into());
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

/// Waits until the pipeline of the app has ended, and returns the deployment. The deadline
/// covers a real Docker Engine, which pulls and starts containers on a slow CI runner.
async fn finished(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while tokio::time::Instant::now() < deadline {
        let busy = setup.platform.busy_apps().contains(&setup.app.id);
        let entry = setup
            .platform
            .store
            .deployment(id)
            .await?
            .context("entry")?;
        if !busy {
            return Ok(entry);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the deployment {id} did not end")
}

async fn deploy(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
    let entry = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    assert_eq!(entry.status, DeploymentStatus::Queued);
    finished(setup, entry.id).await
}

fn container_of(setup: &Setup, deployment: &DeploymentEntry) -> String {
    format!("r3v3rs3-{}-{}", setup.app.id, deployment.id)
}

/// Waits until no app of `apps` runs a pipeline, and returns the deployment.
async fn settled(
    platform: &Arc<Platform>,
    apps: &[ShortId],
    id: ShortId,
) -> anyhow::Result<DeploymentEntry> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while tokio::time::Instant::now() < deadline {
        let busy = apps.iter().any(|app| platform.busy_apps().contains(app));
        let entry = platform.store.deployment(id).await?.context("entry")?;
        if !busy {
            return Ok(entry);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the deployment {id} did not end")
}

/// A platform with the fake fetcher, the fake Compose and a healthy health check port.
async fn setup_platform() -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, TempDir)> {
    let (command, _) = mpsc::channel(1);
    let (mut platform, runtime, dir) = platform_with(&PlatformConfig::default(), command).await?;
    platform.fetcher = Arc::new(FakeFetcher::default());
    platform.compose = Arc::new(FakeCompose::new(runtime.clone()));
    let platform = Arc::new(platform);
    runtime.state().host_port = app_server(200).await?;
    Ok((platform, runtime, dir))
}

/// A platform whose database app `main-db` runs with a secret password, and the app
/// `app-db` that uses it. With `in_project`, both belong to one project environment, so
/// the app connects as root; without it, `main-db` is a shared server and the app
/// connects as its tenant.
async fn setup_with_database(
    in_project: bool,
) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir, u16)> {
    catalog();
    let (platform, runtime, dir) = setup_platform().await?;
    let scope = if in_project {
        test_project(&platform, "Shop").await?
    } else {
        (None, None)
    };
    let (db_app, host_port) = running_database(&platform, scope).await?;
    let mut app = request("app-db");
    (app.spec.project_id, app.spec.environment_id) = scope;
    app.spec.uses_database = Some(db_app.id);
    app.spec.health_check_path = Some("/healthz".into());
    let linked = platform.add_app(app, 2).await?;
    Ok((platform, runtime, linked, dir, host_port))
}

/// A project with one environment, as the project and the environment of an app.
async fn test_project(
    platform: &Platform,
    name: &str,
) -> anyhow::Result<(Option<ShortId>, Option<ShortId>)> {
    let spec = r3v3rs3_api::platform::ProjectSpec {
        name: name.to_string(),
        description: None,
        default_environments: vec!["production".to_string()],
    };
    let project = platform.create_project(spec, 1).await?;
    Ok((Some(project.id), Some(project.environments[0].id)))
}

/// Deploys the database app `main-db` with the root password `s3cret`, and returns it
/// with its host port.
async fn running_database(
    platform: &Arc<Platform>,
    scope: (Option<ShortId>, Option<ShortId>),
) -> anyhow::Result<(AppEntry, u16)> {
    let mut db = request("main-db");
    (db.spec.project_id, db.spec.environment_id) = scope;
    db.spec.port = 5432;
    db.spec.database = Some("postgres".to_string());
    let host_port = std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port();
    db.spec.host_port = Some(host_port);
    db.spec.health_check_path = Some("/healthz".into());
    let db_app = platform.add_app(db, 1).await?;
    platform
        .set_env(
            db_app.id,
            vec![EnvEntry {
                key: "POSTGRES_PASSWORD".parse()?,
                value: Some("s3cret".into()),
                secret: true,
            }],
        )
        .await?;
    let db_entry = platform
        .deploy(db_app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    settled(platform, &[db_app.id], db_entry.id).await?;
    Ok((db_app, host_port))
}

/// Deploys an app and fails unless the deployment runs.
async fn deploy_running(platform: &Arc<Platform>, app: ShortId, db: ShortId) -> anyhow::Result<()> {
    let entry = platform
        .deploy(app, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(platform, &[db, app], entry.id).await?;
    anyhow::ensure!(entry.status == DeploymentStatus::Running, "{entry:?}");
    Ok(())
}

/// A platform on the Docker Engine of `DOCKER_HOST`, as the real Docker tests use it.
async fn docker_platform() -> anyhow::Result<(Arc<Platform>, TempDir)> {
    let (command, _) = mpsc::channel(1);
    let (mut platform, _fake, dir) = platform_with(&PlatformConfig::default(), command).await?;
    let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
    platform.local = Arc::new(super::super::docker_runtime(&host)?);
    platform.timing.health_timeout = Duration::from_secs(60);
    Ok((Arc::new(platform), dir))
}

/// Adds an image app of the Redis image and deploys it until it runs.
async fn running_redis(
    platform: &Arc<Platform>,
    name: &str,
    configure: impl FnOnce(&mut AppRequest),
) -> anyhow::Result<(AppEntry, DeploymentEntry)> {
    let mut request = request(name);
    request.spec.source = AppSource::Image {
        image: "mirror.gcr.io/library/redis:8-alpine".parse()?,
    };
    request.spec.port = 6379;
    configure(&mut request);
    let app = platform.add_app(request, 1).await?;
    if app.spec.database.is_some() {
        let password = EnvEntry {
            key: "REDIS_PASSWORD".parse()?,
            value: Some("s3cret0123".into()),
            secret: true,
        };
        platform.set_env(app.id, vec![password]).await?;
    }
    let entry = platform
        .deploy(app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(platform, &[app.id], entry.id).await?;
    anyhow::ensure!(entry.status == DeploymentStatus::Running, "{entry:?}");
    Ok((app, entry))
}

/// Runs a Redis ping in the container of the deployment and checks the answer.
async fn ping_from(
    platform: &Arc<Platform>,
    app: &AppEntry,
    deployment: &DeploymentEntry,
    ping: String,
) -> anyhow::Result<()> {
    let command = vec!["sh".to_string(), "-c".to_string(), ping];
    let name = proxy::container_name(app.id, deployment.id)?;
    let output = platform
        .local
        .exec_capture(&name, command, Vec::new())
        .await?;
    let output = String::from_utf8_lossy(&output);
    anyhow::ensure!(output.trim() == "PONG", "{output}");
    Ok(())
}

/// An app that uses the database and an app that uses none both reach the server.
async fn check_shared_network(platform: &Arc<Platform>, db: ShortId) -> anyhow::Result<()> {
    let (app, deployment) = running_redis(platform, "cache-client", |request| {
        request.spec.uses_database = Some(db);
    })
    .await?;
    // The injected host is the name of the database on the shared network, and the tenant
    // account of the app signs in over it.
    let ping = "redis-cli -h \"$REDIS_HOST\" -p \"$REDIS_PORT\" --user \"$REDIS_USER\" \
                    --pass \"$REDIS_PASSWORD\" --no-auth-warning ping";
    ping_from(platform, &app, &deployment, ping.to_string()).await?;

    // An administration app such as phpMyAdmin uses no database, yet it reaches the server
    // by its host name with the root account, as on other platforms.
    let (admin, deployment) = running_redis(platform, "cache-admin", |_| {}).await?;
    let ping = format!(
        "redis-cli -h {} -p 6379 --pass s3cret0123 --no-auth-warning ping",
        app_host(db)
    );
    ping_from(platform, &admin, &deployment, ping).await
}

/// Deletes the apps before the databases that they use. The shared network stays, as it
/// does in production: other Docker tests run in parallel and keep containers on it, so
/// Docker refuses to remove it while they run.
async fn remove_test_apps(platform: &Arc<Platform>) -> anyhow::Result<()> {
    let mut apps = platform.store.apps().await?;
    apps.sort_by_key(|app| app.spec.database.is_some());
    for app in apps {
        platform.delete_app(app.id).await?;
    }
    Ok(())
}
