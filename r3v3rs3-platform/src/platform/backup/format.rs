//! The check that a dump belongs to the engine of its database.

use super::*;

const SQL_PREFIXES: &[&str] = &[
    "--", "/*", "SET ", "CREATE ", "INSERT ", "DROP ", "ALTER ", "USE ", "\\",
];

pub fn validate_backup_engine_format(engine: &str, bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.is_empty() {
        bail!("backup dump is empty");
    }
    match engine {
        "redis" => validate_redis_dump(bytes),
        "postgres" => validate_postgres_dump(bytes),
        "mysql" | "mariadb" => validate_mysql_dump(engine, bytes),
        "mongodb" => validate_mongodb_dump(bytes),
        _ => Ok(()),
    }
}

fn validate_redis_dump(bytes: &[u8]) -> anyhow::Result<()> {
    if !bytes.starts_with(b"REDIS") {
        bail!("invalid backup format for redis: missing REDIS magic header");
    }
    Ok(())
}

fn validate_postgres_dump(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.starts_with(b"REDIS") {
        bail!("cannot restore redis dump into postgres database");
    }
    if bytes.starts_with(b"PGDMP") {
        return Ok(());
    }
    validate_sql_dump("postgres", bytes)
}

fn validate_mysql_dump(engine: &str, bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.starts_with(b"REDIS") {
        bail!("cannot restore redis dump into {engine} database");
    }
    if bytes.starts_with(b"PGDMP") {
        bail!("cannot restore postgres custom dump into {engine} database");
    }
    validate_sql_dump(engine, bytes)
}

fn validate_mongodb_dump(bytes: &[u8]) -> anyhow::Result<()> {
    if bytes.starts_with(b"REDIS") {
        bail!("cannot restore redis dump into mongodb database");
    }
    if bytes.starts_with(b"PGDMP") {
        bail!("cannot restore postgres custom dump into mongodb database");
    }
    if is_plain_sql(bytes) {
        bail!("cannot restore sql dump into mongodb database");
    }
    Ok(())
}

fn is_plain_sql(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(1024)];
    if sample.contains(&0) {
        return false;
    }
    match std::str::from_utf8(sample) {
        Ok(text) => {
            let trimmed = text.trim_start();
            SQL_PREFIXES
                .iter()
                .any(|prefix| trimmed.starts_with(prefix))
        }
        Err(_) => false,
    }
}

fn validate_sql_dump(engine: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let sample = &bytes[..bytes.len().min(1024)];
    if sample.contains(&0) {
        bail!("invalid {engine} backup format: binary content detected in SQL dump");
    }
    let text = std::str::from_utf8(sample)
        .map_err(|_| anyhow::anyhow!("invalid {engine} backup format: non-UTF-8 content"))?;
    if !is_plain_sql(bytes) {
        bail!("invalid {engine} backup format: unrecognized SQL dump header");
    }
    check_cross_sql_mismatch(engine, text)
}

fn check_cross_sql_mismatch(engine: &str, text: &str) -> anyhow::Result<()> {
    if engine == "postgres" && is_mysql_signature(text) {
        bail!("cannot restore MySQL/MariaDB dump into postgres database");
    }
    if (engine == "mysql" || engine == "mariadb") && is_postgres_signature(text) {
        bail!("cannot restore PostgreSQL dump into {engine} database");
    }
    Ok(())
}

fn is_mysql_signature(text: &str) -> bool {
    text.contains("MySQL dump")
        || text.contains("MariaDB dump")
        || text.contains("/*M!")
        || text.contains("/*!40101")
}

fn is_postgres_signature(text: &str) -> bool {
    text.contains("PostgreSQL database dump") || text.contains("pg_dump")
}
