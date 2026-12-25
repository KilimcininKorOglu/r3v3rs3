//! The restore of a dump into a running database.

use super::format::validate_backup_engine_format;
use super::*;

/// The directory inside the container that a restore uploads its dump to.
const RESTORE_DIR: &str = "/tmp/r3v3rs3-restore";

/// How the engine takes its dump back: the file that the restore uploads, and the command that
/// reads it.
#[derive(Clone)]
pub(super) struct RestorePlan {
    /// The target path of the upload. `None` for an engine that takes the file in place.
    pub(super) upload: Option<String>,
    pub(super) command: Vec<String>,
    pub(super) env: Vec<String>,
}

impl Platform {
    /// The decompressed dump of one stored backup.
    pub(in crate::platform) async fn restore_dump_file(
        &self,
        db_id: ShortId,
        backup_id: &str,
    ) -> anyhow::Result<DumpFile> {
        let entry = self.backup_entry(db_id, backup_id).await?;
        let dir = self.backup_dir(db_id).await?;
        DumpFile::gunzip(&dir.join(format!("{}.dump.gz", entry.id)), &self.backup_dir).await
    }

    async fn dispatch_backup_restored(
        &self,
        db_id: ShortId,
        app_name: &str,
        engine: &str,
        backup_id: &str,
    ) {
        let summary =
            format!("Backup '{backup_id}' restored successfully into database '{app_name}'");
        let data = serde_json::json!({
            "backup_id": backup_id,
            "db_id": db_id.to_string(),
            "db_name": app_name,
            "engine": engine,
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupRestored,
            summary,
            data,
        )
        .await;
    }

    pub(super) async fn database_restore_context(
        &self,
        db_id: ShortId,
        app: &AppEntry,
    ) -> anyhow::Result<(String, EngineInfo, RestorePlan)> {
        let engine = app
            .spec
            .database
            .clone()
            .context("the app is not a managed database")?;
        let info = r3v3rs3_api::platform::app_engine_info(&app.spec)
            .context("the engine is not in the database catalog")?;
        let password = self.database_password(db_id, &info).await?;
        let plan = restore_plan(&engine, &info, &password)?;
        Ok((engine, info, plan))
    }

    pub(super) async fn execute_and_validate_restore(
        runtime: &Arc<dyn ContainerRuntime>,
        container: &ContainerName,
        plan: &RestorePlan,
        engine: &str,
        dump: &DumpFile,
        data_path: &str,
    ) -> anyhow::Result<()> {
        validate_backup_engine_format(engine, &dump.head().await?).map_err(|err| {
            Error::RestoreFailed {
                reason: format!("{err:#}"),
            }
        })?;
        run_restore(runtime, container, plan, dump, data_path)
            .await
            .map_err(|err| Error::RestoreFailed {
                reason: format!("{err:#}"),
            })?;
        Ok(())
    }

    /// Uploads a stored backup into the running container of the database and runs the restore
    /// command of the engine. Redis replaces its dump file and restarts.
    pub async fn restore_backup(&self, db_id: ShortId, backup_id: &str) -> anyhow::Result<()> {
        let app = self.app(db_id).await?;
        let _lock = self.lock_app(&app)?;
        let (app, container, runtime) = self.database_container(db_id).await?;
        let (engine, info, plan) = self.database_restore_context(db_id, &app).await?;
        let dump = self.restore_dump_file(db_id, backup_id).await?;
        Self::execute_and_validate_restore(
            &runtime,
            &container,
            &plan,
            &engine,
            &dump,
            &info.data_path,
        )
        .await?;
        self.after_restore(db_id, &engine, &app, (&runtime, &container))
            .await?;
        self.dispatch_backup_restored(db_id, app.name.as_str(), &engine, backup_id)
            .await;
        Ok(())
    }

    /// Brings the accounts and the archive of a restored database up to date. The dumps hold
    /// no account passwords; Redis keeps its users in the ACL file of its volume, which a
    /// restore does not touch.
    pub(super) async fn after_restore(
        &self,
        db_id: ShortId,
        engine: &str,
        app: &AppEntry,
        (runtime, container): (&Arc<dyn ContainerRuntime>, &ContainerName),
    ) -> anyhow::Result<()> {
        if engine != "redis" {
            return self.reapply_tenants(db_id).await;
        }
        if super::super::wal::archives(Some("redis"), app.target) {
            self.archive_restored_redis(db_id, runtime, container)
                .await?;
        }
        Ok(())
    }

    /// A restored Redis runs without the AOF that it set aside: the AOF is written again from
    /// the restored data, and the archive closes its old history, which the restore left, and
    /// takes a new base.
    async fn archive_restored_redis(
        &self,
        db_id: ShortId,
        runtime: &Arc<dyn ContainerRuntime>,
        container: &ContainerName,
    ) -> anyhow::Result<()> {
        self.ensure_aof(db_id, runtime, container).await?;
        self.start_history(db_id).await?;
        self.take_aof_base_locked(db_id, &never()).await?;
        Ok(())
    }
}

/// Runs `attempt` every `interval` until it succeeds or `limit` has passed. A container that
/// is still starting fails the first attempts; when none succeeds, the error of the last one
/// says why.
pub(super) async fn retry_until<F, Fut>(
    limit: Duration,
    interval: Duration,
    mut attempt: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let deadline = std::time::Instant::now() + limit;
    loop {
        tokio::time::sleep(interval).await;
        let result = attempt().await;
        if result.is_ok() || std::time::Instant::now() >= deadline {
            return result.with_context(|| format!("gave up after {} seconds", limit.as_secs()));
        }
    }
}

/// Uploads the dump into the container and runs the restore command of the engine. Redis takes
/// no upload: the restore writes the dump into the data volume and shuts the server down, and
/// the container restart loads it. A shutdown must not save the old dataset over the file.
pub(super) async fn run_restore(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    plan: &RestorePlan,
    dump: &DumpFile,
    data_path: &str,
) -> anyhow::Result<()> {
    let adapted = adapt_postgres_cluster_dump(plan, dump).await?;
    let (plan, dump) = match &adapted {
        Some((plan, dump)) => (plan, dump),
        None => (plan, dump),
    };
    let Some(path) = &plan.upload else {
        return restore_redis(runtime, container, plan, dump, data_path).await;
    };
    let mkdir = vec!["mkdir".into(), "-p".into(), RESTORE_DIR.into()];
    runtime.exec_capture(container, mkdir, Vec::new()).await?;
    // A single upload refuses more than 16 MiB, and a production MySQL dump holds 72 MB, so
    // the dump goes in bounded pieces.
    let outcome =
        match super::super::transfer::push_file(runtime, container, &dump.path, path).await {
            Ok(()) => runtime
                .exec_capture(container, plan.command.clone(), plan.env.clone())
                .await
                .map(|_| ()),
            Err(err) => Err(err),
        };
    // A restore that ran must still reach `after_restore`, which sets the account passwords
    // again; a dump left behind in the container does not undo it.
    if let Err(err) = runtime.remove_path(container, path).await {
        tracing::warn!(%container, path, err = format!("{err:#}"), "the uploaded dump stays in the container");
    }
    outcome
}

/// Runs `script` with `$d` set to the AOF directory of the volume and `$p` to the place it is
/// kept aside. A server with an AOF loads the AOF and ignores `dump.rdb`, so a restore moves
/// the AOF aside before the restart, and removes it once the new server runs. A failed restore
/// leaves it on the volume.
async fn aof_aside(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    data_path: &str,
    script: &str,
) -> anyhow::Result<()> {
    let script = format!(
        "d='{data_path}/appendonlydir'; p='{data_path}/appendonlydir.restore-prev'; {script}"
    );
    let command = vec!["sh".into(), "-c".into(), script];
    runtime
        .exec_capture(container, command, Vec::new())
        .await
        .map(|_| ())
}

/// Writes the dump into the data volume and stops the server without a save, so its next start
/// loads the dump. The `SHUTDOWN` ends the process that the exec of the command runs in, so the
/// exec reports a failure even when the server stopped. The restore therefore counts as done
/// only when the server answers with a new run id, which proves a new process started.
async fn restore_redis(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    plan: &RestorePlan,
    dump: &DumpFile,
    data_path: &str,
) -> anyhow::Result<()> {
    let before = redis_run_id(runtime, container, plan).await?;
    let target = format!("{data_path}/dump.rdb");
    super::super::transfer::push_file(runtime, container, &dump.path, &target).await?;
    let aside = "rm -rf \"$p\"; [ ! -d \"$d\" ] || mv \"$d\" \"$p\"";
    aof_aside(runtime, container, data_path, aside).await?;
    let shutdown = runtime
        .exec_capture(container, plan.command.clone(), plan.env.clone())
        .await;
    for _ in 0..30 {
        runtime.start_container(container).await?;
        if let Ok(after) = redis_run_id(runtime, container, plan).await
            && after != before
        {
            return aof_aside(runtime, container, data_path, "rm -rf \"$p\"").await;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    match shutdown {
        Ok(_) => bail!("the Redis server did not restart to load the restored dump"),
        Err(err) => Err(err.context("the Redis server did not restart to load the restored dump")),
    }
}

/// The run id of the Redis server, which changes with every start of the process.
async fn redis_run_id(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    plan: &RestorePlan,
) -> anyhow::Result<String> {
    let command = vec!["redis-cli".into(), "INFO".into(), "server".into()];
    let output = runtime
        .exec_capture(container, command, plan.env.clone())
        .await?;
    String::from_utf8_lossy(&output)
        .lines()
        .find_map(|line| line.trim().strip_prefix("run_id:").map(str::to_string))
        .context("the Redis server reported no run id")
}

/// The first line of the comment block that `pg_dumpall` writes at the top of its output.
const POSTGRES_CLUSTER_DUMP: &[u8] = b"PostgreSQL database cluster dump";

/// A `pg_dumpall` dump runs into a server that keeps working: apps hold connections and the
/// root account of the restore session exists already. The restore therefore stops at the
/// first error, drops the old databases with `FORCE`, which ends their connections, and leaves
/// out the lines that drop and create the root role, which cannot succeed. `None` for every
/// other dump, such as the single-database dumps of older backups.
pub(super) async fn adapt_postgres_cluster_dump(
    plan: &RestorePlan,
    dump: &DumpFile,
) -> anyhow::Result<Option<(RestorePlan, DumpFile)>> {
    let head = dump.head().await?;
    let head = &head[..head.len().min(256)];
    if plan.command.first().map(String::as_str) != Some("psql")
        || !head
            .windows(POSTGRES_CLUSTER_DUMP.len())
            .any(|w| w == POSTGRES_CLUSTER_DUMP)
    {
        return Ok(None);
    }
    let Some(user) = plan
        .command
        .iter()
        .position(|arg| arg == "-U")
        .and_then(|index| plan.command.get(index + 1))
    else {
        return Ok(None);
    };
    let adapted = dump.sibling().await?;
    adapt_cluster_lines(&dump.path, &adapted.path, user.as_bytes()).await?;
    let mut command = plan.command.clone();
    command.splice(1..1, ["-v".to_string(), "ON_ERROR_STOP=1".to_string()]);
    let plan = RestorePlan {
        command,
        ..plan.clone()
    };
    Ok(Some((plan, adapted)))
}

/// Writes the lines of the cluster dump `src` into `dest` as the restore runs them, one line
/// at a time.
async fn adapt_cluster_lines(
    src: &std::path::Path,
    dest: &std::path::Path,
    root: &[u8],
) -> anyhow::Result<()> {
    use tokio::io::AsyncBufReadExt as _;
    let mut reader = tokio::io::BufReader::new(tokio::fs::File::open(src).await?);
    let mut out = tokio::io::BufWriter::new(tokio::fs::File::create(dest).await?);
    let mut line = Vec::new();
    let mut in_copy = false;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        let adapted;
        (adapted, in_copy) = adapt_cluster_line(&line, root, in_copy);
        out.write_all(adapted.as_deref().unwrap_or(&line)).await?;
    }
    out.flush().await?;
    out.into_inner().sync_all().await?;
    Ok(())
}

/// One line of a cluster dump as the restore runs it, `None` for the line unchanged, and
/// whether the next line is a row of a `COPY` block. The rows of a `COPY ... FROM stdin;`
/// block run up to the `\.` line; they are data and pass unchanged.
fn adapt_cluster_line(line: &[u8], root: &[u8], in_copy: bool) -> (Option<Vec<u8>>, bool) {
    if in_copy {
        return (None, line.trim_ascii_end() != b"\\.");
    }
    let starts_copy = line.starts_with(b"COPY ") && line.trim_ascii_end().ends_with(b"FROM stdin;");
    (Some(cluster_dump_line(line, root)), starts_copy)
}

/// One statement line of a `pg_dumpall` dump, with its line end, as the restore runs it; an
/// empty result drops the line.
fn cluster_dump_line(line: &[u8], root: &[u8]) -> Vec<u8> {
    let statement = line.trim_ascii_end();
    let role = |prefix: &[u8]| {
        statement
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(b";"))
            == Some(root)
    };
    if role(b"DROP ROLE IF EXISTS ") || role(b"CREATE ROLE ") {
        return Vec::new();
    }
    match statement
        .strip_prefix(b"DROP DATABASE ")
        .and_then(|rest| rest.strip_suffix(b";"))
    {
        Some(target) => [b"DROP DATABASE ", target, b" WITH (FORCE);\n"].concat(),
        None => line.to_vec(),
    }
}

/// Restores a dump into a database container the way a restore of the platform does, for the
/// tests on a Docker Engine.
#[cfg(any(test, feature = "test-util"))]
pub async fn restore_for_test(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    info: &EngineInfo,
    password: &str,
    dump: Vec<u8>,
) -> anyhow::Result<()> {
    let plan = restore_plan(&info.engine, info, password)?;
    let dump = DumpFile::from_bytes(&dump, &std::env::temp_dir()).await?;
    Platform::execute_and_validate_restore(
        runtime,
        container,
        &plan,
        &info.engine,
        &dump,
        &info.data_path,
    )
    .await
}

/// The restore command of one engine, reading the dump that the restore uploads.
pub(super) fn restore_plan(
    engine: &str,
    info: &EngineInfo,
    password: &str,
) -> anyhow::Result<RestorePlan> {
    let plan = match engine {
        "postgres" => RestorePlan {
            upload: Some(format!("{RESTORE_DIR}/dump.sql")),
            // Without the command tags and the query results, the output ends with the error.
            command: vec![
                "psql".into(),
                "-q".into(),
                "-o".into(),
                "/dev/null".into(),
                "-U".into(),
                info.user.clone(),
                "-d".into(),
                info.default_db.clone(),
                "-f".into(),
                format!("{RESTORE_DIR}/dump.sql"),
            ],
            env: vec![format!("PGPASSWORD={password}")],
        },
        "mariadb" => RestorePlan {
            upload: Some(format!("{RESTORE_DIR}/dump.sql")),
            command: vec![
                "sh".into(),
                "-c".into(),
                "mariadb -u root < /tmp/r3v3rs3-restore/dump.sql".into(),
            ],
            env: vec![format!("MYSQL_PWD={password}")],
        },
        "mysql" => RestorePlan {
            upload: Some(format!("{RESTORE_DIR}/dump.sql")),
            command: vec![
                "sh".into(),
                "-c".into(),
                "mysql -u root < /tmp/r3v3rs3-restore/dump.sql".into(),
            ],
            env: vec![format!("MYSQL_PWD={password}")],
        },
        "mongodb" => RestorePlan {
            upload: Some(format!("{RESTORE_DIR}/dump.archive")),
            command: vec![
                "sh".into(),
                "-c".into(),
                // The `admin` database holds every account with its password; a restore of it
                // would bring back old passwords over the stored ones.
                format!(
                    "mongorestore --uri=\"$MONGO_URI\" --archive={RESTORE_DIR}/dump.archive --drop --nsExclude='admin.*'"
                ),
            ],
            env: vec![format!("MONGO_URI={}", mongodb_uri(&info.user, password)?)],
        },
        // Redis takes no upload: the restore writes the dump into the data volume and
        // restarts the server, which loads it.
        "redis" => RestorePlan {
            upload: None,
            command: vec!["redis-cli".into(), "SHUTDOWN".into(), "NOSAVE".into()],
            env: redis_auth(password),
        },
        other => anyhow::bail!("the engine {other} has no restore command"),
    };
    Ok(plan)
}
