//! Tests of clones and of databases restored from S3.

use super::cancel::wait_until;
use super::*;

/// A plain `pg_dumpall` dump.
const CLUSTER_DUMP: &[u8] = b"--\n-- PostgreSQL database cluster dump\n--\n\
        CREATE TABLE users (id int);\n-- PostgreSQL database cluster dump complete\n";

/// Stores a backup of the database, as `run_backup` does. The fake runtime gives no dump.
async fn store_backup(platform: &Platform, db: &AppEntry) -> anyhow::Result<()> {
    let dir = platform.backup_dir.join(db.id.to_string());
    tokio::fs::create_dir_all(&dir).await?;
    let plain = dir.join("plain.sql");
    tokio::fs::write(&plain, CLUSTER_DUMP).await?;
    let gzipped = dir.join("1a2b.dump.gz");
    let (size, sha256) = super::super::super::transfer::gzip_file(&plain, &gzipped).await?;
    let manifest = serde_json::json!({
        "id": "1a2b", "app": db.id, "name": db.name, "engine": "postgres",
        "size": size, "sha256": sha256, "created_at": 1,
    });
    tokio::fs::write(dir.join("1a2b.json"), manifest.to_string()).await?;
    Ok(())
}

/// A running database with one tenant and one backup, and its new clone, which has no
/// deployment yet.
struct CloneSetup {
    platform: Arc<Platform>,
    runtime: Arc<FakeRuntime>,
    source: AppEntry,
    clone: AppEntry,
    _dir: TempDir,
}

async fn clone_setup() -> anyhow::Result<CloneSetup> {
    catalog();
    let (platform, runtime, _dir) = setup_platform().await?;
    let (source, _) = running_database(&platform, (None, None)).await?;
    platform.ensure_tenant(source.id, "a_shop").await?;
    store_backup(&platform, &source).await?;
    let mut request = request("main-db-clone");
    request.spec = source.spec.clone();
    request.spec.host_port = Some(platform.allocate_host_port().await?);
    let clone = platform.add_app(request, 2).await?;
    let password = EnvEntry {
        key: "POSTGRES_PASSWORD".parse()?,
        value: Some("cl0ne".into()),
        secret: true,
    };
    platform.set_env(clone.id, vec![password]).await?;
    Ok(CloneSetup {
        platform,
        runtime,
        source,
        clone,
        _dir,
    })
}

impl CloneSetup {
    async fn start(&self) -> anyhow::Result<DeploymentEntry> {
        self.platform
            .deploy_clone(self.source.id, self.clone.id, "cl0ne", "alice")
            .await
    }

    async fn end(&self, deployment: ShortId) -> anyhow::Result<DeploymentEntry> {
        settled(&self.platform, &[self.clone.id], deployment).await
    }

    /// Starts the clone and returns once its restore command runs, which then waits.
    async fn start_held(&self) -> anyhow::Result<DeploymentEntry> {
        self.runtime.state().exec_hang = Some("psql".into());
        let entry = self.start().await?;
        self.wait_for_exec(entry.id, "psql").await?;
        Ok(entry)
    }

    /// Waits until a command that contains `part` started in the container of the clone.
    async fn wait_for_exec(&self, deployment: ShortId, part: &str) -> anyhow::Result<()> {
        let container = proxy::container_name(self.clone.id, deployment)?;
        wait_until(part, || {
            let state = self.runtime.state();
            let mut execs = state.execs.iter();
            execs.any(|(name, command, _)| {
                name == container.as_str() && command.join(" ").contains(part)
            })
        })
        .await
    }

    async fn assert_serves_nothing(&self) -> anyhow::Result<()> {
        let running = self.platform.store.running_deployment(self.clone.id);
        assert_eq!(running.await?, None);
        Ok(())
    }

    fn assert_no_container(&self, deployment: ShortId) -> anyhow::Result<()> {
        let container = proxy::container_name(self.clone.id, deployment)?;
        let names = self.runtime.names();
        assert!(!names.iter().any(|name| name == container.as_str()));
        Ok(())
    }
}

/// A clone is a copy of its source. One whose restore failed holds no copy, so it must not
/// look like a good one: its deployment fails with the reason of the engine. The database
/// stays, because its deployment holds that reason.
#[tokio::test]
async fn a_failed_restore_fails_the_deployment_of_a_clone() -> anyhow::Result<()> {
    let setup = clone_setup().await?;
    let refusal = "ERROR: role \"shop\" does not exist";
    setup.runtime.state().exec_error = Some(("psql".into(), refusal.into()));
    let entry = setup.start().await?;
    let ended = setup.end(entry.id).await?;
    assert_eq!(ended.status, DeploymentStatus::Failed);
    let message = ended.message.context("the reason")?;
    assert!(message.contains(refusal), "{message}");
    setup.assert_serves_nothing().await?;
    assert_eq!(setup.platform.app(setup.clone.id).await?.id, setup.clone.id);
    setup.assert_no_container(entry.id)
}

/// A clone serves only its complete data, and no other job may change the database before
/// that. The tenants of the source sign in to the clone with the same passwords, so the
/// clone sets these passwords before it serves too.
#[tokio::test]
async fn a_clone_serves_only_after_its_restore() -> anyhow::Result<()> {
    let setup = clone_setup().await?;
    let entry = setup.start_held().await?;
    let held = setup.platform.deployment(entry.id).await?;
    assert_ne!(held.status, DeploymentStatus::Running);
    setup.assert_serves_nothing().await?;
    let manual = DeploymentTrigger::Manual;
    let other = setup.platform.deploy(setup.clone.id, "bob", manual).await;
    let err = other.unwrap_err().downcast::<Error>()?;
    assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");

    let tenant_script = "r3v3rs3-tenant";
    setup.runtime.state().exec_hang = Some(tenant_script.into());
    setup.wait_for_exec(entry.id, tenant_script).await?;
    setup.assert_serves_nothing().await?;

    setup.runtime.state().exec_hang = None;
    let ended = setup.end(entry.id).await?;
    assert_eq!(ended.status, DeploymentStatus::Running, "{ended:?}");
    Ok(())
}

/// A restore can run for hours, so a user must be able to cancel it.
#[tokio::test]
async fn a_cancel_ends_the_restore_of_a_clone() -> anyhow::Result<()> {
    let setup = clone_setup().await?;
    let entry = setup.start_held().await?;
    setup.platform.cancel_deployment(entry.id, "bob").await?;
    let end = tokio::time::timeout(Duration::from_secs(10), setup.end(entry.id));
    let ended = end
        .await
        .context("the restore still holds the database")??;
    assert_eq!(ended.status, DeploymentStatus::Cancelled);
    setup.assert_serves_nothing().await?;
    setup.assert_no_container(entry.id)
}

/// A refused request must change nothing: without a dump of the source there is no clone, so
/// no empty database may stay.
#[tokio::test]
async fn a_clone_without_a_dump_leaves_no_database() -> anyhow::Result<()> {
    let setup = clone_setup().await?;
    let backups = setup.platform.backup_dir.join(setup.source.id.to_string());
    tokio::fs::remove_dir_all(backups).await?;
    assert!(setup.start().await.is_err());
    let apps = setup.platform.apps().await?;
    let ids: Vec<ShortId> = apps.iter().map(|app| app.id).collect();
    assert_eq!(ids, [setup.source.id]);
    Ok(())
}

/// The ended deployment of a new database from an S3 snapshot whose restore command fails
/// with `output`. The new database serves nothing.
async fn failed_s3_restore(output: String) -> anyhow::Result<DeploymentEntry> {
    catalog();
    let (platform, runtime, _dir) = setup_platform().await?;
    let mut server = mockito::Server::new_async().await;
    let _bucket = server
        .mock("GET", mockito::Matcher::Any)
        .with_body(CLUSTER_DUMP)
        .create_async()
        .await;
    super::super::super::tests::set_s3(&platform, &server.url(), "db").await?;
    runtime.state().exec_error = Some(("psql".into(), output));
    let request = serde_json::from_value(serde_json::json!({
        "key": "db/shop/1a2b.dump.gz", "new_database_name": "shop", "engine": "postgres",
    }))?;
    let restored = platform.restore_s3_backup(request, "alice").await?;
    let id = restored.app_id.context("the new database")?;
    let deployments = platform.deployments(id).await?;
    let [entry] = deployments.as_slice() else {
        bail!("one deployment: {deployments:?}");
    };
    let ended = settled(&platform, &[id], entry.id).await?;
    assert_eq!(platform.store.running_deployment(id).await?, None);
    Ok(ended)
}

/// A new database from an S3 snapshot follows the rule of a clone. The error of an engine
/// can be as long as its whole output, and the message of a deployment goes into the
/// database and the notifications, so it keeps only the start and the end.
#[tokio::test]
async fn a_failed_s3_restore_fails_the_new_database_with_a_short_reason() -> anyhow::Result<()> {
    let output = format!("first line{}last line", "x".repeat(1 << 20));
    let ended = failed_s3_restore(output).await?;
    assert_eq!(ended.status, DeploymentStatus::Failed);
    let message = ended.message.context("the reason")?;
    assert!(message.contains("first line") && message.contains("last line"));
    assert!(message.len() < 8 << 10, "{} bytes", message.len());
    Ok(())
}
