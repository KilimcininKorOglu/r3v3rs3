//! Tests of the containers of a deployment.

use super::super::container::{probe, unmounted_volumes};
use super::compose::compose_request;
use super::*;

#[tokio::test]
async fn a_deployment_replaces_the_running_container() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running);
    assert_eq!(
        first.image_digest.as_deref(),
        Some(&*format!("nginx@{DIGEST}"))
    );
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);

    let second = deploy(&setup).await?;
    assert_eq!(second.status, DeploymentStatus::Running);
    let first = setup
        .platform
        .store
        .deployment(first.id)
        .await?
        .context("first")?;
    assert_eq!(first.status, DeploymentStatus::Superseded);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);

    let state = setup.runtime.state();
    let info = &state.containers[&container_of(&setup, &second)];
    assert_eq!(info.labels[APP_LABEL], setup.app.id.to_string());
    assert_eq!(info.labels[DEPLOYMENT_LABEL], second.id.to_string());
    assert!(state.networks.contains(SHARED_NETWORK));
    Ok(())
}

pub(super) fn mount(target: &str) -> anyhow::Result<VolumeMount> {
    Ok(VolumeMount {
        volume: "shop-data".parse()?,
        target: target.parse()?,
        read_only: false,
    })
}

/// Docker behavior, measured on the Docker Engine: an image `VOLUME /scratch/` gets no
/// anonymous volume when `/scratch` is mounted, while a mount on `/var/lib/postgresql`
/// still leaves an anonymous volume on the `VOLUME /var/lib/postgresql/data` below it.
#[test]
fn only_a_mount_on_the_same_path_covers_an_image_volume() -> anyhow::Result<()> {
    let declared = [
        "/scratch/".to_owned(),
        "/var/lib/postgresql/data".to_owned(),
        "/cache".to_owned(),
    ];
    let mounts = [mount("/scratch")?, mount("/var/lib/postgresql")?];
    assert_eq!(
        unmounted_volumes(&declared, &mounts),
        ["/var/lib/postgresql/data", "/cache"]
    );
    assert!(unmounted_volumes(&[], &mounts).is_empty());
    Ok(())
}

/// The data of an image `VOLUME` path without a mount stays in the anonymous volume of the
/// old container, which goes with it, so the user must learn it on the deployment that
/// starts such a container: the deployment message names the path. A mounted path and a
/// database app, whose data directory the platform mounts, get no warning.
#[tokio::test]
async fn a_deployment_names_the_image_volumes_without_a_mount() -> anyhow::Result<()> {
    let setup = setup().await?;
    setup.runtime.state().image_volumes = vec!["/data".into(), "/cache/".into()];
    let warned = deploy(&setup).await?;
    assert_eq!(warned.status, DeploymentStatus::Running);
    let message = warned.message.context("message")?;
    assert!(message.contains("/data, /cache"), "{message}");

    let mut covered = request("covered");
    covered.spec.volumes = vec![mount("/data")?, mount("/cache")?];
    let covered = setup.platform.add_app(covered, 1).await?;
    let entry = setup
        .platform
        .deploy(covered.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(&setup.platform, &[covered.id], entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Running);
    assert_eq!(entry.message, None);
    Ok(())
}

/// The platform mounts the data directory of a database itself, and the anonymous volumes
/// of a database image (the `/data/configdb` of MongoDB) hold no data of the app.
#[tokio::test]
async fn a_database_deployment_gets_no_volume_warning() -> anyhow::Result<()> {
    catalog();
    let (platform, runtime, _dir) = setup_platform().await?;
    runtime.state().image_volumes = vec!["/data/configdb".into()];
    let (db, _) = running_database(&platform, (None, None)).await?;
    let deployments = platform.deployments(db.id).await?;
    let entry = deployments.first().context("deployment")?;
    assert_eq!(entry.status, DeploymentStatus::Running);
    assert_eq!(entry.message, None);
    Ok(())
}

#[tokio::test]
async fn the_log_comes_from_the_running_container() -> anyhow::Result<()> {
    let setup = setup().await?;
    let log = setup.platform.app_log(setup.app.id, 10, None).await?;
    assert_eq!(log.log, "");
    assert!(!log.running);

    let deployment = deploy(&setup).await?;
    let log = setup.platform.app_log(setup.app.id, 10, None).await?;
    assert!(log.running);
    assert_eq!(
        log.log,
        format!("the log of {}\n", container_of(&setup, &deployment))
    );

    let missing = setup.platform.app_log(ShortId::new(), 10, None).await;
    assert!(missing.is_err());
    Ok(())
}

/// The panel asks for the dashboard every 2 to 10 seconds. One answer must read the
/// containers of a Compose project from the Docker Engine once, and it must inspect the
/// services at the same time, so the cost of a poll does not grow with each part and each
/// service.
#[tokio::test]
async fn the_dashboard_reads_the_containers_of_a_compose_app_once() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    deploy(&setup).await?;
    {
        let mut state = setup.runtime.state();
        let web = state.containers.values().next().cloned().context("web")?;
        for service in ["cache", "queue", "worker"] {
            let mut extra = web.clone();
            extra.name = format!("{}-{service}", web.name);
            state.containers.insert(extra.name.clone(), extra);
        }
        state.project_lists = 0;
        state.inspect_delay = Some(Duration::from_millis(300));
    }
    let started = std::time::Instant::now();
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    let elapsed = started.elapsed();
    assert_eq!(summary.services.len(), 4, "{:?}", summary.services);
    assert_eq!(setup.runtime.state().project_lists, 1);
    // Four inspections of 300 ms each, one after the other, take 1200 ms.
    assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");
    Ok(())
}

#[tokio::test]
async fn a_log_that_does_not_answer_leaves_the_dashboard_preview_empty() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert_eq!(
        summary.logs_preview,
        format!("the log of {}\n", container_of(&setup, &deployment))
    );
    assert_eq!(summary.logs_error, None);

    setup.runtime.state().log_delay = Some(Duration::from_secs(3600));
    let started = std::time::Instant::now();
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the dashboard waited for the log"
    );
    assert_eq!(summary.logs_preview, "");
    let error = summary.logs_error.unwrap_or_default();
    assert!(error.contains("did not answer"), "{error}");
    assert!(summary.running_deployment.is_some(), "the other parts load");
    Ok(())
}

/// A part that the container runtime did not answer must not read as an empty part of a
/// healthy app: the dashboard names it, and the parts that were read stay.
#[tokio::test]
async fn the_dashboard_names_the_parts_it_could_not_read() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert_eq!(summary.unavailable, []);

    setup.runtime.state().stats_error = Some("the stats request timed out".into());
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert_eq!(summary.unavailable, [AppDashboardSection::Diagnostics]);
    assert_eq!(summary.diagnostics, None);
    assert!(summary.log_size_bytes.is_some(), "the log size was read");

    {
        let mut state = setup.runtime.state();
        state.stats_error = None;
        state.log_info_error = Some("the log file cannot be read".into());
    }
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert_eq!(summary.unavailable, [AppDashboardSection::LogSize]);
    assert_eq!(summary.log_size_bytes, None);
    assert!(summary.diagnostics.is_some(), "the diagnostics were read");
    Ok(())
}

/// The services of a Compose app come from the container list of its project. When the
/// runtime does not answer, the services and the log size are unread, not empty, and the
/// response names each part once.
#[tokio::test]
async fn the_dashboard_names_the_unread_services_of_a_compose_app() -> anyhow::Result<()> {
    let setup = setup_with(compose_request()?).await?;
    deploy(&setup).await?;
    setup.runtime.state().broken = true;
    let summary = setup.platform.app_dashboard(setup.app.id).await?;
    assert_eq!(
        summary.unavailable,
        [
            AppDashboardSection::Services,
            AppDashboardSection::LogSize,
            AppDashboardSection::Diagnostics
        ]
    );
    assert!(summary.services.is_empty());
    assert_eq!(summary.log_size_bytes, None);
    assert!(
        summary.running_deployment.is_some(),
        "the database parts load"
    );
    Ok(())
}

/// Runs one collector round for a container that received `rx` bytes since its start, or
/// whose stats read fails, and returns the received bytes of every recorded sample.
async fn metric_round(
    setup: &Setup,
    previous: &super::super::super::metrics::Previous,
    rx: Option<u64>,
) -> anyhow::Result<Vec<u64>> {
    {
        let mut state = setup.runtime.state();
        state.stats_error = rx
            .is_none()
            .then(|| "the stats request timed out".to_string());
        state.stats.net_rx_bytes = rx.unwrap_or(0);
    }
    // Each sample gets its own millisecond, so the samples read back in their order.
    tokio::time::sleep(Duration::from_millis(2)).await;
    super::super::super::metrics::collect_round(&setup.platform, previous).await?;
    let rows = setup.platform.store.app_metrics(setup.app.id, 0).await?;
    Ok(rows.iter().map(|row| row.rx_bytes).collect())
}

/// A stats read that fails must not become a sample. A zero in its place reads as a real
/// value, and the next good round would then count every byte since the container started
/// as new traffic.
#[tokio::test]
async fn a_failed_stats_read_records_no_sample_and_no_traffic_spike() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    let previous = super::super::super::metrics::Previous::default();
    assert_eq!(metric_round(&setup, &previous, Some(1_000)).await?, [0]);
    assert_eq!(
        metric_round(&setup, &previous, Some(1_500)).await?,
        [0, 500]
    );
    assert_eq!(metric_round(&setup, &previous, None).await?, [0, 500]);
    // 300 bytes arrived since the last round that was read, not 1800.
    assert_eq!(
        metric_round(&setup, &previous, Some(1_800)).await?,
        [0, 500, 300]
    );
    Ok(())
}

/// The diagnostics must not call a container healthy whose usage could not be read. A
/// failed read must also not hide that the kernel killed the container for its memory: an
/// exited container has no usage, and its OOM mark comes from the inspection.
#[tokio::test]
async fn the_diagnostics_report_a_failed_stats_read() -> anyhow::Result<()> {
    let setup = setup().await?;
    let deployment = deploy(&setup).await?;
    setup.runtime.state().stats_error = Some("the stats request timed out".into());
    let unread = setup.platform.app_resource_diagnostics(setup.app.id).await;
    assert!(unread.is_err(), "{unread:?}");

    {
        let mut state = setup.runtime.state();
        let container = state
            .containers
            .get_mut(&container_of(&setup, &deployment))
            .context("the container of the deployment")?;
        container.running = false;
        container.oom_killed = true;
        container.exit_code = 137;
    }
    let killed = setup
        .platform
        .app_resource_diagnostics(setup.app.id)
        .await?;
    assert_eq!(
        killed.status,
        r3v3rs3_api::container::ResourceHealthStatus::OomKilled
    );
    assert!(killed.oom_killed);
    Ok(())
}

#[tokio::test]
async fn a_failed_deployment_keeps_the_old_container() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy(&setup).await?;

    setup.runtime.state().crash = true;
    let crashed = deploy(&setup).await?;
    assert_eq!(crashed.status, DeploymentStatus::Failed);
    let message = crashed.message.context("message")?;
    assert!(message.contains("exit code 1"), "{message}");
    assert!(message.contains("the log of"), "{message}");

    setup.runtime.state().crash = false;
    setup.runtime.state().host_port = app_server(503).await?;
    let unhealthy = deploy(&setup).await?;
    assert_eq!(unhealthy.status, DeploymentStatus::Failed);
    let message = unhealthy.message.context("message")?;
    assert!(message.contains("health check"), "{message}");

    let first = setup
        .platform
        .store
        .deployment(first.id)
        .await?
        .context("first")?;
    assert_eq!(first.status, DeploymentStatus::Running);
    assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
    Ok(())
}

/// Deploys the app with `MODE` set to `value`.
pub(super) async fn deploy_mode(setup: &Setup, value: &str) -> anyhow::Result<DeploymentEntry> {
    let env = EnvEntry {
        key: "MODE".parse()?,
        value: Some(value.into()),
        secret: true,
    };
    setup.platform.set_env(setup.app.id, vec![env]).await?;
    deploy(setup).await
}

#[tokio::test]
async fn a_rollback_repeats_the_digest_and_the_environment() -> anyhow::Result<()> {
    let setup = setup().await?;
    let first = deploy_mode(&setup, "blue").await?;
    deploy_mode(&setup, "green").await?;

    // A rollback does not pull a present digest.
    setup.runtime.state().missing_image = Some("nginx".into());
    let rollback = setup.platform.rollback(first.id, "bob").await?;
    let rollback = finished(&setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running);
    assert_eq!(rollback.trigger, DeploymentTrigger::Rollback);
    assert_eq!(rollback.image_digest, first.image_digest);
    let (_, sealed) = setup
        .platform
        .store
        .deployment_snapshot(rollback.id)
        .await?
        .context("snapshot")?;
    let opened = setup.platform.open_env(setup.app.id, &sealed)?;
    assert_eq!(opened[0].value, "blue");
    Ok(())
}

/// The decision of the user: a rollback restores the containers of an earlier deployment,
/// and the domains stay as they were saved last. The domain list of the old deployment would
/// take a domain that was added later off the air.
#[tokio::test]
async fn a_rollback_keeps_the_domains_that_were_saved_last() -> anyhow::Result<()> {
    let mut shop = request("shop");
    shop.spec.domains = vec!["old.example.com".parse()?];
    let setup = setup_with(shop).await?;
    let first = deploy(&setup).await?;
    store_domain(&setup, "new.example.com").await?;
    deploy(&setup).await?;

    let rollback = setup.platform.rollback(first.id, "bob").await?;
    let rollback = finished(&setup, rollback.id).await?;
    assert_eq!(rollback.status, DeploymentStatus::Running);
    assert_eq!(
        served_domains(&setup).await?,
        ["old.example.com", "new.example.com"]
    );
    Ok(())
}

/// Adds a domain to the stored spec of the app.
pub(super) async fn store_domain(setup: &Setup, domain: &str) -> anyhow::Result<()> {
    let mut app = setup.platform.app(setup.app.id).await?;
    app.spec.domains.push(domain.parse()?);
    setup.platform.store.update_app(&app).await?;
    Ok(())
}

/// The domains of the proxy that the platform publishes for the app.
async fn served_domains(setup: &Setup) -> anyhow::Result<Vec<String>> {
    let (proxies, _) = setup.platform.read_proxies().await?;
    let proxy = proxies.first().context("the app has no proxy")?;
    let r3v3rs3_api::proxy::ProxyKind::Http(http) = &proxy.definition.kind else {
        bail!("not an HTTP proxy");
    };
    Ok(http.vhosts.iter().map(ToString::to_string).collect())
}

#[tokio::test]
async fn a_deployment_without_an_image_cannot_be_rolled_back() -> anyhow::Result<()> {
    let setup = setup().await?;
    setup.runtime.state().missing_image = Some("nginx".into());
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    assert!(failed.image_digest.is_none());
    let err = setup.platform.rollback(failed.id, "bob").await.unwrap_err();
    let err = err.downcast::<Error>()?;
    assert!(matches!(err, Error::RollbackUnavailable { .. }));
    Ok(())
}

#[tokio::test]
async fn deleting_an_app_removes_its_containers_and_its_network() -> anyhow::Result<()> {
    let setup = setup().await?;
    deploy(&setup).await?;
    setup.platform.delete_app(setup.app.id).await?;
    assert!(setup.runtime.names().is_empty());
    // The shared network stays for the other apps; the app had no network of its own.
    let networks = setup.runtime.state().networks.clone();
    assert_eq!(
        networks.into_iter().collect::<Vec<_>>(),
        [SHARED_NETWORK.to_string()]
    );
    Ok(())
}

#[tokio::test]
async fn only_a_deployed_app_needs_docker_for_its_deletion() -> anyhow::Result<()> {
    let setup = setup().await?;
    let blog = setup.platform.add_app(request("blog"), 2).await?;
    deploy(&setup).await?;
    setup.runtime.state().broken = true;
    setup.platform.delete_app(blog.id).await?;
    assert!(setup.platform.delete_app(setup.app.id).await.is_err());
    assert_eq!(setup.platform.apps().await?, vec![setup.app.clone()]);
    Ok(())
}

#[tokio::test]
async fn a_probe_without_a_path_needs_an_open_connection() -> anyhow::Result<()> {
    let timing = Timing::default();
    let port = app_server(200).await?;
    assert!(probe(port, None, &timing).await);
    // A listener that closes every connection, like the Docker userland proxy without an app.
    let closing = TcpListener::bind("127.0.0.1:0").await?;
    let closing_port = closing.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = closing.accept().await {
            drop(stream);
        }
    });
    assert!(!probe(closing_port, None, &timing).await);
    assert!(probe(port, Some("/"), &timing).await);
    Ok(())
}

/// A platform with the app `shop`, which takes pull request previews.
async fn setup_with_previews() -> anyhow::Result<Setup> {
    let mut shop = request("shop");
    shop.spec.preview = Some(r3v3rs3_api::platform::PreviewConfig {
        enabled: true,
        domain_template: None,
    });
    setup_with(shop).await
}

/// The preview of pull request `number` of the app of the setup, as its webhook stores it.
async fn add_preview(setup: &Setup, number: u64) -> anyhow::Result<AppEntry> {
    let mut preview = request(&format!("shop-pr-{number}"));
    preview.spec.health_check_path = Some("/healthz".into());
    preview.spec.preview_of = Some(r3v3rs3_api::platform::PreviewParent {
        parent_id: setup.app.id,
        pr_number: number,
    });
    setup.platform.add_app(preview, 2).await
}

async fn app_ids(setup: &Setup) -> anyhow::Result<Vec<ShortId>> {
    let apps = setup.platform.apps().await?;
    Ok(apps.iter().map(|app| app.id).collect())
}

/// Only the webhook of an app removes its previews (the "Automated Lifecycle" of a preview),
/// and that webhook is gone with the app. So the deletion of an app must take its previews
/// and their containers with it, and must leave the other apps.
#[tokio::test]
async fn deleting_an_app_deletes_its_previews() -> anyhow::Result<()> {
    let setup = setup_with_previews().await?;
    deploy(&setup).await?;
    let preview = add_preview(&setup, 7).await?;
    let manual = DeploymentTrigger::Manual;
    let entry = setup.platform.deploy(preview.id, "alice", manual).await?;
    let entry = settled(&setup.platform, &[preview.id], entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Running);
    let blog = setup.platform.add_app(request("blog"), 3).await?;
    assert_eq!(setup.runtime.names().len(), 2);

    setup.platform.delete_app(setup.app.id).await?;
    assert_eq!(app_ids(&setup).await?, [blog.id]);
    assert!(setup.runtime.names().is_empty());
    Ok(())
}

/// A deletion that cannot remove every preview must change nothing: a preview that a job
/// holds keeps its parent and the other previews.
#[tokio::test]
async fn a_busy_preview_keeps_its_parent() -> anyhow::Result<()> {
    let setup = setup_with_previews().await?;
    let free = add_preview(&setup, 7).await?;
    let held = add_preview(&setup, 8).await?;
    let lock = setup.platform.lock_app(&held)?;
    let refused = setup.platform.delete_app(setup.app.id).await;
    let err = crate::platform::tests::api_error(refused.unwrap_err());
    assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");
    let mut expected = vec![setup.app.id, free.id, held.id];
    expected.sort();
    let mut stored = app_ids(&setup).await?;
    stored.sort();
    assert_eq!(stored, expected);

    drop(lock);
    setup.platform.delete_app(setup.app.id).await?;
    assert!(app_ids(&setup).await?.is_empty());
    Ok(())
}
