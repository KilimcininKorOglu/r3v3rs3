//! The dump of a running database.

use super::*;

/// How the engine takes its backup: one command over `exec`, or one file to download.
pub(super) struct DumpPlan {
    pub(super) command: Vec<String>,
    pub(super) env: Vec<String>,
    /// The file that carries the dump, for an engine that cannot write it to stdout.
    pub(super) file: Option<String>,
}

/// Runs the dump of the plan and writes the dump into the local file `dest`. The dump goes
/// into a file in the container first, the standard output of the command or the file that an
/// engine such as Redis writes itself, and leaves it in bounded pieces, so a dump of any size
/// passes without being held in memory. The dump ends once `stop` is cancelled, and its file in
/// the container is removed then too.
pub(super) async fn take_dump_to(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    plan: DumpPlan,
    dest: &std::path::Path,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    if let Some(path) = &plan.file {
        runtime
            .exec_capture_until(container, plan.command, plan.env, stop)
            .await?;
        super::super::transfer::fetch_to_file_until(runtime, container, (path, 0), dest, stop)
            .await?;
        return Ok(());
    }
    // A clone can dump a database while its backup runs, so every dump has a file of its own.
    let remote = format!("/tmp/r3v3rs3-dump-{:016x}", rand::random::<u64>());
    // The words of the command stay arguments of the shell, so none of them is parsed again.
    let mut command = vec![
        "sh".to_string(),
        "-c".to_string(),
        format!("exec \"$@\" > {remote}"),
        "sh".to_string(),
    ];
    command.extend(plan.command);
    let written = runtime
        .exec_capture_until(container, command, plan.env, stop)
        .await;
    let fetched = match written {
        Ok(_) => {
            super::super::transfer::fetch_to_file_until(
                runtime,
                container,
                (&remote, 0),
                dest,
                stop,
            )
            .await
        }
        Err(err) => Err(err),
    };
    let removed = runtime.remove_path(container, &remote).await;
    // The error of the dump tells more than the error of the cleanup after it.
    fetched?;
    removed
}

/// Takes the dump of a database container, for the tests on a Docker Engine.
#[cfg(any(test, feature = "test-util"))]
pub async fn dump_for_test(
    runtime: &Arc<dyn ContainerRuntime>,
    container: &ContainerName,
    info: &EngineInfo,
    password: &str,
) -> anyhow::Result<Vec<u8>> {
    let dump = DumpFile::new(&std::env::temp_dir()).await?;
    let plan = dump_plan(&info.engine, info, password)?;
    take_dump_to(runtime, container, plan, &dump.path, &never()).await?;
    Ok(tokio::fs::read(&dump.path).await?)
}

/// The dump of a MySQL server: every database but the system schemas. The `mysql` schema holds
/// the accounts with their passwords, so a restore of it would bring back old passwords over
/// the stored ones; the platform sets the accounts of the tenants again after a restore. The
/// dump carries no GTID set: a server that executed transactions refuses to set one.
const MYSQL_DUMP: &str = "dbs=$(mysql -u root -N -e \"SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('mysql', 'sys', 'information_schema', 'performance_schema')\") || exit 1; \
     if [ -z \"$dbs\" ]; then echo '-- MySQL dump: no user databases'; else mysqldump -u root --single-transaction --routines --events --set-gtid-purged=OFF --databases $dbs; fi";

/// The dump of a MariaDB server, like `MYSQL_DUMP` with the MariaDB tools.
const MARIADB_DUMP: &str = "dbs=$(mariadb -u root -N -e \"SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('mysql', 'sys', 'information_schema', 'performance_schema')\") || exit 1; \
     if [ -z \"$dbs\" ]; then echo '-- MariaDB dump: no user databases'; else mariadb-dump -u root --single-transaction --routines --events --databases $dbs; fi";

/// The dump command of one engine over the local connection of the container itself. The
/// engines with a dump command are the ones that the catalog of the `r3v3rs3-apps`
/// repository carries; an engine without a command cannot be backed up.
pub(super) fn dump_plan(
    engine: &str,
    info: &EngineInfo,
    password: &str,
) -> anyhow::Result<DumpPlan> {
    let plan = match engine {
        // Every database of the server: the tenants of a shared server live in databases of
        // their own. The role passwords stay out of the dump, so a restore cannot bring back an
        // old password; the platform sets the stored ones again after the restore.
        "postgres" => DumpPlan {
            command: vec![
                "pg_dumpall".into(),
                "-U".into(),
                info.user.clone(),
                "--clean".into(),
                "--if-exists".into(),
                "--no-role-passwords".into(),
            ],
            env: vec![format!("PGPASSWORD={password}")],
            file: None,
        },
        "mariadb" => DumpPlan {
            command: vec!["sh".into(), "-c".into(), MARIADB_DUMP.into()],
            env: vec![format!("MYSQL_PWD={password}")],
            file: None,
        },
        "mysql" => DumpPlan {
            command: vec!["sh".into(), "-c".into(), MYSQL_DUMP.into()],
            env: vec![format!("MYSQL_PWD={password}")],
            file: None,
        },
        "mongodb" => DumpPlan {
            command: vec![
                "sh".into(),
                "-c".into(),
                "mongodump --uri=\"$MONGO_URI\" --archive".into(),
            ],
            env: vec![format!("MONGO_URI={}", mongodb_uri(&info.user, password)?)],
            file: None,
        },
        "redis" => DumpPlan {
            // SAVE blocks until the dump file is complete, unlike BGSAVE.
            command: vec!["redis-cli".into(), "SAVE".into()],
            env: redis_auth(password),
            file: Some(format!("{}/dump.rdb", info.data_path)),
        },
        other => anyhow::bail!("the engine {other} has no backup command"),
    };
    Ok(plan)
}
