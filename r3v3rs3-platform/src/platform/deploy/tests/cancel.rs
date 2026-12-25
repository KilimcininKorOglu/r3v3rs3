//! Tests of a cancellation, a shutdown and the way back.

use super::compose::{checkout_dir, compose_request};
use super::container::deploy_mode;
use super::git::git_request;
use super::*;

/// `finished_at` tells a client that the job of a deployment ended. The job still holds the
/// app while the old container drains, and refuses a rollback or a deployment with
/// `AppBusy` until then, so a deployment that serves already shows no `finished_at` yet.
#[tokio::test]
async fn a_deployment_ends_only_after_its_old_container_drains() -> anyhow::Result<()> {
    let setup = setup_timed(request("shop"), drain_visibly).await?;
    let serving = deploy_until_it_serves(&setup).await?;
    assert!(setup.platform.busy_apps().contains(&setup.app.id));
    assert_eq!(serving.finished_at, None);
    let done = finished(&setup, serving.id).await?;
    assert_eq!(done.status, DeploymentStatus::Running);
    assert!(done.finished_at.is_some());
    Ok(())
}

/// A drain period that is long enough for a test to act in it.
fn drain_visibly(timing: &mut Timing) {
    timing.drain = Duration::from_millis(500);
}

/// Deploys the app and returns the deployment as soon as it serves, while its job still
/// drains the old container.
async fn deploy_until_it_serves(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
    let queued = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let entry = setup.platform.deployment(queued.id).await?;
        if entry.status == DeploymentStatus::Running {
            return Ok(entry);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the deployment {} never served", queued.id)
}

/// The proxy sends the requests to a deployment as soon as it serves. A shutdown of the
/// platform in the drain period of the old container, which a saved platform setting starts
/// too, must not remove the container that answers those requests.
#[tokio::test]
async fn a_shutdown_keeps_the_container_that_serves() -> anyhow::Result<()> {
    let setup = setup_timed(request("shop"), drain_visibly).await?;
    deploy(&setup).await?;
    let second = deploy_until_it_serves(&setup).await?;
    setup.platform.shutdown(Duration::from_secs(10)).await;
    assert_eq!(setup.platform.active_job_count(), 0);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);
    Ok(())
}

/// A running database whose container command with the text `hang` never ends by itself.
async fn hanging_database(
    hang: &str,
) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir)> {
    catalog();
    let (platform, runtime, dir) = setup_platform().await?;
    let (db, _) = running_database(&platform, (None, None)).await?;
    runtime.state().exec_hang = Some(hang.into());
    Ok((platform, runtime, db, dir))
}

/// Shuts the platform down while the hanging command runs. The limit of the shutdown is
/// ten seconds, so a shutdown that only waited for its limit takes longer than five.
async fn shut_down_during(
    platform: &Arc<Platform>,
    runtime: &Arc<FakeRuntime>,
    hang: &str,
) -> anyhow::Result<()> {
    wait_until("the command does not run", || {
        let state = runtime.state();
        state
            .execs
            .iter()
            .any(|(_, c, _)| c.join(" ").contains(hang))
    })
    .await?;
    let start = tokio::time::Instant::now();
    platform.shutdown(Duration::from_secs(10)).await;
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "the shutdown waited for the backup"
    );
    assert_eq!(platform.active_job_count(), 0);
    let kills = runtime.state().exec_kills.clone();
    assert_eq!(kills.len(), 1, "{kills:?}");
    assert!(kills[0].contains(hang), "{kills:?}");
    Ok(())
}

/// Every file below `dir`.
fn files_below(dir: &std::path::Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

/// The user's decision: a shutdown stops a running backup. The command in the container
/// ends, no part of the dump stays in the container or on the server, and the manual backup
/// answers an error.
#[tokio::test]
async fn a_shutdown_stops_a_running_backup() -> anyhow::Result<()> {
    let (platform, runtime, db, _dir) = hanging_database("pg_dumpall").await?;
    let (worker, id) = (platform.clone(), db.id);
    let backup = tokio::spawn(async move { worker.run_backup(id).await });
    shut_down_during(&platform, &runtime, "pg_dumpall").await?;
    let err = backup.await?.err().context("the backup succeeded")?;
    assert!(super::super::super::stop::is_stopped(&err), "{err:#}");
    let removed = runtime.state().removed_paths.clone();
    assert!(
        removed.iter().any(|p| p.starts_with("/tmp/r3v3rs3-dump-")),
        "{removed:?}"
    );
    let left = files_below(&platform.backup_dir.join(id.to_string()))?;
    assert!(left.is_empty(), "{left:?}");
    Ok(())
}

/// A shutdown is no failure of the backup: the failure would send a notification and make
/// the next platform wait before it tries again. The scheduled backup stays due, and the next
/// platform, which reads the backups from the disk, finds none.
#[tokio::test]
async fn a_scheduled_backup_that_a_shutdown_stops_stays_due() -> anyhow::Result<()> {
    let (platform, runtime, db, _dir) = hanging_database("pg_dumpall").await?;
    let slot = 1_000_000_000i64;
    let config = platform.backup_config().await?;
    let worker = platform.clone();
    let round =
        tokio::spawn(async move { worker.check_database_backups(slot, slot, &config).await });
    shut_down_during(&platform, &runtime, "pg_dumpall").await?;
    round.await??;
    assert!(
        platform.is_backup_due(db.id, slot, slot),
        "the shutdown counts as a failed backup"
    );
    let left = files_below(&platform.backup_dir.join(db.id.to_string()))?;
    assert!(left.is_empty(), "{left:?}");
    Ok(())
}

/// The base backup of an engine is a backup too: the same decision holds for it.
#[tokio::test]
async fn a_shutdown_stops_a_running_base_backup() -> anyhow::Result<()> {
    for (engine, command, remote) in [
        ("postgres", "pg_basebackup", "/tmp/r3v3rs3-pg-base.tar"),
        ("mysql", "-base.sql", "/tmp/r3v3rs3-pitr-base.sql"),
        ("mongodb", "mongodump", "/tmp/r3v3rs3-mongo-base.archive"),
    ] {
        let (platform, runtime, mut db, _dir) = hanging_database(command).await?;
        db.spec.database = Some(engine.into());
        platform.store.update_app(&db).await?;
        // MongoDB is asked for its newest oplog timestamp before the dump.
        runtime.state().exec_answer = Some(("mongosh".into(), "42".into()));
        let (worker, id) = (platform.clone(), db.id);
        let base = tokio::spawn(async move {
            let _guard = worker.track_job();
            worker.take_base_backup(id, worker.shutdown_token()).await
        });
        shut_down_during(&platform, &runtime, command)
            .await
            .context(engine)?;
        let err = base.await?.err().context("the base backup succeeded")?;
        assert!(
            super::super::super::stop::is_stopped(&err),
            "{engine}: {err:#}"
        );
        let removed = runtime.state().removed_paths.clone();
        assert!(removed.iter().any(|p| p == remote), "{engine}: {removed:?}");
        let left = files_below(&platform.backup_dir.join(id.to_string()))?;
        assert!(left.is_empty(), "{engine}: {left:?}");
    }
    Ok(())
}

/// A failed deployment changes nothing: when one target cannot start the app, the new
/// containers of the other targets go away too, because no request reaches them and with a
/// host port they would keep the port of the old container.
#[tokio::test]
async fn a_failed_target_leaves_no_new_container_on_the_others() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;
    let mut wider = setup.app.clone();
    wider.spec.targets = vec![setup.app.target, "off-line".parse()?];
    setup.platform.store.update_app(&wider).await?;
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
    Ok(())
}

/// A container that Docker creates but cannot start, for example because its host port is
/// taken, goes away with its failed deployment.
#[tokio::test]
async fn a_container_that_cannot_start_goes_away() -> anyhow::Result<()> {
    let setup = setup().await?;
    setup.runtime.state().start_error = Some("port is already allocated".into());
    let failed = deploy(&setup).await?;
    let message = failed.message.context("message")?;
    assert!(message.contains("port is already allocated"), "{message}");
    assert!(setup.runtime.names().is_empty());
    Ok(())
}

/// One app runs one pipeline at a time. A cancelled deployment without a running job gives
/// no right to the app while another job, such as a restore, holds it.
#[tokio::test]
async fn a_cancel_keeps_the_lock_of_another_job() -> anyhow::Result<()> {
    let setup = setup().await?;
    let lock = setup.platform.lock_app(&setup.app)?;
    let (app, manual) = (&setup.app, DeploymentTrigger::Manual);
    let orphan = NewDeployment::new(app, manual, "alice", &app.spec, &[])?;
    let orphan = setup.platform.insert_pending(orphan).await?;
    assert_eq!(orphan.status, DeploymentStatus::Queued);
    let cancelled = setup.platform.cancel_deployment(orphan.id, "bob").await?;
    assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
    let other = setup.platform.lock_app(&setup.app);
    assert!(matches!(other, Err(Error::AppBusy { .. })));
    drop(lock);
    assert!(setup.platform.lock_app(&setup.app).is_ok());
    Ok(())
}

/// A health check that lasts longer than the tests wait, so a job that ignores its
/// cancellation fails them.
fn check_health_long(timing: &mut Timing) {
    timing.health_timeout = Duration::from_secs(60);
}

/// An image app with a host port, which the old container has to free before the new one
/// starts.
fn host_port_request() -> anyhow::Result<AppRequest> {
    let mut shop = request("shop");
    shop.spec.host_port = Some(super::super::super::allocate_host_port()?);
    shop.spec.domains = vec!["shop.example.com".parse()?];
    Ok(shop)
}

/// An app that runs a command in its own container before the new one starts.
fn hook_request() -> AppRequest {
    let mut shop = request("shop");
    shop.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
        pre_deploy: Some("migrate".into()),
        post_deploy: None,
    });
    shop
}

fn is_running(setup: &Setup, container: &str) -> bool {
    let state = setup.runtime.state();
    state
        .containers
        .get(container)
        .is_some_and(|info| info.running)
}

/// Publishes the port of the app on another host port, as a new start of a container can.
fn publish_on(setup: &Setup, container: &str, host_port: u16) {
    let mut state = setup.runtime.state();
    let info = state.containers.get_mut(container).unwrap();
    info.published.insert(setup.app.spec.port, host_port);
}

pub(super) async fn wait_until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
    for _ in 0..500 {
        if ready() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("timed out: {what}")
}

/// Starts a deployment and returns it while its job runs.
async fn start(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
    let (app, manual) = (setup.app.id, DeploymentTrigger::Manual);
    setup.platform.deploy(app, "alice", manual).await
}

/// Starts a deployment whose container never passes its health check, and returns it as soon
/// as that container runs.
async fn start_unhealthy(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
    setup.runtime.state().host_port = app_server(503).await?;
    let entry = start(setup).await?;
    let name = container_of(setup, &entry);
    wait_until("the new container runs", || is_running(setup, &name)).await?;
    Ok(entry)
}

/// Waits until the job of a cancelled deployment released the app.
async fn released(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
    tokio::time::timeout(Duration::from_secs(10), finished(setup, id))
        .await
        .context("the cancelled job still holds the app")?
}

async fn cancel(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
    let cancelled = setup.platform.cancel_deployment(id, "bob").await?;
    assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
    let ended = released(setup, id).await?;
    assert_eq!(ended.status, DeploymentStatus::Cancelled);
    assert_eq!(ended.message.as_deref(), Some("Cancelled by bob"));
    Ok(ended)
}

/// Asserts that `first` serves again and is the only deployment with a container. The caller
/// calls it as soon as the app is free, because the next deployment may start from there on.
async fn assert_serves_again(setup: &Setup, first: &DeploymentEntry) -> anyhow::Result<()> {
    let container = container_of(setup, first);
    assert_eq!(setup.runtime.names(), std::slice::from_ref(&container));
    assert!(is_running(setup, &container));
    let first = setup.platform.deployment(first.id).await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    Ok(())
}

/// A cancelled deployment changes nothing: the old container, which gave its host port to the
/// new one, runs again before the app is free, and its requests reach it on the port that
/// Docker gave it at its new start.
#[tokio::test]
async fn a_cancel_brings_the_old_container_and_its_route_back() -> anyhow::Result<()> {
    let (command, mut commands) = mpsc::channel(64);
    let setup = setup_on(command, host_port_request()?, check_health_long).await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    let old = container_of(&setup, &first);
    let old_port = route_port(&mut commands)?;

    let second = start_unhealthy(&setup).await?;
    assert!(!is_running(&setup, &old));
    let new_port = app_server(200).await?;
    assert_ne!(new_port, old_port);
    publish_on(&setup, &old, new_port);
    cancel(&setup, second.id).await?;
    assert_serves_again(&setup, &first).await?;
    assert_eq!(route_port(&mut commands)?, new_port);
    Ok(())
}

/// The cancellation can land after the last health check and before the switch. The cancelled
/// deployment must not serve, and its end is the same as that of an earlier cancellation.
#[tokio::test]
async fn a_deployment_cancelled_before_its_switch_does_not_serve() -> anyhow::Result<()> {
    let setup = setup_timed(host_port_request()?, check_health_long).await?;
    let first = deploy(&setup).await?;
    let second = start_unhealthy(&setup).await?;
    let cancelled = DeploymentStatus::Cancelled;
    let store = &setup.platform.store;
    store
        .fail_deployment(second.id, cancelled, "Cancelled by bob", 9)
        .await?;
    let healthy = app_server(200).await?;
    publish_on(&setup, &container_of(&setup, &second), healthy);
    let ended = released(&setup, second.id).await?;
    assert_eq!(ended.status, cancelled);
    assert_eq!(ended.message.as_deref(), Some("Cancelled by bob"));
    assert_serves_again(&setup, &first).await
}

/// A stop of the platform is no decision of a user: the old container comes back, and the
/// next start ends the deployment and reports it.
#[tokio::test]
async fn a_stopped_platform_leaves_the_end_to_the_next_start() -> anyhow::Result<()> {
    let setup = setup_timed(host_port_request()?, check_health_long).await?;
    let first = deploy(&setup).await?;
    let second = start_unhealthy(&setup).await?;
    setup.platform.cancel_all_running_jobs();
    let ended = released(&setup, second.id).await?;
    assert_eq!(ended.status, DeploymentStatus::Deploying);
    assert_serves_again(&setup, &first).await?;
    let unfinished = setup.platform.store.fail_unfinished(9).await?;
    let unfinished = unfinished.iter().map(|d| d.id).collect::<Vec<_>>();
    assert_eq!(unfinished, [second.id]);
    Ok(())
}

/// The server loop stops the platform when a platform setting changes, and it takes no
/// command until the platform stopped. A job that sends one would hold it up for the whole
/// timeout.
#[tokio::test]
async fn a_shutdown_brings_the_old_container_back_without_the_server_loop() -> anyhow::Result<()> {
    let (command, mut commands) = mpsc::channel(64);
    let setup = setup_on(command.clone(), host_port_request()?, check_health_long).await?;
    let first = deploy(&setup).await?;
    start_unhealthy(&setup).await?;
    while commands.try_recv().is_ok() {}
    while command.try_send(ServerCommand::CheckGeoIpUpdate).is_ok() {}
    setup.platform.shutdown(Duration::from_secs(5)).await;
    assert_eq!(setup.platform.active_job_count(), 0);
    let old = container_of(&setup, &first);
    assert_eq!(setup.runtime.names(), std::slice::from_ref(&old));
    assert!(is_running(&setup, &old));
    Ok(())
}

/// Compose stops the old container before the new one starts, so a cancelled deployment has
/// to start the services of the previous one again.
#[tokio::test]
async fn a_cancel_starts_the_previous_compose_deployment_again() -> anyhow::Result<()> {
    let setup = setup_timed(compose_request()?, check_health_long).await?;
    let first = deploy_mode(&setup, "blue").await?;
    let second = start_unhealthy(&setup).await?;
    cancel(&setup, second.id).await?;
    assert_serves_again(&setup, &first).await?;
    assert!(checkout_dir(&setup, &first).exists());
    assert!(!checkout_dir(&setup, &second).exists());
    Ok(())
}

/// The same holds when the cancellation stops `docker compose up` itself, after it removed
/// the old containers.
#[tokio::test]
async fn a_cancel_during_compose_up_starts_the_previous_one_again() -> anyhow::Result<()> {
    let setup = setup_timed(compose_request()?, check_health_long).await?;
    let first = deploy_mode(&setup, "blue").await?;
    setup.compose.state().up_delay = Some(Duration::from_secs(60));
    let second = start(&setup).await?;
    wait_until("the old container goes", || {
        setup.runtime.names().is_empty()
    })
    .await?;
    cancel(&setup, second.id).await?;
    assert_serves_again(&setup, &first).await?;
    assert!(!checkout_dir(&setup, &second).exists());
    Ok(())
}

/// Without a previous deployment nothing has to run, so a cancelled one leaves none of its
/// services and no checkout.
#[tokio::test]
async fn a_cancel_takes_a_first_compose_deployment_down() -> anyhow::Result<()> {
    let setup = setup_timed(compose_request()?, check_health_long).await?;
    let first = start_unhealthy(&setup).await?;
    cancel(&setup, first.id).await?;
    assert!(setup.runtime.names().is_empty());
    let calls = setup.compose.state().calls.clone();
    assert_eq!(calls.last(), Some(&format!("down {}", project(&setup))));
    assert!(!checkout_dir(&setup, &first).exists());
    Ok(())
}

/// A cancelled deployment must not leave its pre-deploy hook running, which could change the
/// data of the old container.
#[tokio::test]
async fn a_cancel_removes_the_container_of_a_running_hook() -> anyhow::Result<()> {
    let setup = setup_timed(hook_request(), check_health_long).await?;
    let first = deploy(&setup).await?;
    setup.runtime.state().hook_hang = true;
    let second = start(&setup).await?;
    let hook = format!("r3v3rs3-hook-{}-{}", setup.app.id, second.id);
    wait_until("the hook runs", || is_running(&setup, &hook)).await?;
    cancel(&setup, second.id).await?;
    assert_serves_again(&setup, &first).await
}

/// A failed deployment leaves nothing behind: a hook container that Docker creates but cannot
/// start goes away too, because no later deployment uses its name again.
#[tokio::test]
async fn a_hook_that_cannot_start_leaves_no_container() -> anyhow::Result<()> {
    let setup = setup_with(hook_request()).await?;
    setup.runtime.state().start_error = Some("exec format error".into());
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    let message = failed.message.context("message")?;
    assert!(message.contains("exec format error"), "{message}");
    assert!(setup.runtime.names().is_empty());
    Ok(())
}

/// A user stopped the app, and only a deployment that serves or a start runs it again. The
/// containers of the previous deployment come back for that start, but they do not run.
#[tokio::test]
async fn a_cancel_leaves_a_stopped_compose_app_stopped() -> anyhow::Result<()> {
    let setup = setup_timed(compose_request()?, check_health_long).await?;
    let first = deploy_mode(&setup, "blue").await?;
    setup.platform.stop_app(setup.app.id).await?;
    let second = start_unhealthy(&setup).await?;
    cancel(&setup, second.id).await?;
    assert!(setup.platform.app(setup.app.id).await?.stopped);
    let old = container_of(&setup, &first);
    assert_eq!(setup.runtime.names(), std::slice::from_ref(&old));
    assert!(!is_running(&setup, &old));
    setup.platform.start_app(setup.app.id).await?;
    assert_serves_again(&setup, &first).await
}

/// The checkout of a build exists only during the build, also when a cancellation ends it.
#[tokio::test]
async fn a_cancel_during_a_build_removes_its_checkout() -> anyhow::Result<()> {
    let setup = setup_with(git_request()?).await?;
    setup.runtime.state().build_hang = true;
    let entry = start(&setup).await?;
    let dir = setup.platform.build_dir.join(entry.id.to_string());
    let dockerfile = dir.join("src/app/Dockerfile");
    wait_until("the checkout exists", || dockerfile.exists()).await?;
    cancel(&setup, entry.id).await?;
    assert!(!dir.exists());
    Ok(())
}

#[tokio::test]
async fn an_app_runs_one_pipeline_at_a_time() -> anyhow::Result<()> {
    let setup = setup().await?;
    let lock = setup.platform.lock_app(&setup.app)?;
    let deploy = setup
        .platform
        .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
        .await;
    let delete = setup.platform.delete_app(setup.app.id).await;
    for result in [deploy.map(|_| ()), delete.map(|_| ())] {
        let err = result.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::AppBusy { .. }));
    }
    assert!(setup.platform.deployments(setup.app.id).await?.is_empty());
    drop(lock);
    assert!(setup.platform.lock_app(&setup.app).is_ok());
    Ok(())
}

#[tokio::test]
async fn database_backup_and_restore_respect_app_lock() -> anyhow::Result<()> {
    let setup = setup().await?;
    let lock = setup.platform.lock_app(&setup.app)?;
    let backup = setup.platform.run_backup(setup.app.id).await;
    let err = backup.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::AppBusy { .. }));

    let restore = setup.platform.restore_backup(setup.app.id, "fake").await;
    let err = restore.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::AppBusy { .. }));

    // An archive call reaches the lock only for an engine with a log archive; the app of
    // the setup has no engine, so the stored record becomes a PostgreSQL database.
    let mut database = setup.app.clone();
    database.spec.database = Some("postgres".into());
    setup.platform.store.update_app(&database).await?;
    let archive = setup.platform.archive_wal(setup.app.id).await;
    let err = archive.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");

    drop(lock);
    assert!(setup.platform.lock_app(&setup.app).is_ok());
    Ok(())
}

/// A cancellation can arrive after the deployment is stored and before its job has the
/// token that a cancellation fires. The answer says cancelled, so the job must pull no
/// image, stop no old container and create no new one when it starts.
#[tokio::test]
async fn a_deployment_cancelled_before_its_job_starts_creates_no_container() -> anyhow::Result<()> {
    let setup = cancelled_before_its_job(request("shop")).await?;
    let created = setup.runtime.state().specs.len();
    let pulled = setup.runtime.state().images.len();
    assert_eq!((created, pulled), (0, 0), "containers and images");
    Ok(())
}

/// The same cancellation for the two app kinds that work before their first container: a
/// Git app must fetch no source and build no image, and a Compose app must run no command.
#[tokio::test]
async fn a_deployment_cancelled_before_its_job_starts_builds_nothing() -> anyhow::Result<()> {
    let git = cancelled_before_its_job(git_request()?).await?;
    let fetched = git.fetcher.state().fetched.len();
    let built = git.runtime.state().builds.len();
    assert_eq!(
        (fetched, built),
        (0, 0),
        "fetches and builds of the Git app"
    );

    let stack = cancelled_before_its_job(compose_request()?).await?;
    let fetched = stack.fetcher.state().fetched.len();
    let calls = stack.compose.state().calls.clone();
    assert_eq!((fetched, calls), (0, Vec::new()), "the Compose app");
    Ok(())
}

/// Stores a deployment of the app, cancels it while it has no job, then runs its job to
/// the end. The stored cancellation must stay as it is.
async fn cancelled_before_its_job(app: AppRequest) -> anyhow::Result<Setup> {
    let setup = setup_with(app).await?;
    let app = &setup.app;
    let new = NewDeployment::new(app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
    setup.platform.store.insert_deployment(&new).await?;
    let cancelled = setup.platform.cancel_deployment(new.id, "lead").await?;
    assert_eq!(cancelled.status, DeploymentStatus::Cancelled);

    let entry = setup.platform.deployment(new.id).await?;
    let job = setup
        .platform
        .build_approval_job(&entry, app, app.spec.clone(), Vec::new())?;
    setup.platform.run_pipeline(&job).await;

    let stored = setup.platform.deployment(new.id).await?;
    assert_eq!(stored.status, DeploymentStatus::Cancelled);
    assert_eq!(stored.message.as_deref(), Some("Cancelled by lead"));
    Ok(setup)
}
