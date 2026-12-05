//! Point-in-time recovery of MySQL and MariaDB on a Docker Engine: the server writes its
//! binary log, the platform pulls it and takes a dump with its coordinates, and a recovery to
//! a time between two commits brings back exactly the commits before that time (MySQL
//! manual, "Point-in-Time Recovery Using Binary Log"; MariaDB, "mariadb-binlog").
//!
//! The tests need a Docker Engine (`DOCKER_HOST`, else `unix:///var/run/docker.sock`).
//! `make test-runtime-docker` runs them.

use super::tests::{TempDir, platform_with, request};
use super::{Platform, PlatformInternals};
use anyhow::{Context as _, ensure};
use r3v3rs3_api::container::{EnvVar, VolumeMount};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppEntry, AppSource, DeploymentTrigger, EnvEntry, PitrRestoreRequest, PlatformConfig,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const PASSWORD: &str = "s3cret0123";

const ROWS: &str = "SELECT group_concat(i ORDER BY i) FROM app.t";

fn catalog() {
    let catalog: r3v3rs3_api::platform::EnginesCatalog =
        serde_json::from_str(include_str!("../../../r3v3rs3/data/engines.json")).unwrap();
    r3v3rs3_api::platform::install_engines(catalog);
}

async fn docker_platform() -> anyhow::Result<(Arc<Platform>, TempDir)> {
    let (command, _) = mpsc::channel(1);
    let (mut platform, _fake, dir) = platform_with(&PlatformConfig::default(), command).await?;
    let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
    platform.set_local(Arc::new(super::docker_runtime(&host)?));
    platform.timing_mut().health_timeout = Duration::from_secs(120);
    Ok((Arc::new(platform), dir))
}

/// Adds a database of `engine` (`mysql` or `mariadb`) on `image` and deploys it until it runs.
async fn running_db(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<AppEntry> {
    let info = r3v3rs3_api::platform::engine_info(engine).context("the catalog")?;
    let mut req = request(name);
    req.spec.source = AppSource::Image {
        image: format!("mirror.gcr.io/library/{image}").parse()?,
    };
    req.spec.port = 3306;
    req.spec.database = Some(engine.into());
    req.spec.volumes = vec![VolumeMount {
        volume: format!("{name}-data").parse()?,
        target: info.data_path.parse()?,
        read_only: false,
    }];
    let app = platform.add_app(req, 1).await?;
    let password = EnvEntry {
        key: info.password_env.parse()?,
        value: Some(PASSWORD.into()),
        secret: true,
    };
    platform.set_env(app.id, vec![password]).await?;
    platform
        .deploy(app.id, "alice", DeploymentTrigger::Manual)
        .await?;
    wait_running(platform, app.id).await?;
    Ok(app)
}

async fn wait_running(platform: &Arc<Platform>, id: ShortId) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        let busy = platform.busy_apps().contains(&id);
        if !busy
            && sql_on(platform, id, "SELECT @@skip_networking")
                .await
                .is_ok_and(|off| off == "0")
        {
            return Ok(());
        }
        ensure!(tokio::time::Instant::now() < deadline, "{id} did not run");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The answer of one query in the container of the database.
async fn sql_on(platform: &Arc<Platform>, id: ShortId, query: &str) -> anyhow::Result<String> {
    let (app, container, runtime) = platform.database_container(id).await?;
    let client = if app.spec.database.as_deref() == Some("mariadb") {
        "mariadb"
    } else {
        "mysql"
    };
    let command = [client, "-u", "root", "-N", "-B", "-e", query]
        .map(str::to_string)
        .to_vec();
    let out = runtime
        .exec_capture(&container, command, vec![format!("MYSQL_PWD={PASSWORD}")])
        .await?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// A running database with six rows committed about 1.2 seconds apart after its first archive
/// call. An account that exists at the base backup is dropped after it: the fresh server of a
/// recovery has no such account, so a replayed `DROP USER` would stop the replay. The target
/// lies one second after row 3, a full second away from rows 3 and 4 after the rounding of the
/// decoder.
async fn six_rows(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<(AppEntry, u64)> {
    let db = running_db(platform, name, engine, image).await?;
    let setup = "CREATE DATABASE app; \
CREATE TABLE app.t (i int primary key, at datetime(3) DEFAULT now(3)); \
CREATE USER 'old'@'%' IDENTIFIED BY 'x0123456789'";
    sql_on(platform, db.id, setup).await?;
    // The first archive call takes the base backup that the recovery starts from.
    platform.archive_wal(db.id).await?;
    sql_on(platform, db.id, "DROP USER 'old'@'%'").await?;
    let insert = "INSERT INTO app.t (i) SELECT coalesce(max(i), 0) + 1 FROM app.t";
    for _ in 1..=6 {
        sql_on(platform, db.id, insert).await?;
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    let third = "SELECT ROUND(UNIX_TIMESTAMP(at) * 1000) FROM app.t WHERE i = 3";
    let third: u64 = sql_on(platform, db.id, third).await?.parse()?;
    Ok((db, third + 1000))
}

async fn recover_branch(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let (db, target_time) = six_rows(platform, name, engine, image).await?;
    let request = PitrRestoreRequest {
        target_time,
        new_name: Some(format!("{name}-branch").parse()?),
        host_port: None,
    };
    let response = platform.restore_pitr(db.id, request).await?;
    ensure!(response.branched, "{response:?}");
    let branch = sql_on(platform, response.app.id, ROWS).await?;
    ensure!(branch == "1,2,3", "the branch holds the rows {branch}");
    let source = sql_on(platform, db.id, ROWS).await?;
    ensure!(
        source == "1,2,3,4,5,6",
        "the source holds the rows {source}"
    );
    Ok(())
}

async fn recover_in_place(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let (db, target_time) = six_rows(platform, name, engine, image).await?;
    let fifth = row_time(platform, db.id, 5).await?;
    let request = PitrRestoreRequest {
        target_time,
        new_name: None,
        host_port: None,
    };
    let response = platform.restore_pitr(db.id, request).await?;
    ensure!(!response.branched, "{response:?}");
    let rows = sql_on(platform, db.id, ROWS).await?;
    ensure!(rows == "1,2,3", "the database holds the rows {rows}");
    // The recovered server takes writes, and its new history can be archived again.
    sql_on(platform, db.id, "INSERT INTO app.t (i) VALUES (7)").await?;
    let seventh = row_time(platform, db.id, 7).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    platform.archive_wal(db.id).await?;
    // The history before the recovery stays reachable: a branch to after row 5 holds the rows
    // that the recovery discarded, and a branch to after row 7 holds the new timeline.
    let old = branch_rows(platform, db.id, &format!("{name}-old"), fifth + 1000).await?;
    ensure!(
        old == "1,2,3,4,5",
        "the branch of the old history holds {old}"
    );
    let new = branch_rows(platform, db.id, &format!("{name}-new"), seventh + 1000).await?;
    ensure!(
        new == "1,2,3,7",
        "the branch of the new history holds {new}"
    );
    Ok(())
}

/// The commit time of row `i` in Unix milliseconds.
async fn row_time(platform: &Arc<Platform>, id: ShortId, i: u32) -> anyhow::Result<u64> {
    let query = "SELECT i, ROUND(UNIX_TIMESTAMP(at) * 1000) FROM app.t";
    let rows = sql_on(platform, id, query).await?;
    let wanted = i.to_string();
    let at = rows
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(row, _)| *row == wanted)
        .with_context(|| format!("row {i} is not in the table"))?
        .1;
    Ok(at.parse()?)
}

/// The rows of a new branch of `id` recovered to `target_time`.
async fn branch_rows(
    platform: &Arc<Platform>,
    id: ShortId,
    name: &str,
    target_time: u64,
) -> anyhow::Result<String> {
    let request = PitrRestoreRequest {
        target_time,
        new_name: Some(name.parse()?),
        host_port: None,
    };
    let response = platform.restore_pitr(id, request).await?;
    sql_on(platform, response.app.id, ROWS).await
}

/// A recovery that misses one archived log file fails, names the file and leaves the data of
/// the database as it was.
async fn refuse_a_gap(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let (db, target_time) = six_rows(platform, name, engine, image).await?;
    let lost = platform.archive_wal(db.id).await?;
    let dir = platform.wal_dir(db.id).await?;
    tokio::fs::remove_file(dir.join(format!("{}.wal.gz", lost.id))).await?;
    let request = PitrRestoreRequest {
        target_time,
        new_name: None,
        host_port: None,
    };
    let err = platform.restore_pitr(db.id, request).await.unwrap_err();
    ensure!(
        format!("{err:#}").contains(&lost.filename),
        "the error does not name {}: {err:#}",
        lost.filename
    );
    let rows = sql_on(platform, db.id, ROWS).await?;
    ensure!(rows == "1,2,3,4,5,6", "the database holds the rows {rows}");
    Ok(())
}

/// A recovery whose replay fails half way, here on a damaged binary log, puts the data that it
/// moved aside back, and the server answers and takes writes again.
async fn roll_back_a_failed_replay(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let (db, target_time) = six_rows(platform, name, engine, image).await?;
    let damaged = platform.archive_wal(db.id).await?;
    let dir = platform.wal_dir(db.id).await?;
    let broken = super::backup::gzip(b"not a binary log").await?;
    tokio::fs::write(dir.join(format!("{}.wal.gz", damaged.id)), broken).await?;
    let request = PitrRestoreRequest {
        target_time,
        new_name: None,
        host_port: None,
    };
    let err = platform.restore_pitr(db.id, request).await.unwrap_err();
    ensure!(format!("{err:#}").contains("restore failed"), "{err:#}");
    let rows = sql_on(platform, db.id, ROWS).await?;
    ensure!(rows == "1,2,3,4,5,6", "the database holds the rows {rows}");
    sql_on(platform, db.id, "INSERT INTO app.t (i) VALUES (7)").await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_puts_its_data_back_when_the_replay_fails_on_the_docker_engine() -> anyhow::Result<()>
{
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = roll_back_a_failed_replay(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mariadb_puts_its_data_back_when_the_replay_fails_on_the_docker_engine()
-> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = roll_back_a_failed_replay(&platform, &name(), "mariadb", "mariadb:11.8-noble").await;
    run.and(remove_apps(&platform).await)
}

/// Writes row 1 with a plain server of `engine` on the volume of `name`. The temporary server
/// of the first start listens on no TCP port, so the script waits for the final one.
async fn seed_plain_db(
    platform: &Arc<Platform>,
    name: &str,
    (engine, image): (&str, &str),
) -> anyhow::Result<()> {
    let info = r3v3rs3_api::platform::engine_info(engine).context("the catalog")?;
    let env = vec![EnvVar {
        key: info.password_env.parse()?,
        value: PASSWORD.into(),
    }];
    // The client of the image: mysql for MySQL, mariadb for MariaDB. The password goes to the
    // client only: MYSQL_PWD in the container stops the MySQL entrypoint, whose first client
    // call runs before root has a password (measured on mysql:9).
    let script = format!(
        "MYSQL_PWD={PASSWORD} {engine} -h 127.0.0.1 -u root -e \
'CREATE DATABASE app; CREATE TABLE app.t (i int primary key, at datetime(3) DEFAULT now(3)); \
INSERT INTO app.t (i) VALUES (1)'"
    );
    let full = format!("mirror.gcr.io/library/{image}");
    super::wal::plain_run(platform, name, (&full, &info.data_path), env, &script).await
}

/// A MySQL or MariaDB that ran without the binary log keeps its data when the next deployment
/// turns the log on, and the archive then covers the writes after it.
async fn convert(
    platform: &Arc<Platform>,
    name: &str,
    (engine, image): (&str, &str),
) -> anyhow::Result<()> {
    seed_plain_db(platform, name, (engine, image)).await?;
    let db = running_db(platform, name, engine, image).await?;
    let rows = sql_on(platform, db.id, ROWS).await?;
    ensure!(rows == "1", "the converted database holds {rows:?}");
    platform.archive_wal(db.id).await?;
    sql_on(platform, db.id, "INSERT INTO app.t (i) VALUES (2)").await?;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let request = PitrRestoreRequest {
        target_time: crate::clock::unix_ms(),
        new_name: Some(format!("{name}-b").parse()?),
        host_port: None,
    };
    let branch = platform.restore_pitr(db.id, request).await?;
    let rows = sql_on(platform, branch.app.id, ROWS).await?;
    ensure!(
        rows == "1,2",
        "the branch of the converted database holds {rows:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_mariadb_without_the_binary_log_keeps_its_data_on_the_docker_engine() -> anyhow::Result<()>
{
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = convert(&platform, &name(), ("mariadb", "mariadb:11.8-noble")).await;
    run.and(remove_apps(&platform).await)
}

/// MySQL 9, the image of the production databases at the time of the release.
#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn a_mysql_without_the_binary_log_keeps_its_data_on_the_docker_engine() -> anyhow::Result<()>
{
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = convert(&platform, &name(), ("mysql", "mysql:9")).await;
    run.and(remove_apps(&platform).await)
}

async fn remove_apps(platform: &Arc<Platform>) -> anyhow::Result<()> {
    for app in platform.store.apps().await? {
        platform.delete_app(app.id).await?;
    }
    Ok(())
}

fn name() -> String {
    format!("bin{}", hex::encode(rand::random::<[u8; 3]>()))
}

/// The rows of 4 MiB that fill one binary log file past every single transfer of the runtime:
/// 64 MiB for a download and 16 MiB for an upload.
const LARGE_ROWS: u32 = 18;

/// Takes the base backup, then writes `LARGE_ROWS` rows of 4 MiB into the one open log file.
async fn fill_one_log(platform: &Arc<Platform>, id: ShortId) -> anyhow::Result<()> {
    let setup = "CREATE DATABASE app; CREATE TABLE app.t (i int primary key, b longblob)";
    sql_on(platform, id, setup).await?;
    platform.archive_wal(id).await?;
    let insert =
        "INSERT INTO app.t SELECT coalesce(max(i), 0) + 1, REPEAT('x', 4194304) FROM app.t";
    for _ in 1..=LARGE_ROWS {
        sql_on(platform, id, insert).await?;
    }
    Ok(())
}

/// A database whose archive holds one binary log file of more than 64 MiB recovers a branch
/// from it. On production a 68,970,837-byte file stopped the archive of a MySQL database, and
/// its 72 MB dump could not be uploaded for a recovery.
async fn recover_a_large_log(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let db = running_db(platform, name, engine, image).await?;
    fill_one_log(platform, db.id).await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let target = crate::clock::unix_ms();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    sql_on(platform, db.id, "INSERT INTO app.t VALUES (1000, 'late')").await?;
    let segment = platform.archive_wal(db.id).await?;
    ensure!(segment.size > 0, "{segment:?}");
    let request = PitrRestoreRequest {
        target_time: target,
        new_name: Some(format!("{name}-branch").parse()?),
        host_port: None,
    };
    let response = platform.restore_pitr(db.id, request).await?;
    let rows = "SELECT concat(count(*), ',', sum(length(b))) FROM app.t";
    let branch = sql_on(platform, response.app.id, rows).await?;
    let expected = format!("{LARGE_ROWS},{}", u64::from(LARGE_ROWS) * 4_194_304);
    ensure!(
        branch == expected,
        "the branch holds {branch}, not {expected}"
    );
    Ok(())
}

/// A backup restores whatever its size: the production MySQL dump holds 72 MB, and the single
/// upload of the runtime refused more than 16 MiB.
async fn restore_a_large_backup(
    platform: &Arc<Platform>,
    name: &str,
    engine: &str,
    image: &str,
) -> anyhow::Result<()> {
    let db = running_db(platform, name, engine, image).await?;
    fill_one_log(platform, db.id).await?;
    let backup = platform.run_backup(db.id).await?;
    sql_on(platform, db.id, "DELETE FROM app.t").await?;
    platform.restore_backup(db.id, &backup.id).await?;
    let rows = "SELECT concat(count(*), ',', sum(length(b))) FROM app.t";
    let restored = sql_on(platform, db.id, rows).await?;
    let expected = format!("{LARGE_ROWS},{}", u64::from(LARGE_ROWS) * 4_194_304);
    ensure!(
        restored == expected,
        "the database holds {restored}, not {expected}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_restores_a_backup_over_16_mib_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = restore_a_large_backup(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_recovers_from_a_binary_log_over_64_mib_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = recover_a_large_log(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_recovers_a_branch_to_a_second_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = recover_branch(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mariadb_recovers_a_branch_to_a_second_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = recover_branch(&platform, &name(), "mariadb", "mariadb:11.8-noble").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_recovers_in_place_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = recover_in_place(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mariadb_recovers_in_place_on_the_docker_engine() -> anyhow::Result<()> {
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = recover_in_place(&platform, &name(), "mariadb", "mariadb:11.8-noble").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mysql_keeps_its_data_when_a_binlog_is_missing_on_the_docker_engine() -> anyhow::Result<()>
{
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = refuse_a_gap(&platform, &name(), "mysql", "mysql:9").await;
    run.and(remove_apps(&platform).await)
}

#[tokio::test]
#[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
async fn mariadb_keeps_its_data_when_a_binlog_is_missing_on_the_docker_engine() -> anyhow::Result<()>
{
    catalog();
    let (platform, _dir) = docker_platform().await?;
    let run = refuse_a_gap(&platform, &name(), "mariadb", "mariadb:11.8-noble").await;
    run.and(remove_apps(&platform).await)
}
