//! Tests of the database backups.

use super::config::validate_backup_targets;
use super::drill::{
    compute_file_sha256, crc64_jones, detect_dump_format, extract_sql_table_name,
    simulate_restore_drill, stream_verify_drill,
};
use super::dump_file::ungzip_file_within;
use super::format::validate_backup_engine_format;
use super::new_database::{branch_spec, create_database_spec};
use super::restore::{RestorePlan, adapt_postgres_cluster_dump, restore_plan, retry_until};
use super::s3_list::parse_backup_snapshot;
use super::schedule::scheduled_slot_ms;
use super::ssh::{
    format_rsync_rsh, parse_host_key, rsync_uses_ssh, sanitize_sftp_path_component,
    validate_rsync_ssh_options,
};
use super::*;

/// Installs the engine catalog for the tests that read the dump and restore plans.
fn catalog() {
    let catalog: r3v3rs3_api::platform::EnginesCatalog =
        serde_json::from_str(include_str!("../../../../r3v3rs3/data/engines.json")).unwrap();
    r3v3rs3_api::platform::install_engines(catalog);
}

#[test]
fn a_schedule_names_one_moment_of_the_utc_day() {
    // 2026-10-17T00:00:00Z is 1792195200000 ms.
    let day = 1_792_195_200_000;
    assert_eq!(
        scheduled_slot_ms("03:30", day + 60_000),
        Some(day + 3 * 3_600_000 + 30 * 60_000)
    );
    // Exactly at the scheduled time the moment is still today's.
    assert_eq!(scheduled_slot_ms("03:30", day), Some(day + 12_600_000));
    assert_eq!(scheduled_slot_ms("", day), None);
    assert_eq!(scheduled_slot_ms("24:00", day), None);
    assert_eq!(scheduled_slot_ms("07:60", day), None);
    assert_eq!(scheduled_slot_ms("7:00", day), Some(day + 7 * 3_600_000));
}

#[tokio::test]
async fn gzip_round_trips() {
    let content = b"the dump content".to_vec();
    let tmp = std::env::temp_dir();
    let compressed = DumpFile::from_bytes(&gzip(&content).await.unwrap(), &tmp)
        .await
        .unwrap();
    let restored = DumpFile::gunzip(&compressed.path, &tmp).await.unwrap();
    assert_eq!(tokio::fs::read(&restored.path).await.unwrap(), content);
}

/// A backup from S3 is outside input: a gzip bomb must stop before the disk keeps less than
/// its reserve, not fill the disk. The reserve here leaves room for 8 MiB, and the bomb
/// holds 64 MiB of zeros in a few KiB.
#[tokio::test]
async fn a_gzip_bomb_stops_at_the_reserve_of_the_disk() -> anyhow::Result<()> {
    let tmp = std::env::temp_dir();
    let zeros = vec![0u8; 64 * 1024 * 1024];
    let bomb = DumpFile::from_bytes(&gzip(&zeros).await?, &tmp).await?;
    let free = super::super::prune::get_disk_space(&tmp)
        .context("the free space of the temp dir")?
        .available_bytes;
    let mut room = super::super::transfer::DiskRoom::with_reserve(&tmp, free - 8 * 1024 * 1024)?;
    let out = DumpFile::new(&tmp).await?;
    let err = ungzip_file_within(&bomb.path, &out.path, &mut room)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("would keep less than"), "{err}");
    let written = tokio::fs::metadata(&out.path).await?.len();
    assert!(
        written <= 8 * 1024 * 1024,
        "{written} bytes reached the disk"
    );
    Ok(())
}

/// The schedule is a time of day as `HH:MM` and `keep` is the number of backups that survive
/// (the API description of `BackupConfig`). A value outside of that is refused and the
/// stored settings stay, because the scheduler would take no backup at all with it.
#[tokio::test]
async fn backup_settings_with_a_wrong_schedule_or_no_kept_backup_are_refused() -> anyhow::Result<()>
{
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let valid = BackupConfig {
        schedule: "03:30".into(),
        keep: 2,
        ..Default::default()
    };
    platform.set_backup_config(valid.clone()).await?;
    let wrong_schedules = [
        "25:00",
        "24:00",
        "03:60",
        " 03:00",
        "03:00 ",
        "3:00",
        "3:00 PM",
        "03:00:00",
        "0300",
        "+3:00",
        "03-00",
        "aa:bb",
        "٠٣:٠٠",
    ];
    for schedule in wrong_schedules {
        let config = BackupConfig {
            schedule: schedule.into(),
            ..valid.clone()
        };
        let refused = platform.set_backup_config(config).await;
        assert!(is_invalid_backup_config(&refused), "{schedule:?}");
    }
    let no_backup = BackupConfig {
        keep: 0,
        ..valid.clone()
    };
    let refused = platform.set_backup_config(no_backup).await;
    assert!(is_invalid_backup_config(&refused));
    assert_eq!(platform.backup_config().await?, valid);

    for schedule in ["", "00:00", "23:59"] {
        let config = BackupConfig {
            schedule: schedule.into(),
            ..valid.clone()
        };
        platform.set_backup_config(config).await?;
    }
    Ok(())
}

/// The API shows the heartbeat URL without its token. A client that saves what it read
/// must keep the stored URL, and the shown form of a URL that is not stored must be
/// refused with the stored settings unchanged: the scheduler would ping a URL that names
/// no monitor, and the dead man's switch would report a failure for every good backup.
#[tokio::test]
async fn saving_the_shown_heartbeat_url_keeps_the_stored_one() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let stored = BackupConfig {
        heartbeat_url: Some("https://hc.example.com/path-token".into()),
        ..Default::default()
    };
    platform.set_backup_config(stored.clone()).await?;

    let shown = platform.backup_config().await?.without_secrets();
    assert_ne!(shown.heartbeat_url, stored.heartbeat_url);
    platform.set_backup_config(shown).await?;
    assert_eq!(platform.backup_config().await?, stored);

    let other = BackupConfig {
        heartbeat_url: Some("https://other.example.com/[REDACTED]".into()),
        ..Default::default()
    };
    let refused = platform.set_backup_config(other).await;
    assert!(is_invalid_backup_config(&refused), "{refused:?}");
    assert_eq!(platform.backup_config().await?, stored);

    let cleared = BackupConfig::default();
    platform.set_backup_config(cleared.clone()).await?;
    assert_eq!(platform.backup_config().await?, cleared);
    Ok(())
}

fn is_invalid_backup_config(result: &anyhow::Result<()>) -> bool {
    let error = result.as_ref().err().and_then(|err| err.downcast_ref());
    matches!(error, Some(Error::InvalidBackupConfig { .. }))
}

#[tokio::test]
async fn set_backup_config_atomic_updates_succeed() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;

    let s3 = Some(r3v3rs3_api::platform::S3Config {
        endpoint: "https://s3.example.com/b".into(),
        region: "us-east-1".into(),
        prefix: "db".into(),
        access_key: "AKIA".into(),
        secret_key: "secret_s3_key".into(),
    });
    let config = BackupConfig {
        s3,
        ..Default::default()
    };

    platform.set_backup_config(config).await?;

    let loaded = platform.backup_config().await?;
    assert!(loaded.s3.is_some());
    assert_eq!(loaded.s3.as_ref().unwrap().access_key, "AKIA");
    assert_eq!(
        platform.s3_secret().await?.as_deref(),
        Some("secret_s3_key")
    );

    Ok(())
}

/// The tenants of a shared PostgreSQL server live in databases of their own, so a backup
/// of the server must hold every database, and no role password that a restore could bring
/// back over the stored one.
#[test]
fn postgres_dumps_every_database_without_role_passwords() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    let plan = dump_plan("postgres", &info, "pass").unwrap();
    assert_eq!(plan.command[0], "pg_dumpall");
    assert!(plan.command.iter().any(|arg| arg == "--no-role-passwords"));
    assert!(plan.command.iter().any(|arg| arg == "--clean"));
    assert!(!plan.command.iter().any(|arg| arg == "pass"));
    assert_eq!(plan.env, ["PGPASSWORD=pass"]);
    assert!(plan.file.is_none());
}

/// A restore into a running server must end the connections of the databases it replaces,
/// keep the root role of its own session and stop at the first error instead of reporting
/// success over a half-restored server.
/// The adapted plan and script of a dump with the given content.
async fn adapt(plan: &RestorePlan, dump: &[u8]) -> Option<(RestorePlan, Vec<u8>)> {
    let dump = DumpFile::from_bytes(dump, &std::env::temp_dir())
        .await
        .unwrap();
    let (plan, script) = adapt_postgres_cluster_dump(plan, &dump).await.unwrap()?;
    Some((plan, tokio::fs::read(&script.path).await.unwrap()))
}

#[tokio::test]
async fn a_postgres_cluster_dump_restores_over_open_connections_and_stops_on_error() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    let plan = restore_plan("postgres", &info, "pass").unwrap();
    let dump = b"--\n-- PostgreSQL database cluster dump\n--\n\nDROP DATABASE IF EXISTS p_shop;\nDROP ROLE IF EXISTS p_shop;\nDROP ROLE IF EXISTS postgres;\nCREATE ROLE p_shop;\nCREATE ROLE postgres;\n\\connect template1\nDROP DATABASE postgres;\n";
    let (adapted, script) = adapt(&plan, dump).await.unwrap();
    let script = String::from_utf8(script).unwrap();
    assert!(script.contains("DROP DATABASE IF EXISTS p_shop WITH (FORCE);"));
    assert!(script.contains("DROP DATABASE postgres WITH (FORCE);"));
    assert!(script.contains("DROP ROLE IF EXISTS p_shop;"));
    assert!(script.contains("CREATE ROLE p_shop;"));
    assert!(!script.contains("ROLE IF EXISTS postgres;"));
    assert!(!script.contains("CREATE ROLE postgres;"));
    assert!(
        adapted
            .command
            .windows(2)
            .any(|w| w == ["-v", "ON_ERROR_STOP=1"])
    );
    assert_eq!(adapted.upload, plan.upload);
}

/// The rows of a table are user data: a row that reads like a statement of the dump and a
/// byte that is not UTF-8 reach the restore exactly as the dump holds them.
#[tokio::test]
async fn a_postgres_cluster_dump_keeps_table_rows_byte_for_byte() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    let plan = restore_plan("postgres", &info, "pass").unwrap();
    let rows: &[u8] = b"CREATE ROLE postgres;\nDROP DATABASE shop;\nlatin1 \xe9 byte\n\\.\n";
    let mut dump =
        b"--\n-- PostgreSQL database cluster dump\n--\n\nCOPY public.t (x) FROM stdin;\n".to_vec();
    dump.extend_from_slice(rows);
    dump.extend_from_slice(b"DROP DATABASE shop;\n");
    let (_, script) = adapt(&plan, &dump).await.unwrap();
    let copy = b"COPY public.t (x) FROM stdin;\n";
    let start = script.windows(copy.len()).position(|w| w == copy).unwrap() + copy.len();
    assert_eq!(&script[start..start + rows.len()], rows);
    assert!(script.ends_with(b"DROP DATABASE shop WITH (FORCE);\n"));
}

/// The backups taken before the cluster dump hold one database; they restore as before.
#[tokio::test]
async fn a_single_database_dump_restores_unchanged() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    let plan = restore_plan("postgres", &info, "pass").unwrap();
    let dump = b"--\n-- PostgreSQL database dump\n--\n\nCREATE TABLE public.t (x integer);\n";
    assert!(adapt(&plan, dump).await.is_none());
    let mysql = restore_plan("mysql", &info, "pass").unwrap();
    assert!(
        adapt(&mysql, b"-- PostgreSQL database cluster dump")
            .await
            .is_none()
    );
}

/// A restore that keeps failing until its deadline must say why it failed: an operator
/// cannot act on a bare timeout, for example when the dump is rejected every time.
#[tokio::test]
async fn a_restore_that_never_succeeds_reports_its_last_error() {
    let attempts = std::sync::atomic::AtomicU32::new(0);
    let result = retry_until(
        Duration::from_millis(50),
        Duration::from_millis(5),
        || async {
            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            anyhow::bail!("dump rejected on attempt {attempt}")
        },
    )
    .await;
    let message = format!("{:#}", result.unwrap_err());
    assert!(message.contains("dump rejected on attempt"), "{message}");
    assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) > 1);
    let done = retry_until(
        Duration::from_millis(50),
        Duration::from_millis(5),
        || async { anyhow::Ok(()) },
    );
    assert!(done.await.is_ok());
}

/// Two servers on one data directory corrupt it: a point-in-time branch must mount a volume
/// of its own, named like the volume of every new database, and must not stay a replica.
#[test]
fn a_pitr_branch_gets_its_own_data_volume() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("postgres").unwrap();
    let source_name: AppName = "shop-db".parse().unwrap();
    let mut source =
        create_database_spec(&source_name, "postgres", "postgres:17-alpine", &info, 5432).unwrap();
    source.replica_of = Some("abc-def".parse().unwrap());
    let branch_name: AppName = "shop-db-branch".parse().unwrap();
    let branch = branch_spec(&source, &branch_name, 5440).unwrap();
    assert_eq!(branch.volumes.len(), 1);
    assert_eq!(branch.volumes[0].volume.as_str(), "shop-db-branch-data");
    assert_ne!(branch.volumes[0].volume, source.volumes[0].volume);
    assert_eq!(branch.volumes[0].target.as_str(), info.data_path);
    assert_eq!(branch.host_port, Some(5440));
    assert!(branch.replica_of.is_none());
    assert_eq!(branch.database, source.database);
}

/// The `mysql` schema holds every account with its password hash; a restore of it would
/// bring back old passwords over the stored ones, so the dump leaves the system schemas out
/// and still takes every other database.
#[test]
fn mysql_dumps_leave_the_account_schema_out() {
    catalog();
    for engine in ["mysql", "mariadb"] {
        let info = r3v3rs3_api::platform::engine_info(engine).unwrap();
        let plan = dump_plan(engine, &info, "pass").unwrap();
        let script = &plan.command[2];
        assert!(!script.contains("--all-databases"), "{engine}");
        assert!(script.contains("NOT IN ('mysql', 'sys',"), "{engine}");
        assert!(script.contains("--databases $dbs"), "{engine}");
        assert!(!plan.command.iter().any(|arg| arg.contains("pass")));
        assert_eq!(plan.env, ["MYSQL_PWD=pass"]);
    }
}

/// A restore runs into the live server, which has executed transactions of its own; MySQL
/// refuses to set the GTID set of a dump over them, so the dump must not carry one.
#[test]
fn a_mysql_dump_carries_no_gtid_set() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("mysql").unwrap();
    let plan = dump_plan("mysql", &info, "pass").unwrap();
    assert!(plan.command[2].contains("--set-gtid-purged=OFF"));
}

#[test]
fn mongodb_dumps_and_restores_without_plaintext_password_in_command() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("mongodb").unwrap();
    let secret = "super:secret@pass";
    let dump = dump_plan("mongodb", &info, secret).unwrap();
    assert_eq!(
        dump.command,
        ["sh", "-c", "mongodump --uri=\"$MONGO_URI\" --archive"]
    );
    assert!(!dump.command.iter().any(|arg| arg.contains(secret)));
    assert_eq!(
        dump.env,
        [format!(
            "MONGO_URI={}",
            mongodb_uri(&info.user, secret).unwrap()
        )]
    );

    // The accounts live in the `admin` database; a restore must not bring back their old
    // passwords over the stored ones.
    let restore = restore_plan("mongodb", &info, secret).unwrap();
    assert!(restore.command[2].starts_with(
        "mongorestore --uri=\"$MONGO_URI\" --archive=/tmp/r3v3rs3-restore/dump.archive --drop"
    ));
    assert!(restore.command[2].contains("--nsExclude='admin.*'"));
    assert!(!restore.command.iter().any(|arg| arg.contains(secret)));
    assert_eq!(
        restore.env,
        [format!(
            "MONGO_URI={}",
            mongodb_uri(&info.user, secret).unwrap()
        )]
    );
}

#[test]
fn redis_downloads_its_dump_file_instead() {
    catalog();
    let info = r3v3rs3_api::platform::engine_info("redis").unwrap();
    let plan = dump_plan("redis", &info, "").unwrap();
    assert_eq!(plan.command, ["redis-cli", "SAVE"]);
    assert_eq!(plan.file.as_deref(), Some("/data/dump.rdb"));

    let plan = restore_plan("redis", &info, "").unwrap();
    assert!(plan.upload.is_none());
}

#[test]
fn every_dump_engine_has_a_restore_that_undoes_it() {
    catalog();
    for engine in ["postgres", "mariadb", "mysql", "mongodb"] {
        let info = r3v3rs3_api::platform::engine_info(engine).unwrap();
        let restore = restore_plan(engine, &info, "pass").unwrap();
        assert!(restore.upload.is_some(), "{engine} has no upload");
        assert!(!restore.command.is_empty());
    }
}

#[test]
fn dump_formats_are_detected_from_content_magic() {
    assert_eq!(detect_dump_format("redis", b"REDIS0009\xff"), "redis_rdb");
    assert_eq!(
        detect_dump_format("postgres", b"-- PostgreSQL database dump"),
        "postgres_dump"
    );
    assert_eq!(
        detect_dump_format("mysql", b"-- MySQL dump 10.13"),
        "mysql_dump"
    );
    assert_eq!(
        detect_dump_format("sqlite", b"SQLite format 3\0\x10"),
        "sqlite3"
    );
    assert_eq!(detect_dump_format("generic", b""), "empty");
}

/// A recovery from dumps alone reaches only the moments of the dumps, not any second: an
/// engine without a log archive, such as one a later catalog adds, is refused with its name
/// and gets no segment, instead of a recovery to a state it never had at the target.
#[tokio::test]
async fn an_engine_without_a_log_archive_offers_no_recovery() {
    let (command, _) = tokio::sync::mpsc::channel(1);
    let config = r3v3rs3_api::platform::PlatformConfig::default();
    let (platform, _fake, _dir) = super::super::tests::platform_with(&config, command)
        .await
        .unwrap();
    let platform = Arc::new(platform);
    // A stored database of an engine that no log archive covers; the catalog check of a new
    // app would refuse an engine it does not list, so the record goes into the store.
    let mut app = platform
        .add_app(super::super::tests::request("cache"), 1)
        .await
        .unwrap();
    app.spec.database = Some("keydb".into());
    platform.store.update_app(&app).await.unwrap();
    let unsupported = |err: anyhow::Error| {
        matches!(
            err.downcast_ref::<Error>(),
            Some(Error::PitrUnsupported { engine }) if engine == "keydb"
        )
    };
    assert!(unsupported(platform.archive_wal(app.id).await.unwrap_err()));
    assert!(unsupported(platform.pitr_range(app.id).await.unwrap_err()));
    let request = PitrRestoreRequest {
        target_time: 1,
        new_name: None,
        host_port: None,
    };
    let restore = platform.restore_pitr(app.id, request).await;
    assert!(unsupported(restore.unwrap_err()));
    assert!(platform.list_wal_segments(app.id).await.unwrap().is_empty());
}

#[test]
fn parses_s3_backup_snapshot_key() {
    let snap = parse_backup_snapshot(
        "databases",
        "databases/shop/1a2b.dump.gz",
        1024,
        "2026-10-21T18:00:00Z",
    )
    .unwrap()
    .snapshot;
    assert_eq!(snap.database_name, "shop");
    assert_eq!(snap.backup_id, "1a2b");
    assert_eq!(snap.size, 1024);

    let snap_noprefix =
        parse_backup_snapshot("", "users/snap99.sql.gz", 2048, "2026-10-21T19:00:00Z")
            .unwrap()
            .snapshot;
    assert_eq!(snap_noprefix.database_name, "users");
    assert_eq!(snap_noprefix.backup_id, "snap99");

    // Non-backup dump files are ignored
    assert!(parse_backup_snapshot("databases", "databases/shop/1a2b.json", 100, "").is_none());
    assert!(
        parse_backup_snapshot("databases", "disaster-recovery/123.r3bundle", 100, "").is_none()
    );
}

/// A bucket can hold the objects of others beside the prefix, and S3 compares a prefix as
/// plain text. So only a key under `prefix/` is a backup, and the name of a database stays
/// whole when it starts with the text of the prefix.
#[test]
fn a_snapshot_key_is_read_only_under_the_prefix() {
    let name =
        |key| parse_backup_snapshot("shop", key, 1, "").map(|dump| dump.snapshot.database_name);
    assert_eq!(name("shop/shop-db/1.dump.gz").as_deref(), Some("shop-db"));
    assert_eq!(name("shop/shop/1.dump.gz").as_deref(), Some("shop"));
    for key in [
        "shop-db/users/1.dump.gz",
        "other/users/1.dump.gz",
        "shop/../other/1.dump.gz",
        "shop/./users/1.dump.gz",
    ] {
        assert_eq!(name(key), None, "{key}");
    }
}

/// The key of a download or a restore comes from the caller, who may read the backups under
/// the prefix but no other object of the bucket. A refused key must reach no bucket and
/// leave no file; the listed key next to it proves that the bucket answers.
#[tokio::test]
async fn an_s3_download_stays_under_the_prefix() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let mut server = mockito::Server::new_async().await;
    let bucket = server
        .mock("GET", mockito::Matcher::Any)
        .with_body("dump")
        .expect(1)
        .create_async()
        .await;
    crate::platform::tests::set_s3(&platform, &server.url(), "shop").await?;
    for key in [
        "users/1.dump.gz",
        "shop-db/users/1.dump.gz",
        "shop/../other/1.dump.gz",
        "shop/disaster-recovery/1.r3bundle",
    ] {
        let err = platform.open_s3_backup(key).await.err().context(key)?;
        assert!(
            matches!(err.downcast_ref(), Some(Error::BackupNotFound { id }) if id == key),
            "{key}: {err:#}"
        );
    }
    assert!(!platform.backup_dir.exists(), "a refused key left files");
    let (_file, size) = platform.open_s3_backup("shop/users/1.dump.gz").await?;
    assert_eq!(size, 4);
    bucket.assert_async().await;
    Ok(())
}

/// Adds a database with the name `name` and returns its id.
async fn add_database(platform: &Platform, name: &str) -> anyhow::Result<ShortId> {
    let mut app = platform
        .add_app(crate::platform::tests::request(name), 1)
        .await?;
    app.spec.database = Some("postgres".into());
    platform.store.update_app(&app).await?;
    Ok(app.id)
}

/// A new database must never list, and so never restore, the backups of a renamed or a
/// deleted one with its name, and a rename must keep the backups. The names in the bucket
/// still find the backups of a database that is gone, for a recovery on a new server. An id
/// is also a valid name, and S3 compares a prefix as plain text, so the bucket here answers
/// every request with all its objects.
#[tokio::test]
async fn an_s3_list_follows_the_id_of_a_database() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let a = add_database(&platform, "shop").await?;
    let mut renamed = platform.app(a).await?;
    renamed.name = "store".parse()?;
    platform.store.update_app(&renamed).await?;
    let b = add_database(&platform, "shop").await?;
    let keys = [
        format!("{a}/shop/1.dump.gz"),
        format!("{a}/store/2.dump.gz"),
        format!("{b}/shop/3.dump.gz"),
        "shop/4.dump.gz".into(),
        format!("{b}/5.dump.gz"),
        format!("{b}z/shop/6.dump.gz"),
        "zzz-zzz/gone/7.dump.gz".into(),
    ];
    let objects: String = keys
        .iter()
        .map(|key| format!("<Contents><Key>db/{key}</Key><Size>1</Size></Contents>"))
        .collect();
    let mut server = mockito::Server::new_async().await;
    crate::platform::tests::set_s3(&platform, &server.url(), "db").await?;
    let fifth = format!("{b} 5");
    let all = [
        "store 1", "store 2", "shop 3", "shop 4", &fifth, "shop 6", "gone 7",
    ];
    for (name, prefix, expected) in [
        (Some("store"), format!("db/{a}"), &all[..2]),
        (Some("shop"), format!("db/{b}"), &all[2..3]),
        (Some("gone"), "db/".into(), &all[6..]),
        (None, "db/".into(), &all[..]),
    ] {
        let bucket = server
            .mock("GET", mockito::Matcher::Any)
            .match_query(mockito::Matcher::UrlEncoded("prefix".into(), prefix))
            .with_body(format!("<ListBucketResult>{objects}</ListBucketResult>"))
            .expect(1)
            .create_async()
            .await;
        let list = platform.list_s3_backups(name).await?;
        let shown: Vec<_> = list
            .iter()
            .map(|snap| format!("{} {}", snap.database_name, snap.backup_id))
            .collect();
        assert_eq!(shown, expected, "{name:?}");
        bucket.assert_async().await;
    }
    Ok(())
}

/// A backup of the database `shop` with the id `bcd-fgh`.
fn shop_backup() -> anyhow::Result<BackupEntry> {
    let entry = serde_json::json!({
        "id": "1a2b", "app": "bcd-fgh", "name": "shop", "engine": "postgres",
        "size": 4, "sha256": "", "created_at": 1,
    });
    Ok(serde_json::from_value(entry)?)
}

/// The directory on an SFTP target must not depend on the name, which a new database can
/// take over.
#[test]
fn an_sftp_directory_is_named_by_the_id_of_the_database() -> anyhow::Result<()> {
    let entry = shop_backup()?;
    let file = std::path::Path::new("/tmp/1a2b.dump.gz");
    let batch = Platform::build_sftp_batch("/backups/", &entry, file, file)?;
    assert!(batch.contains("-mkdir \"/backups/bcd-fgh\"\n"), "{batch}");
    assert!(batch.contains("\"/backups/bcd-fgh/\"\n"), "{batch}");
    assert!(!batch.contains("shop"), "{batch}");
    Ok(())
}

/// The requirement: the private key of an SFTP target lies in the temporary directory only
/// while its upload runs, also when the command does not start.
#[tokio::test]
async fn a_failed_sftp_upload_leaves_no_private_key_behind() -> anyhow::Result<()> {
    let secret = "BEGIN a placeholder that is no key\nabc\n";
    let key = Platform::prepare_sftp_key(secret).await?;
    let key = key.context("no key file")?;
    let path = key.path().to_path_buf();
    assert_eq!(std::fs::read_to_string(&path)?, secret);
    let upload = async move {
        let mut cmd = tokio::process::Command::new("/nonexistent/sftp");
        cmd.arg("-i").arg(key.path());
        Platform::execute_sftp_batch(cmd, "quit\n").await
    };
    assert!(upload.await.is_err());
    assert!(!path.exists(), "{} is left", path.display());
    Ok(())
}

/// The same rule as for an SFTP target.
#[test]
fn an_rsync_directory_is_named_by_the_id_of_the_database() -> anyhow::Result<()> {
    let rsync = r3v3rs3_api::platform::RsyncConfig {
        destination: "backup@example.com:/backups/".into(),
        ssh_options: String::new(),
        host_key: String::new(),
        password: String::new(),
    };
    assert_eq!(
        Platform::rsync_dest(&rsync, &shop_backup()?),
        "backup@example.com:/backups/bcd-fgh"
    );
    Ok(())
}

#[test]
fn backup_config_heartbeat_url_roundtrip() {
    let json = r#"{"schedule":"03:00","keep":14,"heartbeat_url":"https://hc-ping.com/123"}"#;
    let config: BackupConfig = serde_json::from_str(json).unwrap();
    assert_eq!(config.schedule, "03:00");
    assert_eq!(config.keep, 14);
    assert_eq!(
        config.heartbeat_url.as_deref(),
        Some("https://hc-ping.com/123")
    );
}

#[test]
fn extract_sql_table_name_handles_various_syntaxes() {
    assert_eq!(
        extract_sql_table_name("CREATE TABLE users (id int);").as_deref(),
        Some("users")
    );
    assert_eq!(
        extract_sql_table_name("create table if not exists public.\"orders\" (id int);").as_deref(),
        Some("orders")
    );
    assert_eq!(
        extract_sql_table_name("CREATE TABLE `mydb`.`sessions` (").as_deref(),
        Some("sessions")
    );
    assert_eq!(
        extract_sql_table_name("CREATE OR REPLACE TABLE logs (").as_deref(),
        Some("logs")
    );
    assert_eq!(extract_sql_table_name("SELECT * FROM users;"), None);
}

#[test]
fn simulate_restore_drill_postgresql_with_tables_and_data() {
    let dump = b"-- PostgreSQL database dump\n\
                     CREATE TABLE public.users (\n  id int\n);\n\
                     COPY public.users (id) FROM stdin;\n1\n\\.\n\
                     CREATE TABLE public.orders (\n  id int\n);\n\
                     INSERT INTO public.orders VALUES (1);\n\
                     -- PostgreSQL database dump complete\n";
    let started = std::time::Instant::now();
    let drill = simulate_restore_drill("postgres", dump, started);
    assert!(drill.integrity_check_passed);
    assert_eq!(drill.drill_mode, "postgres_schema_drill");
    assert_eq!(drill.table_count, 2);
    assert_eq!(drill.tables_sample, vec!["users", "orders"]);
    assert!(drill.has_data);
    assert_eq!(drill.schema_objects_count, 4);
}

#[test]
fn simulate_restore_drill_redis_rdb() {
    let mut rdb = b"REDIS0009\xfa\x09redis-ver\x057.2.4\xff".to_vec();
    rdb.extend_from_slice(&[0u8; 8]); // 8-byte checksum
    let started = std::time::Instant::now();
    let drill = simulate_restore_drill("redis", &rdb, started);
    assert!(drill.integrity_check_passed);
    assert_eq!(drill.drill_mode, "redis_rdb_drill");
    assert_eq!(drill.table_count, 1);
    assert_eq!(drill.tables_sample, vec!["keyspace_0"]);
    assert!(drill.has_data);
}

#[test]
fn simulate_restore_drill_sqlite_binary() {
    let mut header = b"SQLite format 3\0".to_vec();
    header.extend_from_slice(&[0x10, 0x00]); // 4096 page size
    header.resize(100, 0);
    let started = std::time::Instant::now();
    let drill = simulate_restore_drill("sqlite", &header, started);
    assert!(drill.integrity_check_passed);
    assert_eq!(drill.drill_mode, "sqlite_file_drill");
    assert_eq!(drill.table_count, 1);
}

#[test]
fn simulate_restore_drill_detects_corrupt_payload() {
    let corrupt = b"random broken garbage bytes without any valid headers";
    let started = std::time::Instant::now();
    let drill = simulate_restore_drill("postgres", corrupt, started);
    assert!(!drill.integrity_check_passed);
    assert_eq!(drill.table_count, 0);
    assert!(!drill.has_data);
}

#[tokio::test]
async fn test_source_and_target_wal_dirs_are_distinct() {
    let (platform, _dir) = crate::platform::tests::platform().await.unwrap();
    let source_app = platform
        .add_app(crate::platform::tests::request("shop-db"), 1)
        .await
        .unwrap();
    let target_app = platform
        .add_app(crate::platform::tests::request("shop-clone"), 2)
        .await
        .unwrap();
    let source_wal = platform.wal_dir(source_app.id).await.unwrap();
    let target_wal = platform.wal_dir(target_app.id).await.unwrap();
    assert_ne!(source_wal, target_wal);
    assert!(source_wal.ends_with(format!("{}/wal", source_app.id)));
    assert!(target_wal.ends_with(format!("{}/wal", target_app.id)));
}

/// A stopped database changes nothing and its container cannot run a dump, so its due
/// backup is not tried: no failure starts a retry wait. A running one is tried.
#[tokio::test]
async fn a_stopped_database_skips_its_scheduled_backup() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let request = crate::platform::tests::request("shop-db");
    let mut db = platform.add_app(request, 1).await?;
    // The engine catalog is not installed in the test, so the spec goes in directly.
    db.spec.database = Some("postgres".into());
    platform.store.update_app(&db).await?;
    let slot = 1_000_000_000i64;
    platform.store.set_app_stopped(db.id, true).await?;
    check_due_backup(&platform, db.id, slot).await?;
    assert!(
        platform.is_backup_due(db.id, slot, slot),
        "the backup was tried"
    );

    platform.store.set_app_stopped(db.id, false).await?;
    check_due_backup(&platform, db.id, slot).await?;
    assert!(
        !platform.is_backup_due(db.id, slot, slot),
        "the backup was not tried"
    );
    Ok(())
}

/// A managed database, as the store holds it.
async fn database(platform: &Platform, name: &str, now: u64) -> anyhow::Result<AppEntry> {
    let mut db = platform
        .add_app(crate::platform::tests::request(name), now)
        .await?;
    // The engine catalog is not installed in the test, so the spec goes in directly.
    db.spec.database = Some("postgres".into());
    platform.store.update_app(&db).await?;
    Ok(db)
}

/// The backups of each database are its own: a backup directory that cannot be read, here
/// a file where the directory belongs, must not cost the databases after it their
/// scheduled backup. The round visits the databases in the order of their names.
#[tokio::test]
async fn an_unreadable_backup_directory_stops_no_other_database() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let broken = database(&platform, "a-db", 1).await?;
    let healthy = database(&platform, "b-db", 2).await?;
    let dir = platform.backup_dir(broken.id).await?;
    tokio::fs::create_dir_all(dir.parent().context("the directory has no parent")?).await?;
    tokio::fs::write(&dir, b"not a directory").await?;
    let slot = 1_000_000_000i64;
    let config = platform.backup_config().await?;

    let round = platform.check_database_backups(slot, slot, &config).await;
    assert!(round.is_ok(), "the round stopped: {round:?}");
    assert!(
        !platform.is_backup_due(healthy.id, slot, slot),
        "the backup of the database after the broken one was not tried"
    );
    assert!(
        !platform.is_backup_due(broken.id, slot, slot + 30_000),
        "the failed check is tried again at the next round"
    );
    Ok(())
}

/// A shutdown cannot wait for the backups of every database, so the round stops before the
/// next one. That database stays due: the next platform takes its backup at once.
#[tokio::test]
async fn a_shutdown_ends_the_backup_round_before_the_next_database() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let next = database(&platform, "a-db", 1).await?;
    let slot = 1_000_000_000i64;
    let config = platform.backup_config().await?;
    platform.shutdown_token().cancel();
    platform.check_database_backups(slot, slot, &config).await?;
    assert!(
        platform.is_backup_due(next.id, slot, slot),
        "the backup was tried during the shutdown"
    );
    Ok(())
}

/// Runs `upload` against a backup server that accepts the connection and then never answers,
/// cancels the shutdown token as soon as the client is connected, and returns the error.
async fn cut_upload<F: Future<Output = anyhow::Result<()>>>(
    platform: &Platform,
    listener: &tokio::net::TcpListener,
    upload: F,
) -> anyhow::Result<anyhow::Error> {
    let stop = async {
        let (stream, _) = listener.accept().await?;
        platform.shutdown_token().cancel();
        anyhow::Ok(stream)
    };
    let both = async { tokio::join!(upload, stop) };
    let (result, stream) = tokio::time::timeout(Duration::from_secs(20), both)
        .await
        .context("the upload outlives the shutdown")?;
    let _stream = stream?;
    result.err().context("the upload succeeded")
}

/// The user's decision: a shutdown stops a running backup. An upload to a server that stopped
/// answering would else hold the shutdown for its limit of five minutes.
#[tokio::test]
async fn a_shutdown_ends_an_sftp_upload() -> anyhow::Result<()> {
    let (platform, dir) = crate::platform::tests::platform().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mut sftp = sftp_target(&public_key("ssh-ed25519"));
    sftp.host = "127.0.0.1".into();
    sftp.port = listener.local_addr()?.port();
    let config = BackupConfig {
        sftp: Some(sftp),
        ..Default::default()
    };
    platform.set_backup_config(config).await?;
    let (entry, file) = (shop_backup()?, dir.0.join("1a2b.dump.gz"));
    std::fs::write(&file, b"dump")?;
    let upload = platform.upload_to_sftp(&entry, &file, &file);
    let err = cut_upload(&platform, &listener, upload).await?;
    assert!(is_stopped(&err), "{err:#}");
    Ok(())
}

/// A shutdown that stops the upload to one target must not start the upload to the next one.
#[tokio::test]
async fn no_upload_starts_after_the_shutdown_began() -> anyhow::Result<()> {
    let (platform, dir) = crate::platform::tests::platform().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    crate::platform::tests::set_s3(&platform, &format!("http://{address}"), "").await?;
    let mut config = platform.backup_config().await?;
    let mut sftp = sftp_target(&public_key("ssh-ed25519"));
    (sftp.host, sftp.port) = ("127.0.0.1".into(), address.port());
    config.sftp = Some(sftp);
    config.rsync = Some(rsync_target(&format!("rsync://{address}/backups"), ""));
    platform.set_backup_config(config).await?;
    let file = dir.0.join("1a2b.dump.gz");
    std::fs::write(&file, b"dump")?;

    platform.shutdown_token().cancel();
    let entry = shop_backup()?;
    let connection = tokio::select! {
        accepted = listener.accept() => Some(accepted?),
        () = async {
            platform.dispatch_remote_backups(&entry, &file, &file).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        } => None,
    };
    assert!(connection.is_none(), "an upload started");
    Ok(())
}

/// The same rule as for an SFTP target.
#[tokio::test]
async fn a_shutdown_ends_an_rsync_upload() -> anyhow::Result<()> {
    let (platform, dir) = crate::platform::tests::platform().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let destination = format!("rsync://{}/backups", listener.local_addr()?);
    let config = BackupConfig {
        rsync: Some(rsync_target(&destination, "")),
        ..Default::default()
    };
    platform.set_backup_config(config).await?;
    let (entry, file) = (shop_backup()?, dir.0.join("1a2b.dump.gz"));
    std::fs::write(&file, b"dump")?;
    let upload = platform.upload_to_rsync(&entry, &file, &file);
    let err = cut_upload(&platform, &listener, upload).await?;
    assert!(is_stopped(&err), "{err:#}");
    Ok(())
}

/// A failed scheduled backup must wait before its next try, however long it took to fail.
/// The round here started long before the failure, as the round of a dump that times out
/// does, so a wait counted from the start of the round would already be over.
#[tokio::test]
async fn a_slow_failure_still_waits_before_the_next_try() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let broken = database(&platform, "a-db", 1).await?;
    let failing = database(&platform, "b-db", 2).await?;
    let dir = platform.backup_dir(broken.id).await?;
    tokio::fs::create_dir_all(dir.parent().context("the directory has no parent")?).await?;
    tokio::fs::write(&dir, b"not a directory").await?;
    let round_start = 1_000_000_000i64;
    let config = platform.backup_config().await?;

    platform
        .check_database_backups(round_start, round_start, &config)
        .await?;
    let soon = unix_ms() as i64 + 30_000;
    assert!(
        !platform.is_backup_due(failing.id, round_start, soon),
        "the failed backup is tried again at the next round"
    );
    assert!(
        !platform.is_backup_due(broken.id, round_start, soon),
        "the failed check is tried again at the next round"
    );
    // The backup is tried again later: the wait ends.
    let later = unix_ms() as i64 + 3_600_000;
    assert!(platform.is_backup_due(failing.id, round_start, later));
    Ok(())
}

/// A database whose settings keep one backup, with the manifest of an older backup.
async fn database_with_old_backup(
    platform: &Platform,
) -> anyhow::Result<(AppEntry, std::path::PathBuf)> {
    let db = database(platform, "shop-db", 1).await?;
    let config = BackupConfig {
        keep: 1,
        ..platform.backup_config().await?
    };
    platform.set_backup_config(config).await?;
    let dir = platform.backup_dir(db.id).await?;
    tokio::fs::create_dir_all(&dir).await?;
    let old = serde_json::to_vec(&backup_of(&db, "0ld", 1))?;
    tokio::fs::write(dir.join("0ld.json"), old).await?;
    Ok((db, dir))
}

fn backup_of(db: &AppEntry, id: &str, created_at: i64) -> BackupEntry {
    BackupEntry {
        id: id.into(),
        app: db.id,
        name: db.name.to_string(),
        engine: "postgres".into(),
        size: 4,
        sha256: String::new(),
        created_at,
        verified_at: None,
        verification_status: None,
        drill: None,
    }
}

/// Stores a new dump as a backup and returns the ids that the list shows after it.
async fn keep_new_backup(
    platform: &Platform,
    db: &AppEntry,
    dir: &std::path::Path,
) -> anyhow::Result<Vec<String>> {
    let dump = dir.join("2e3.dump.gz");
    tokio::fs::write(&dump, b"dump").await?;
    let entry = backup_of(db, "2e3", 2);
    platform.keep_backup(&entry, &dump).await?;
    assert_eq!(tokio::fs::read(&dump).await?, b"dump");
    let listed = platform.list_backups(db.id).await?;
    Ok(listed.into_iter().map(|entry| entry.id).collect())
}

/// The retention deletes the oldest backups beyond `keep`. The dump of an old backup that an
/// operator removed by hand is what the deletion wants, so its manifest goes too, and the
/// new backup must survive.
#[tokio::test]
async fn an_old_backup_without_its_dump_leaves_the_list() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let (db, dir) = database_with_old_backup(&platform).await?;
    assert_eq!(keep_new_backup(&platform, &db, &dir).await?, ["2e3"]);
    Ok(())
}

/// A finished backup is the only copy of the newest data. An old backup that cannot be
/// deleted, here a directory where its dump belongs, must not cost the new one.
#[tokio::test]
async fn a_failed_retention_keeps_the_new_backup() -> anyhow::Result<()> {
    let (platform, _dir) = crate::platform::tests::platform().await?;
    let (db, dir) = database_with_old_backup(&platform).await?;
    tokio::fs::create_dir(dir.join("0ld.dump.gz")).await?;
    assert_eq!(keep_new_backup(&platform, &db, &dir).await?, ["2e3", "0ld"]);
    Ok(())
}

/// Runs the scheduled backup check of the database at the start of its due slot.
async fn check_due_backup(platform: &Platform, id: ShortId, slot: i64) -> anyhow::Result<()> {
    let config = platform.backup_config().await?;
    let app = platform.app(id).await?;
    platform.check_app_backup(&app, slot, slot, &config).await
}

#[tokio::test]
async fn test_scheduled_backup_retry_backoff_and_limit() {
    let (platform, _dir) = crate::platform::tests::platform().await.unwrap();
    let app = platform
        .add_app(crate::platform::tests::request("retry-db"), 1)
        .await
        .unwrap();
    let slot = 1_000_000_000i64;

    // Initially due
    assert!(platform.is_backup_due(app.id, slot, slot));

    // 1st failure: 1 min backoff
    platform.record_backup_failure(app.id, slot, slot);
    assert!(!platform.is_backup_due(app.id, slot, slot + 30_000));
    assert!(platform.is_backup_due(app.id, slot, slot + 60_000));

    // 2nd failure: 5 min backoff
    let t1 = slot + 60_000;
    platform.record_backup_failure(app.id, slot, t1);
    assert!(!platform.is_backup_due(app.id, slot, t1 + 60_000));
    assert!(platform.is_backup_due(app.id, slot, t1 + 300_000));

    // 3rd failure: limit reached (3 attempts max)
    let t2 = t1 + 300_000;
    platform.record_backup_failure(app.id, slot, t2);
    assert!(!platform.is_backup_due(app.id, slot, t2 + 10_000_000));

    // Tomorrow's slot resets retry tracking
    let next_slot = slot + 86_400_000;
    assert!(platform.is_backup_due(app.id, next_slot, next_slot));

    // Success clears failure record
    platform.record_backup_success(app.id);
    assert!(platform.is_backup_due(app.id, slot, slot));
}

#[tokio::test]
async fn test_streaming_backup_and_verification() {
    let temp = crate::platform::tests::TempDir(
        std::env::temp_dir().join(format!("r3v3rs3-test-{}", ShortId::new())),
    );
    tokio::fs::create_dir_all(&temp.0).await.unwrap();
    let dump_path = temp.0.join("test.dump.gz");

    let postgres_dump = b"-- PostgreSQL database dump\n\
                             CREATE TABLE users (id int);\n\
                             INSERT INTO users VALUES (1);\n\
                             -- PostgreSQL database dump complete\n";

    let plain = DumpFile::from_bytes(postgres_dump, &temp.0).await.unwrap();
    let (size, sha256) = super::super::transfer::gzip_file(&plain.path, &dump_path)
        .await
        .unwrap();
    assert!(size > 0);
    assert!(!sha256.is_empty());

    let file_sha = compute_file_sha256(&dump_path).await.unwrap();
    assert_eq!(sha256, file_sha);

    let started = std::time::Instant::now();
    let (drill, uncompressed_size) = stream_verify_drill("postgres", &dump_path, started)
        .await
        .unwrap();

    assert!(drill.integrity_check_passed);
    assert_eq!(drill.drill_mode, "postgres_schema_drill");
    assert_eq!(drill.table_count, 1);
    assert!(drill.has_data);
    assert_eq!(uncompressed_size, postgres_dump.len() as u64);
}

/// Verifies `bytes` as a stored backup of `engine` through the drill of
/// `test_database_backup`.
async fn drill_passes(engine: &str, bytes: &[u8]) -> bool {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-drill-{:08x}", rand::random::<u32>()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let path = dir.join("b.dump.gz");
    let plain = DumpFile::from_bytes(bytes, &dir).await.unwrap();
    super::super::transfer::gzip_file(&plain.path, &path)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let (drill, _) = stream_verify_drill(engine, &path, started).await.unwrap();
    tokio::fs::remove_dir_all(&dir).await.unwrap();
    drill.integrity_check_passed
}

/// The trailer of a complete dump (taken from pg_dumpall 17, pg_dump 17, mysqldump 8.4,
/// mariadb-dump 11 and mongodump 100.x) proves that the dump ran to its end. A dump that a
/// failed or killed run cut short has no trailer and cannot restore every database, so the
/// verification must fail it; a complete dump of an empty server must pass.
/// The check value of CRC-64/Jones from the test of `crc64.c` in Redis.
#[test]
fn the_rdb_checksum_matches_the_redis_check_value() {
    assert_eq!(crc64_jones(b"123456789"), 0xe9c6_d914_c4b8_d9ca);
}

#[tokio::test]
async fn only_a_dump_that_ran_to_its_end_verifies() {
    let pg_head =
        "--\n-- PostgreSQL database cluster dump\n--\n\nSET default_transaction_read_only = off;\n";
    let pg_db = "--\n-- PostgreSQL database dump\n--\n\nCREATE TABLE public.a (i integer);\nCOPY public.a (i) FROM stdin;\n1\n\\.\n\n--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict AbC123\n\n";
    let pg_tail = "--\n-- PostgreSQL database cluster dump complete\n--\n\n";
    let complete = format!("{pg_head}{pg_db}{pg_tail}");
    assert!(drill_passes("postgres", complete.as_bytes()).await);
    assert!(drill_passes("postgres", pg_db.as_bytes()).await);
    assert!(!drill_passes("postgres", pg_head.as_bytes()).await);
    let cut_after_first_db = format!("{pg_head}{pg_db}");
    assert!(!drill_passes("postgres", cut_after_first_db.as_bytes()).await);

    let my = "-- MySQL dump 10.13\n/*!40101 SET NAMES utf8mb4 */;\nCREATE TABLE `a` (`i` int);\nINSERT INTO `a` VALUES (1);\n/*!40111 SET SQL_NOTES=@OLD_SQL_NOTES */;\n\n-- Dump completed on 2026-11-17 16:49:42\n";
    assert!(drill_passes("mysql", my.as_bytes()).await);
    let cut = &my[..my.find("INSERT").unwrap() + 12];
    assert!(!drill_passes("mysql", cut.as_bytes()).await);
    assert!(drill_passes("mysql", b"-- MySQL dump: no user databases\n").await);
    assert!(drill_passes("mariadb", b"-- MariaDB dump: no user databases\n").await);

    let mut archive = vec![0x6d, 0xe2, 0x99, 0x81, 0x05, 0, 0, 0, 0x00];
    archive.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
    assert!(drill_passes("mongodb", &archive).await);
    assert!(!drill_passes("mongodb", &archive[..9]).await);

    let mut rdb = b"REDIS0011\xfa\x09redis-ver\x057.4.1\xff".to_vec();
    rdb.extend_from_slice(&crc64_jones(&rdb).to_le_bytes());
    assert!(drill_passes("redis", &rdb).await);
    assert!(!drill_passes("redis", &rdb[..rdb.len() - 3]).await);
    assert!(!drill_passes("redis", b"REDIS0011\xfa\x09redis-ver").await);
}

#[test]
fn test_validate_rsync_ssh_options_valid() {
    let valid = [
        "",
        "   ",
        "ssh -p 2222",
        "-p 22",
        "ssh -p 2222 -i /root/.ssh/id_rsa",
        "ssh -o ConnectTimeout=10",
        "ssh -o BatchMode=yes",
        "-4 -p 2222 -q",
    ];
    for opt in valid {
        assert!(
            validate_rsync_ssh_options(opt).is_ok(),
            "should be valid: {opt}"
        );
    }
}

/// An SSH public key as RFC 4253 section 6.6 writes it: the length of the type, the type and
/// the key data.
fn public_key(kind: &str) -> String {
    use base64::Engine as _;
    let mut blob = (kind.len() as u32).to_be_bytes().to_vec();
    blob.extend_from_slice(kind.as_bytes());
    blob.extend_from_slice(&[7; 36]);
    let blob = base64::engine::general_purpose::STANDARD.encode(blob);
    format!("{kind} {blob}")
}

/// The requirement: the setting takes the output of `ssh-keyscan` and the line of a `.pub`
/// file, and nothing that adds another host or another key to the known hosts file.
#[test]
fn a_host_key_is_one_key_of_a_known_type() -> anyhow::Result<()> {
    let key = public_key("ssh-ed25519");
    for value in [
        key.clone(),
        format!("  {key}\n"),
        format!("[backup.example.com]:2222 {key}"),
        format!("{key} root@backup"),
    ] {
        assert_eq!(parse_host_key(&value)?, key, "{value}");
    }
    let blob = key.split(' ').nth(1).unwrap_or_default();
    for value in [
        String::new(),
        "ssh-ed25519".to_string(),
        "ssh-ed25519 not-base64".to_string(),
        "ssh-ed25519 AAAA".to_string(),
        format!("ssh-rsa {blob}"),
        format!("ssh-unknown {blob}"),
        format!("{key}\n* {key}"),
    ] {
        assert!(parse_host_key(&value).is_err(), "{value}");
    }
    Ok(())
}

fn sftp_target(host_key: &str) -> r3v3rs3_api::platform::SftpConfig {
    r3v3rs3_api::platform::SftpConfig {
        host: "backup.example.com".into(),
        port: 2222,
        user: "backup".into(),
        path: "/backups".into(),
        host_key: host_key.into(),
        ..Default::default()
    }
}

fn rsync_target(destination: &str, ssh_options: &str) -> r3v3rs3_api::platform::RsyncConfig {
    r3v3rs3_api::platform::RsyncConfig {
        destination: destination.into(),
        ssh_options: ssh_options.into(),
        ..Default::default()
    }
}

/// The attack: a machine in the network answers as the backup server and gets the backups.
/// OpenSSH takes the first value of an option (ssh_config(5)), so the check comes first.
#[test]
fn every_ssh_upload_checks_the_host_key() -> anyhow::Result<()> {
    let known_hosts = std::path::Path::new("/tmp/kh");
    let checks = [
        "StrictHostKeyChecking=yes",
        "UserKnownHostsFile=/tmp/kh",
        "GlobalKnownHostsFile=/dev/null",
    ];
    let cmd = Platform::build_sftp_cmd(&sftp_target(""), None, known_hosts);
    let args: Vec<_> = cmd
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy())
        .collect();
    let sftp = args.join(" ");
    let rsync = format_rsync_rsh("ssh -p 2222", known_hosts)?;
    for command in [&sftp, &rsync] {
        for check in checks {
            assert!(command.contains(&format!("-o {check}")), "{command}");
        }
        assert!(!command.contains("StrictHostKeyChecking=no"), "{command}");
    }
    assert!(rsync.ends_with(" -p 2222"), "{rsync}");
    Ok(())
}

/// The forms of a destination, from the rsync(1) manual.
#[test]
fn an_rsync_destination_over_ssh_is_recognized() {
    for destination in ["host:/b", "user@host:b", "[2001:db8::1]:/b", "u@[::1]:/b"] {
        assert!(
            rsync_uses_ssh(&rsync_target(destination, "")),
            "{destination}"
        );
    }
    for destination in ["/srv/b", "./a:b", "rsync://host/b", "host::b", "[::1]::b"] {
        assert!(
            !rsync_uses_ssh(&rsync_target(destination, "")),
            "{destination}"
        );
    }
    assert!(rsync_uses_ssh(&rsync_target("host::b", "ssh -p 22")));
}

/// The requirement: a new SSH target needs its host key, and a stored target of an older
/// release does not block a change of another setting.
#[test]
fn a_new_ssh_target_needs_a_host_key() {
    let key = public_key("ssh-ed25519");
    let none = BackupConfig::default();
    let with_sftp = |host_key: &str| BackupConfig {
        sftp: Some(sftp_target(host_key)),
        ..Default::default()
    };
    let with_rsync = |destination: &str| BackupConfig {
        rsync: Some(rsync_target(destination, "")),
        ..Default::default()
    };
    assert!(validate_backup_targets(&with_sftp(""), &none).is_err());
    assert!(validate_backup_targets(&with_rsync("host:/b"), &none).is_err());
    assert!(validate_backup_targets(&with_sftp(&key), &none).is_ok());
    assert!(validate_backup_targets(&with_rsync("/srv/b"), &none).is_ok());

    let old = with_sftp("");
    let changed = BackupConfig {
        keep: 3,
        ..old.clone()
    };
    assert!(validate_backup_targets(&changed, &old).is_ok());
}

#[test]
fn test_validate_rsync_ssh_options_rejects_injections() {
    let invalid = [
        "bash -c 'id'",
        "sh -c 'curl evil.com'",
        "ssh -o ProxyCommand='bash -c id'",
        "ssh -o LocalCommand=id",
        "ssh -p 2222; rm -rf /",
        "ssh -p 2222 | cat",
        "ssh -p 2222 && whoami",
        "ssh -p 999999",
        "ssh -p 0",
        "ssh -i ../../../etc/shadow",
        "ssh -o DisallowedOption=123",
        "ssh -o StrictHostKeyChecking=no",
        "ssh -o UserKnownHostsFile=/dev/null",
        "ssh -o HostKeyAlias=other",
        "ssh -F /tmp/config",
        "ssh `whoami`",
        "ssh $(whoami)",
    ];
    for opt in invalid {
        assert!(
            validate_rsync_ssh_options(opt).is_err(),
            "should be rejected: {opt}"
        );
    }
}

#[test]
fn test_sanitize_sftp_path_valid() {
    let valid = ["/var/backups", "backups/db", "my_backup-1", "backups.prod"];
    for path in valid {
        assert!(
            sanitize_sftp_path_component(path).is_ok(),
            "should be valid: {path}"
        );
    }
}

#[test]
fn test_sanitize_sftp_path_rejects_injections() {
    let invalid = [
        "",
        "   ",
        "backup\n!id\n",
        "backup\r!whoami",
        "!sh",
        "\"/backups\"",
        "backup\\path",
        "backup;rm",
        "backup`id`",
        "backup$var",
    ];
    for path in invalid {
        assert!(
            sanitize_sftp_path_component(path).is_err(),
            "should be rejected: {path}"
        );
    }
}

#[test]
fn test_validate_backup_engine_format_redis() {
    assert!(validate_backup_engine_format("redis", b"REDIS0009\xfa\tredis-ver\x057.0.0").is_ok());
    assert!(
        validate_backup_engine_format("redis", b"-- PostgreSQL dump\nCREATE TABLE foo;").is_err()
    );
    assert!(validate_backup_engine_format("redis", b"").is_err());
    assert!(validate_backup_engine_format("redis", b"\x00\x01\x02\x03").is_err());
}

#[test]
fn test_validate_backup_engine_format_postgres() {
    assert!(
        validate_backup_engine_format(
            "postgres",
            b"-- PostgreSQL database dump\nSET statement_timeout = 0;"
        )
        .is_ok()
    );
    assert!(validate_backup_engine_format("postgres", b"PGDMP\x01\x02").is_ok());
    assert!(validate_backup_engine_format("postgres", b"REDIS0009\xfa").is_err());
    assert!(
        validate_backup_engine_format("postgres", b"-- MySQL dump 10.13\n/*!40101 SET").is_err()
    );
}

#[test]
fn test_validate_backup_engine_format_mysql_mongodb() {
    assert!(
        validate_backup_engine_format("mysql", b"-- MySQL dump 10.13\nCREATE DATABASE foo;")
            .is_ok()
    );
    assert!(validate_backup_engine_format("mysql", b"REDIS0009\xfa").is_err());
    assert!(validate_backup_engine_format("mysql", b"PGDMP\x01").is_err());
    assert!(validate_backup_engine_format("mysql", b"-- PostgreSQL database dump\n").is_err());
    assert!(validate_backup_engine_format("mongodb", b"\x16\x00\x00\x00\x02name\x00").is_ok());
    assert!(validate_backup_engine_format("mongodb", b"REDIS0009").is_err());
    assert!(validate_backup_engine_format("mongodb", b"-- PostgreSQL dump").is_err());
}

#[tokio::test]
async fn test_prepare_sftp_key_mode_0600() {
    use std::os::unix::fs::PermissionsExt;
    // `prepare_sftp_key` treats any text with a `BEGIN ` marker as a key file.
    let dummy_key = "-----BEGIN TEST KEY-----\ndummy\n-----END TEST KEY-----";
    let key_file = Platform::prepare_sftp_key(dummy_key)
        .await
        .unwrap()
        .unwrap();
    let meta = std::fs::metadata(key_file.path()).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}
