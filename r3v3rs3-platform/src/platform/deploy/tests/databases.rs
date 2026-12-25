//! Tests of the connection between an app and its database.

use super::compose::{checkout_dir, compose_request};
use super::*;

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn apps_share_a_network_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let checks = match running_redis(&platform, "cache-db", |request| {
        request.spec.database = Some("redis".into());
    })
    .await
    {
        Ok((db, _)) => check_shared_network(&platform, db.id).await,
        Err(err) => Err(err),
    };
    // A failed check reports its own error; the cleanup still runs.
    let cleanup = remove_test_apps(&platform).await;
    checks.and(cleanup)
}

#[tokio::test]
async fn a_deployment_injects_the_connection_of_its_database() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let entry = platform
        .deploy(linked.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(&platform, &[db_id, linked.id], entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Running);

    let created = runtime
        .state()
        .specs
        .last()
        .cloned()
        .context("the created container")?;
    // The app and the database are on the shared network, and the database answers to its
    // host name there: the published port of the host is not reachable from a container.
    let shared: NetworkName = SHARED_NETWORK.parse()?;
    assert_eq!(created.network.as_ref(), Some(&shared));
    assert!(created.extra_networks.is_empty());
    assert_eq!(created.aliases, vec![app_host(linked.id)]);
    let db_spec = runtime
        .state()
        .specs
        .iter()
        .find(|spec| spec.labels.get(APP_LABEL) == Some(&db_id.to_string()))
        .cloned()
        .context("the database container")?;
    assert_eq!(db_spec.aliases, vec![app_host(db_id)]);
    assert_eq!(db_spec.network.as_ref(), Some(&shared));
    let db_host = app_host(db_id);
    let env = |key: &str| {
        created
            .env
            .iter()
            .find(|var| var.key.as_str() == key)
            .map(|var| var.value.clone())
    };
    assert_eq!(
        env("DATABASE_URL").as_deref(),
        Some(&*format!(
            "postgres://postgres:s3cret@{db_host}:5432/postgres"
        ))
    );
    assert_eq!(env("POSTGRES_HOST").as_deref(), Some(db_host.as_str()));
    assert_eq!(env("POSTGRES_PORT").as_deref(), Some("5432"));
    assert_eq!(env("POSTGRES_USER").as_deref(), Some("postgres"));
    assert_eq!(env("POSTGRES_PASSWORD").as_deref(), Some("s3cret"));
    assert_eq!(env("POSTGRES_DATABASE").as_deref(), Some("postgres"));

    // A database that an app uses cannot be deleted.
    let err = platform.delete_app(db_id).await.unwrap_err();
    let err = err.downcast::<Error>().context("an api error")?;
    assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");
    Ok(())
}

/// The Compose app `stack` of `compose_request` on a platform whose database `main-db` runs
/// with the root password `s3cret`. Both belong to one project environment, so the app
/// connects as root. Returns the setup and the id of the database.
async fn setup_compose_with_database() -> anyhow::Result<(Setup, ShortId)> {
    catalog();
    let setup = setup_with(compose_request()?).await?;
    let scope = test_project(&setup.platform, "Shop").await?;
    let (db, _) = running_database(&setup.platform, scope).await?;
    let mut stack = AppRequest {
        name: setup.app.name.clone(),
        target: setup.app.target,
        spec: setup.app.spec.clone(),
    };
    (stack.spec.project_id, stack.spec.environment_id) = scope;
    stack.spec.uses_database = Some(db.id);
    setup.platform.update_app(setup.app.id, stack, 3).await?;
    Ok((setup, db.id))
}

/// The `DATABASE_URL` of `main-db`: the database answers to its host name on the shared
/// network, on its container port.
fn database_url(db: ShortId) -> (String, String) {
    let url = format!("postgres://postgres:s3cret@{}:5432/postgres", app_host(db));
    ("DATABASE_URL".to_string(), url)
}

/// `uses_database` gives an app the connection of its database. A Compose app must get it
/// like an image app: as variables that its Compose file can interpolate and that its
/// traffic service receives, with that service on the shared network, where the database
/// answers. The values stay out of the override file, which is on the disk.
#[tokio::test]
async fn a_compose_deployment_gets_the_connection_of_its_database() -> anyhow::Result<()> {
    let (setup, db) = setup_compose_with_database().await?;
    let entry = deploy(&setup).await?;
    assert_eq!(entry.status, DeploymentStatus::Running, "{entry:?}");
    let env = setup.compose.state().env.clone();
    assert!(env.contains(&database_url(db)));
    assert!(env.contains(&("POSTGRES_HOST".to_string(), app_host(db))));

    let written = std::fs::read(checkout_dir(&setup, &entry).join(OVERRIDE_FILE))?;
    let text = String::from_utf8(written)?;
    assert!(!text.contains("s3cret"));
    let document: serde_json::Value = serde_json::from_str(&text.replacen("!override ", "", 1))?;
    let web = &document["services"]["web"];
    let names = web["environment"]
        .as_array()
        .context("the variable names")?;
    assert!(names.contains(&"DATABASE_URL".into()), "{names:?}");
    assert!(web["networks"].get(SHARED_NETWORK).is_some(), "{web}");
    Ok(())
}

/// A failed deployment starts the services of the previous one again. They must get the
/// connection of the database again, or the restored app runs without its database.
#[tokio::test]
async fn the_restored_compose_services_keep_the_connection_of_their_database() -> anyhow::Result<()>
{
    let (setup, db) = setup_compose_with_database().await?;
    let first = deploy(&setup).await?;
    assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");

    setup.runtime.state().host_port = app_server(503).await?;
    let failed = deploy(&setup).await?;
    assert_eq!(failed.status, DeploymentStatus::Failed);
    let project = project(&setup);
    let calls = ["config", "up", "config", "up", "up"].map(|call| format!("{call} {project}"));
    {
        let compose = setup.compose.state();
        assert_eq!(compose.calls, calls);
        assert!(compose.env.contains(&database_url(db)));
    }
    let first = container_of(&setup, &first);
    assert!(setup.runtime.names().contains(&first));
    Ok(())
}

/// The last captured command ran the tenant script of PostgreSQL with the root password
/// in its environment, and the script with the passwords left the container again.
fn assert_tenant_script_ran(runtime: &FakeRuntime) -> anyhow::Result<()> {
    let state = runtime.state();
    let (_, command, env) = state.execs.last().context("the tenant script")?;
    anyhow::ensure!(command.join(" ").contains("psql"), "{command:?}");
    anyhow::ensure!(env == &["PGPASSWORD=s3cret".to_string()], "{env:?}");
    anyhow::ensure!(state.files.is_empty(), "the script stayed in the container");
    Ok(())
}

/// The prune policy documents its log limits as the limits of new containers, so a saved
/// change must reach the container of the next deployment, and a policy without limits
/// leaves the choice to the runtime.
#[tokio::test]
async fn a_new_container_takes_the_log_limits_of_the_prune_policy() -> anyhow::Result<()> {
    use r3v3rs3_api::platform::PrunePolicy;
    let setup = setup().await?;
    let limits = |size: Option<&str>, files: Option<&str>| PrunePolicy {
        container_log_max_size: size.map(str::to_string),
        container_log_max_file: files.map(str::to_string),
        ..PrunePolicy::default()
    };
    let created = |setup: &Setup| -> anyhow::Result<(Option<String>, Option<String>)> {
        let state = setup.runtime.state();
        let spec = state.specs.last().context("the created container")?;
        Ok((spec.log_max_size.clone(), spec.log_max_file.clone()))
    };
    setup
        .platform
        .update_prune_policy(limits(Some("10m"), Some("5")))
        .await?;
    deploy(&setup).await?;
    assert_eq!(
        created(&setup)?,
        (Some("10m".to_string()), Some("5".to_string()))
    );

    setup
        .platform
        .update_prune_policy(limits(None, None))
        .await?;
    deploy(&setup).await?;
    assert_eq!(created(&setup)?, (None, None));
    Ok(())
}

/// The DATABASE_URL of the newest container.
fn last_database_url(runtime: &FakeRuntime) -> anyhow::Result<String> {
    let state = runtime.state();
    let created = state.specs.last().context("the created container")?;
    created
        .env
        .iter()
        .find(|var| var.key.as_str() == "DATABASE_URL")
        .map(|var| var.value.clone())
        .context("DATABASE_URL")
}

#[tokio::test]
async fn an_app_on_a_shared_database_connects_as_its_own_tenant() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    deploy_running(&platform, linked.id, db_id).await?;

    let tenant = super::super::super::tenant::tenant_name(linked.id, None, None);
    let password = platform
        .tenant_password(db_id, &tenant)
        .await?
        .context("the stored tenant password")?;
    // The app gets its own user and database, never the root account of the server.
    let db_host = app_host(db_id);
    assert_eq!(
        last_database_url(&runtime)?,
        format!("postgres://{tenant}:{password}@{db_host}:5432/{tenant}")
    );
    assert_tenant_script_ran(&runtime)
}

#[tokio::test]
async fn a_second_deployment_keeps_the_password_of_the_tenant() -> anyhow::Result<()> {
    let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let tenant = super::super::super::tenant::tenant_name(linked.id, None, None);
    deploy_running(&platform, linked.id, db_id).await?;
    let first = platform.tenant_password(db_id, &tenant).await?;
    // The running app keeps working while the next deployment starts.
    deploy_running(&platform, linked.id, db_id).await?;
    assert!(first.is_some());
    assert_eq!(platform.tenant_password(db_id, &tenant).await?, first);
    assert_eq!(platform.tenants(db_id).await?, vec![tenant]);
    Ok(())
}

#[tokio::test]
async fn two_projects_on_one_shared_database_get_two_tenants() -> anyhow::Result<()> {
    let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    // An app of another project may use the shared server.
    let scope = test_project(&platform, "Blog").await?;
    let mut other = request("blog-web");
    (other.spec.project_id, other.spec.environment_id) = scope;
    other.spec.uses_database = Some(db_id);
    other.spec.health_check_path = Some("/healthz".into());
    let other = platform.add_app(other, 3).await?;

    deploy_running(&platform, linked.id, db_id).await?;
    deploy_running(&platform, other.id, db_id).await?;
    let mut expected = vec![
        super::super::super::tenant::tenant_name(linked.id, None, None),
        super::super::super::tenant::tenant_name(other.id, scope.0, scope.1),
    ];
    expected.sort();
    assert_eq!(platform.tenants(db_id).await?, expected);
    Ok(())
}

#[test]
fn only_redis_reads_its_password_on_the_start_command() {
    let command = database_command(Some("redis"), true).expect("the redis command");
    let shell = command.join(" ");
    assert!(shell.contains("--aclfile \"$f\""), "{shell}");
    // A file without a default user would open the server without a password.
    assert!(shell.contains("grep -q '^user default '"), "{shell}");
    // The value stays in the environment, out of the container spec.
    assert!(
        shell.contains("printf %s \"$REDIS_PASSWORD\" | sha256sum"),
        "{shell}"
    );
    assert_eq!(database_command(None, true), None);
}

/// A MongoDB replica set names its member by the alias on the shared network, which a
/// client through the published port cannot resolve; with `directConnection=true` the
/// driver stays on the host it was given (measured with mongosh against mongo:8). The
/// other engines keep their plain URL.
#[test]
fn a_mongodb_url_connects_to_the_given_host_only() {
    catalog();
    let mongo = r3v3rs3_api::platform::engine_info("mongodb").unwrap();
    let mut credentials = super::super::super::tenant::Credentials {
        user: "root".into(),
        password: "pw".into(),
        database: "admin".into(),
        database_in_url: true,
        key_prefix: None,
    };
    assert_eq!(
        format_url(&mongo, "127.0.0.1", 27017, &credentials),
        "mongodb://root:pw@127.0.0.1:27017/admin?directConnection=true"
    );
    credentials.database_in_url = false;
    assert_eq!(
        format_url(&mongo, "127.0.0.1", 27017, &credentials),
        "mongodb://root:pw@127.0.0.1:27017/?directConnection=true"
    );
    let postgres = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    credentials.database_in_url = true;
    assert_eq!(
        format_url(&postgres, "db", 5432, &credentials),
        "postgres://root:pw@db:5432/admin"
    );
}

/// The archive of a PostgreSQL server lives in a volume that only the local target pulls;
/// on an agent the command must leave archiving off, or the files fill the agent disk.
#[test]
fn postgres_archives_its_wal_only_on_the_local_target() {
    assert_eq!(database_command(Some("postgres"), false), None);
    let command = database_command(Some("postgres"), true).expect("the archive command");
    let shell = command.join(" ");
    // A fresh named volume belongs to root, and the server runs as postgres.
    assert!(
        shell.contains("chown postgres:postgres /wal-archive"),
        "{shell}"
    );
    // The pull loop must never read a file that is still being copied.
    assert!(shell.contains("%f.tmp && mv"), "{shell}");
}

/// `setup_with_database` with the app deployed once.
pub(super) async fn deployed_with_database(
    in_project: bool,
) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir, u16)> {
    let (platform, runtime, linked, dir, host_port) = setup_with_database(in_project).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    deploy_running(&platform, linked.id, db_id).await?;
    Ok((platform, runtime, linked, dir, host_port))
}

/// Waits until no app of `apps` runs a pipeline.
pub(super) async fn idle(platform: &Platform, apps: &[ShortId]) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    while tokio::time::Instant::now() < deadline {
        if !apps.iter().any(|app| platform.busy_apps().contains(app)) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bail!("the apps {apps:?} did not settle")
}

#[tokio::test]
async fn an_administrator_reads_the_root_account_and_every_tenant() -> anyhow::Result<()> {
    let (platform, _runtime, linked, _dir, host_port) = deployed_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let accounts = platform.database_accounts(db_id).await?;
    assert_eq!(
        accounts.root.url,
        format!("postgres://postgres:s3cret@127.0.0.1:{host_port}/postgres")
    );
    assert_eq!(accounts.root.tenant, None);

    let tenant = super::super::super::tenant::tenant_name(linked.id, None, None);
    let password = platform.tenant_password(db_id, &tenant).await?;
    let [account] = accounts.tenants.as_slice() else {
        bail!("one tenant: {:?}", accounts.tenants);
    };
    assert_eq!(account.tenant.as_deref(), Some(tenant.as_str()));
    assert_eq!(Some(account.password.clone()), password);
    assert_eq!(
        account.url,
        format!(
            "postgres://{tenant}:{}@127.0.0.1:{host_port}/{tenant}",
            account.password
        )
    );
    let expected = r3v3rs3_api::platform::DatabaseTenant {
        name: tenant,
        apps: vec![linked.id],
    };
    assert_eq!(platform.database_tenants(db_id).await?, vec![expected]);
    Ok(())
}

#[tokio::test]
async fn a_new_tenant_password_reaches_the_database_and_redeploys_its_apps() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, host_port) = deployed_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let tenant = super::super::super::tenant::tenant_name(linked.id, None, None);
    let old = platform.tenant_password(db_id, &tenant).await?;
    let reset = platform
        .reset_database_password(db_id, Some(&tenant), "alice")
        .await?;
    let new = reset.account.password.clone();
    assert_ne!(Some(new.clone()), old);
    assert_eq!(platform.tenant_password(db_id, &tenant).await?, Some(new));
    assert_eq!(reset.redeployed, vec![linked.id]);
    assert!(reset.failed.is_empty());
    assert_tenant_script_ran(&runtime)?;

    // The new deployment of the app connects with the new password.
    idle(&platform, &[db_id, linked.id]).await?;
    // The account names the published port of the host; the app the database network.
    let url = reset.account.url.replace(
        &format!("127.0.0.1:{host_port}"),
        &format!("{}:5432", app_host(db_id)),
    );
    assert_eq!(last_database_url(&runtime)?, url);
    Ok(())
}

#[tokio::test]
async fn a_new_root_password_reaches_the_apps_of_the_project() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let reset = platform
        .reset_database_password(db_id, None, "alice")
        .await?;
    let new = reset.account.password.clone();
    assert_ne!(new, "s3cret");
    // The root script signs in with the old password.
    assert_tenant_script_ran(&runtime)?;
    let info = r3v3rs3_api::platform::engine_info("postgres").context("the engine")?;
    assert_eq!(platform.open_password(db_id, &info).await?, new);
    assert_eq!(reset.redeployed, vec![linked.id]);

    idle(&platform, &[db_id, linked.id]).await?;
    assert_eq!(
        last_database_url(&runtime)?,
        format!(
            "postgres://postgres:{new}@{}:5432/postgres",
            app_host(db_id)
        )
    );
    Ok(())
}

#[tokio::test]
async fn a_root_password_that_the_database_refuses_keeps_the_old_one() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    runtime.state().hook_fail = true;
    assert!(
        platform
            .reset_database_password(db_id, None, "alice")
            .await
            .is_err()
    );
    let info = r3v3rs3_api::platform::engine_info("postgres").context("the engine")?;
    assert_eq!(platform.open_password(db_id, &info).await?, "s3cret");
    Ok(())
}

/// The request that keeps an app and removes its database.
fn without_database(app: &AppEntry) -> r3v3rs3_api::platform::AppRequest {
    let mut spec = app.spec.clone();
    spec.uses_database = None;
    r3v3rs3_api::platform::AppRequest {
        name: app.name.clone(),
        target: app.target,
        spec,
    }
}

#[tokio::test]
async fn only_a_tenant_without_apps_can_be_deleted() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(false).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let tenant = super::super::super::tenant::tenant_name(linked.id, None, None);
    let err = platform.delete_database_tenant(db_id, &tenant).await;
    let err = err.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");

    platform
        .update_app(linked.id, without_database(&linked), 3)
        .await?;
    platform.delete_database_tenant(db_id, &tenant).await?;
    assert!(platform.tenants(db_id).await?.is_empty());
    assert_tenant_script_ran(&runtime)?;

    let err = platform.delete_database_tenant(db_id, &tenant).await;
    let err = err.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::IdNotFound { .. }), "{err}");
    Ok(())
}

async fn add_and_deploy_replica(
    platform: &Arc<Platform>,
    db_id: ShortId,
) -> anyhow::Result<(ShortId, u16)> {
    let replica_port = std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port();
    let primary = platform.app(db_id).await?;
    let mut replica_req = request("db-replica");
    replica_req.spec.project_id = primary.spec.project_id;
    replica_req.spec.environment_id = primary.spec.environment_id;
    replica_req.spec.host_port = Some(replica_port);
    replica_req.spec.replica_of = Some(db_id);
    let replica = platform.add_app(replica_req, 3).await?;
    let rep_dep = platform
        .deploy(replica.id, "alice", DeploymentTrigger::Manual)
        .await?;
    settled(platform, &[db_id, replica.id], rep_dep.id).await?;
    Ok((replica.id, replica_port))
}

#[tokio::test]
async fn a_deployment_injects_read_replicas_connection_urls() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let (rep_id, _replica_host_port) = add_and_deploy_replica(&platform, db_id).await?;
    let replica_port = platform.app(rep_id).await?.spec.port;

    let entry = platform
        .deploy(linked.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(&platform, &[db_id, rep_id, linked.id], entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Running);

    let created = runtime
        .state()
        .specs
        .last()
        .cloned()
        .context("the created container")?;

    let env = |key: &str| {
        created
            .env
            .iter()
            .find(|var| var.key.as_str() == key)
            .map(|var| var.value.clone())
    };

    let (db_host, replica_host) = (app_host(db_id), app_host(rep_id));
    assert_eq!(
        env("DATABASE_URL").as_deref(),
        Some(&*format!(
            "postgres://postgres:s3cret@{db_host}:5432/postgres"
        ))
    );
    let read_url = format!("postgres://postgres:s3cret@{replica_host}:{replica_port}/postgres");
    assert_eq!(env("DATABASE_READ_URL").as_deref(), Some(read_url.as_str()));
    assert_eq!(
        env("DATABASE_READ_URLS").as_deref(),
        Some(read_url.as_str())
    );
    assert_eq!(
        env("POSTGRES_READ_HOST").as_deref(),
        Some(replica_host.as_str())
    );
    assert_eq!(
        env("POSTGRES_READ_PORT").as_deref(),
        Some(&*replica_port.to_string())
    );
    // The replica is on the shared network too, so the app needs no other network.
    assert!(created.extra_networks.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_primary_database_with_replicas_cannot_be_deleted() -> anyhow::Result<()> {
    let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let (rep_id, _replica_port) = add_and_deploy_replica(&platform, db_id).await?;
    platform.delete_app(linked.id).await?;

    let err = platform.delete_app(db_id).await.unwrap_err();
    let err = err.downcast::<Error>().context("an api error")?;
    assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");

    platform.delete_app(rep_id).await?;
    platform.delete_app(db_id).await?;
    Ok(())
}

#[tokio::test]
async fn a_deployment_of_a_connected_app_fails_while_the_database_is_down() -> anyhow::Result<()> {
    let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
    let db_id = linked.spec.uses_database.context("the database")?;
    let db_entry = platform
        .store
        .deployments(db_id, 1)
        .await?
        .into_iter()
        .next()
        .context("the database deployment")?;
    let db_container: ContainerName = format!("r3v3rs3-{db_id}-{}", db_entry.id).parse()?;
    runtime
        .stop_container(&db_container, Duration::from_secs(1))
        .await?;

    let entry = platform
        .deploy(linked.id, "alice", DeploymentTrigger::Manual)
        .await?;
    let entry = settled(&platform, &[db_id, linked.id], entry.id).await?;
    assert_eq!(entry.status, DeploymentStatus::Failed);
    let message = entry.message.as_deref().unwrap_or_default();
    assert!(message.contains("is not running"), "{entry:?}");
    Ok(())
}
