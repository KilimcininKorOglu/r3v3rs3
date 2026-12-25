//! New databases from a backup: clones and restores from S3.

use super::drill::is_gzipped;
use super::format::validate_backup_engine_format;
use super::restore::{RestorePlan, restore_plan, retry_until, run_restore};
use super::*;

/// The data that the first deployment of a new database restores before the database serves.
pub(in crate::platform) struct FirstRestore {
    plan: RestorePlan,
    dump: DumpFile,
    data_path: String,
}

/// The characters that `bounded_reason` keeps from the start and from the end of a text.
const REASON_HEAD: usize = 500;

const REASON_TAIL: usize = 3500;

/// The start and the end of a long error text. The error of a restore carries the whole output
/// of the engine, and the message of a deployment goes into the database and the notifications.
fn bounded_reason(text: &str) -> String {
    let count = text.chars().count();
    if count <= REASON_HEAD + REASON_TAIL {
        return text.to_string();
    }
    let head: String = text.chars().take(REASON_HEAD).collect();
    let tail: String = text.chars().skip(count - REASON_TAIL).collect();
    format!("{head}\n[...]\n{tail}")
}

impl Platform {
    /// Extracts the dump bytes of a source database, either from its running container or from
    /// its latest backup.
    async fn get_clone_dump(
        &self,
        source_id: ShortId,
        engine: &str,
        info: &EngineInfo,
    ) -> anyhow::Result<DumpFile> {
        if let Ok((_app, container, runtime)) = self.database_container(source_id).await {
            let password = self.database_password(source_id, info).await?;
            let plan = dump_plan(engine, info, &password)?;
            let dump = DumpFile::new(&self.backup_dir).await?;
            match take_dump_to(&runtime, &container, plan, &dump.path, &never()).await {
                Ok(()) => return Ok(dump),
                Err(err) => {
                    tracing::warn!(%source_id, err = format!("{err:#}"), "the running source gave no dump; the clone uses its latest backup");
                }
            }
        }
        let backups = self.list_backups(source_id).await?;
        if let Some(latest) = backups.first() {
            return self.restore_dump_file(source_id, &latest.id).await;
        }
        bail!("source database is not running and has no backups to clone from");
    }

    /// Loads the dump of a new database into its first container, before that container serves,
    /// and gives the tenants copied from a source their stored passwords. A server that still
    /// initializes its data directory refuses the first attempts.
    pub(in crate::platform) async fn restore_new_database(
        &self,
        db_id: ShortId,
        restore: &FirstRestore,
        (runtime, container): (&Arc<dyn ContainerRuntime>, &ContainerName),
    ) -> anyhow::Result<()> {
        let (plan, dump) = (&restore.plan, &restore.dump);
        let timing = &self.timing;
        retry_until(timing.health_timeout, timing.health_interval, || {
            run_restore(runtime, container, plan, dump, &restore.data_path)
        })
        .await
        .map_err(|err| {
            let reason = bounded_reason(&format!("{err:#}"));
            anyhow::anyhow!("the new database did not take the restore: {reason}")
        })?;
        self.reapply_tenants_on(db_id, (runtime, container)).await?;
        tracing::info!(%db_id, "the new database took its restore");
        Ok(())
    }

    /// Starts the first deployment of the database `dest_id`, which restores the data of
    /// `source_id` before it serves. A clone that cannot start is deleted.
    pub async fn deploy_clone(
        self: &Arc<Self>,
        source_id: ShortId,
        dest_id: ShortId,
        dest_password: &str,
        username: &str,
    ) -> anyhow::Result<DeploymentEntry> {
        let started = async {
            let restore = self
                .clone_restore(source_id, dest_id, dest_password)
                .await?;
            self.deploy_restored(dest_id, username, restore).await
        };
        self.delete_unstarted(dest_id, started.await).await
    }

    /// Deletes a new database whose first deployment did not start, so a refused request leaves
    /// no empty database behind.
    async fn delete_unstarted(
        self: &Arc<Self>,
        id: ShortId,
        started: anyhow::Result<DeploymentEntry>,
    ) -> anyhow::Result<DeploymentEntry> {
        if started.is_err()
            && let Err(err) = self.delete_app(id).await
        {
            tracing::error!(app = %id, "failed to delete the new database: {err:#}");
        }
        started
    }

    /// The dump of the source and the way into its clone. The clone gets the tenant records.
    async fn clone_restore(
        &self,
        source_id: ShortId,
        dest_id: ShortId,
        dest_password: &str,
    ) -> anyhow::Result<FirstRestore> {
        let source = self.app(source_id).await?;
        let engine = source
            .spec
            .database
            .clone()
            .context("the source app is not a managed database")?;
        let info = r3v3rs3_api::platform::app_engine_info(&source.spec)
            .context("the engine is not in the database catalog")?;

        let dump = self.get_clone_dump(source_id, &engine, &info).await?;
        self.copy_tenants(source_id, dest_id).await?;
        Ok(FirstRestore {
            plan: restore_plan(&engine, &info, dest_password)?,
            dump,
            data_path: info.data_path,
        })
    }

    /// Restores a database from an S3 remote backup snapshot.
    pub async fn restore_s3_backup(
        self: &Arc<Self>,
        req: RestoreFromS3Request,
        caller: &str,
    ) -> anyhow::Result<RestoreFromS3Response> {
        let raw = self.download_s3_dump(&req.key).await?;
        let dump = if is_gzipped(&raw.head().await?) {
            DumpFile::gunzip(&raw.path, &self.backup_dir).await?
        } else {
            raw
        };
        if let Some(target_id) = req.target_db_id {
            self.restore_s3_into_existing(target_id, dump, req.engine.as_deref())
                .await
        } else {
            self.restore_s3_as_new(req, caller, dump).await
        }
    }

    fn validate_target_engine(actual: &str, requested: Option<&str>) -> anyhow::Result<()> {
        if let Some(req_engine) = requested
            && !req_engine.eq_ignore_ascii_case(actual)
        {
            bail!(Error::RestoreFailed {
                reason: format!(
                    "requested engine '{req_engine}' does not match target database engine '{actual}'"
                ),
            });
        }
        Ok(())
    }

    pub(in crate::platform) async fn restore_s3_into_existing(
        &self,
        target_id: ShortId,
        dump: DumpFile,
        requested_engine: Option<&str>,
    ) -> anyhow::Result<RestoreFromS3Response> {
        let app = self.app(target_id).await?;
        let _lock = self.lock_app(&app)?;
        let (app, container, runtime) = self.database_container(target_id).await?;
        let (engine, info, plan) = self.database_restore_context(target_id, &app).await?;
        Self::validate_target_engine(&engine, requested_engine)?;
        Self::execute_and_validate_restore(
            &runtime,
            &container,
            &plan,
            &engine,
            &dump,
            &info.data_path,
        )
        .await?;
        self.after_restore(target_id, &engine, &app, (&runtime, &container))
            .await?;
        Ok(RestoreFromS3Response {
            success: true,
            message: format!("restored snapshot into {}", app.name),
            app_id: Some(app.id),
            app_name: Some(app.name.to_string()),
        })
    }

    async fn restore_s3_as_new(
        self: &Arc<Self>,
        req: RestoreFromS3Request,
        caller: &str,
        dump: DumpFile,
    ) -> anyhow::Result<RestoreFromS3Response> {
        let (app_req, engine_key, info) = resolve_s3_restore_app(self, &req).await?;
        validate_backup_engine_format(&engine_key, &dump.head().await?).map_err(|err| {
            Error::RestoreFailed {
                reason: format!("{err:#}"),
            }
        })?;
        let app = self.add_app(app_req, unix_ms()).await?;
        let started = async {
            let password = self.init_db_password(app.id, &info).await?;
            let restore = FirstRestore {
                plan: restore_plan(&engine_key, &info, &password)?,
                dump,
                data_path: info.data_path.clone(),
            };
            self.deploy_restored(app.id, caller, restore).await
        };
        let deployment = self.delete_unstarted(app.id, started.await).await?;
        Ok(RestoreFromS3Response {
            success: true,
            message: format!(
                "created database {}; its deployment {} restores the snapshot and fails when the restore fails",
                app.name, deployment.id
            ),
            app_id: Some(app.id),
            app_name: Some(app.name.to_string()),
        })
    }

    async fn init_db_password(&self, db_id: ShortId, info: &EngineInfo) -> anyhow::Result<String> {
        if info.password_env.is_empty() {
            return Ok(String::new());
        }
        let password = format!("{:032x}", rand::random::<u128>());
        let entries = super::super::database_env::initial_db_env_entries(info, &password)?;
        self.set_env(db_id, entries).await?;
        Ok(password)
    }
}

/// The spec of a point-in-time branch: the image and settings of its source, with a data volume
/// of its own, named like the volume of every new database. A branch that mounted the volume
/// of its source would start a second server on the live data directory.
pub(super) fn branch_spec(
    source: &r3v3rs3_api::platform::AppSpec,
    new_name: &AppName,
    host_port: u16,
) -> anyhow::Result<r3v3rs3_api::platform::AppSpec> {
    let info = r3v3rs3_api::platform::app_engine_info(source).context("engine not in catalog")?;
    let mut spec = source.clone();
    spec.host_port = Some(host_port);
    spec.replica_of = None;
    let volume: r3v3rs3_api::container::VolumeName =
        format!("{}-data", new_name.as_str()).parse()?;
    spec.volumes = vec![r3v3rs3_api::container::VolumeMount {
        volume,
        target: info.data_path.parse()?,
        read_only: false,
    }];
    Ok(spec)
}

pub(super) fn create_database_spec(
    new_name: &AppName,
    engine_key: &str,
    version: &str,
    info: &EngineInfo,
    host_port: u16,
) -> anyhow::Result<r3v3rs3_api::platform::AppSpec> {
    let volume = format!("{}-data", new_name.as_str()).parse()?;
    let target = info.data_path.parse()?;
    Ok(r3v3rs3_api::platform::AppSpec {
        source: r3v3rs3_api::platform::AppSource::Image {
            image: version.parse()?,
        },
        port: info.container_port,
        domains: Vec::new(),
        canonical_domain: None,
        ports: Vec::new(),
        health_check_path: None,
        volumes: vec![r3v3rs3_api::container::VolumeMount {
            volume,
            target,
            read_only: false,
        }],
        restart: Default::default(),
        limits: Default::default(),
        host_port: Some(host_port),
        database: Some(engine_key.to_string()),
        bot_blocker: false,
        grpc_web: false,
        frame_protection: false,
        compression: true,
        uses_database: None,
        replica_of: None,
        auto_deploy: false,
        require_approval: false,
        deploy_window: None,
        tag_trigger: None,
        watch_paths: Vec::new(),
        host_ports: Vec::new(),
        store_app_id: None,
        targets: Vec::new(),
        load_balancing: None,
        alert_rules: None,
        sticky: None,
        git_config: None,
        env_groups: Vec::new(),
        preview: None,
        preview_of: None,
        buildkit: None,
        project_id: None,
        environment_id: None,
        lifecycle_hooks: None,
        request_timeout: None,
    })
}

async fn resolve_s3_restore_app(
    platform: &Platform,
    req: &RestoreFromS3Request,
) -> anyhow::Result<(r3v3rs3_api::platform::AppRequest, String, EngineInfo)> {
    let new_name = req
        .new_database_name
        .clone()
        .context("either target_db_id or new_database_name must be provided")?;
    let engine_key = req
        .engine
        .clone()
        .context("engine must be specified when restoring as a new database")?;
    let info = r3v3rs3_api::platform::engine_info(&engine_key)
        .context("the engine is not in the database catalog")?;
    let version = req
        .version
        .clone()
        .unwrap_or_else(|| info.versions.first().cloned().unwrap_or_default());
    let info = info.for_image(&version);
    let host_port = match req.host_port {
        Some(p) => p,
        None => platform.allocate_host_port().await?,
    };
    let spec = create_database_spec(&new_name, &engine_key, &version, &info, host_port)?;
    let app_req = r3v3rs3_api::platform::AppRequest {
        name: new_name,
        target: r3v3rs3_api::platform::LOCAL_TARGET.parse()?,
        spec,
    };
    Ok((app_req, engine_key, info))
}
