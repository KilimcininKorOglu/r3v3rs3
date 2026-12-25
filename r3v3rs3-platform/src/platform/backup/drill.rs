//! The analysis of the content of a dump, without a database.

use super::*;

fn strip_create_table_prefix<'a>(lower: &str, line: &'a str) -> Option<&'a str> {
    for prefix in [
        "create table if not exists ",
        "create table ",
        "create or replace table ",
    ] {
        if let Some(rem) = lower.strip_prefix(prefix) {
            return Some(&line[line.len() - rem.len()..]);
        }
    }
    None
}

const IDENT_TRIM_CHARS: &[char] = &['"', '`', '[', ']', '\'', ';', '(', ')'];

/// Extracts clean table name from an SQL CREATE TABLE statement line.
pub(super) fn extract_sql_table_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rem = strip_create_table_prefix(&lower, trimmed)?;
    let raw = rem.split_whitespace().next()?;
    let name_part = raw.split('.').next_back()?;
    let clean = name_part.trim_matches(IDENT_TRIM_CHARS);
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

fn check_sql_statement_kind(lower: &str) -> (bool, bool) {
    if lower.starts_with("insert into ") || lower.starts_with("copy ") {
        (true, true)
    } else if lower.starts_with("create index ")
        || lower.starts_with("create unique index ")
        || lower.starts_with("alter table ")
        || lower.starts_with("create view ")
    {
        (false, true)
    } else {
        (false, false)
    }
}

#[derive(Default)]
struct SqlDumpScan {
    tables: Vec<String>,
    table_count: u32,
    has_data: bool,
    schema_objects_count: u32,
    /// The dump is a `pg_dumpall` cluster dump, which ends with its own trailer after the
    /// trailers of its databases.
    cluster: bool,
    /// The last line that is not blank, a bare `--` or the `\unrestrict` line that pg_dump 17
    /// writes after its trailer.
    last_line: String,
}

/// Records the last meaningful line of a dump, the line that holds the trailer of a complete
/// dump.
fn track_sql_trailer(trimmed: &str, scan: &mut SqlDumpScan) {
    if trimmed == "--" || trimmed.starts_with("\\unrestrict ") {
        return;
    }
    if trimmed == "-- PostgreSQL database cluster dump" {
        scan.cluster = true;
    }
    scan.last_line.clear();
    scan.last_line.push_str(trimmed);
}

fn process_sql_line(line: &str, scan: &mut SqlDumpScan) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    track_sql_trailer(trimmed, scan);
    if let Some(table) = extract_sql_table_name(trimmed) {
        scan.table_count += 1;
        scan.schema_objects_count += 1;
        if scan.tables.len() < 15 && !scan.tables.contains(&table) {
            scan.tables.push(table);
        }
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    let (is_data, is_obj) = check_sql_statement_kind(&lower);
    if is_data {
        scan.has_data = true;
    }
    if is_obj {
        scan.schema_objects_count += 1;
    }
}

/// A dump verifies only when it ran to its end: its last meaningful line is the trailer that
/// the dump tool of the engine writes last (pg_dumpall, pg_dump, mysqldump and mariadb-dump),
/// or the line that the backup writes for a server without user databases. A dump cut short by
/// a failed or killed run has no trailer.
fn is_sql_integrity_valid(engine: &str, scan: &SqlDumpScan) -> bool {
    let last = scan.last_line.as_str();
    match engine {
        "postgres" if scan.cluster => last == "-- PostgreSQL database cluster dump complete",
        "postgres" => last == "-- PostgreSQL database dump complete",
        "mysql" | "mariadb" => {
            last.starts_with("-- Dump completed")
                || last == "-- MySQL dump: no user databases"
                || last == "-- MariaDB dump: no user databases"
        }
        "sqlite" => last == "COMMIT;",
        _ => false,
    }
}

/// Analyzes an SQL text dump (Postgres, MySQL, MariaDB, SQLite) for schema structure, objects and data.
#[cfg(test)]
fn analyze_sql_dump(plain: &[u8], engine: &str) -> BackupDrillDetails {
    let text = String::from_utf8_lossy(plain);
    let mut scan = SqlDumpScan::default();

    for line in text.lines() {
        process_sql_line(line, &mut scan);
    }

    let integrity_check_passed = is_sql_integrity_valid(engine, &scan);

    let summary = format!(
        "verified {} uncompressed bytes, {} tables found, {} schema objects, data: {}",
        plain.len(),
        scan.table_count,
        scan.schema_objects_count,
        if scan.has_data { "present" } else { "none" }
    );

    BackupDrillDetails {
        drill_mode: format!("{engine}_schema_drill"),
        table_count: scan.table_count,
        tables_sample: scan.tables,
        has_data: scan.has_data,
        integrity_check_passed,
        schema_objects_count: scan.schema_objects_count,
        drill_duration_ms: 0,
        summary,
    }
}

/// Analyzes a Redis RDB binary dump file for magic bytes, version, and structure.
#[cfg(test)]
fn analyze_redis_rdb(plain: &[u8]) -> BackupDrillDetails {
    let valid_magic = plain.starts_with(b"REDIS");
    let version = if plain.len() >= 9 {
        String::from_utf8_lossy(&plain[5..9]).to_string()
    } else {
        "unknown".to_string()
    };
    let has_eof = plain.len() >= 9 && plain[plain.len().saturating_sub(10)..].contains(&0xFF);
    let integrity_check_passed = valid_magic && plain.len() >= 9;
    let summary = format!(
        "valid Redis RDB v{}, size: {} bytes, eof marker: {}",
        version,
        plain.len(),
        if has_eof { "present" } else { "clean" }
    );

    BackupDrillDetails {
        drill_mode: "redis_rdb_drill".to_string(),
        table_count: if plain.len() > 9 { 1 } else { 0 },
        tables_sample: if plain.len() > 9 {
            vec!["keyspace_0".to_string()]
        } else {
            Vec::new()
        },
        has_data: plain.len() > 9,
        integrity_check_passed,
        schema_objects_count: if plain.len() > 9 { 1 } else { 0 },
        drill_duration_ms: 0,
        summary,
    }
}

/// Analyzes an SQLite 3 binary database file header.
#[cfg(test)]
fn analyze_sqlite_file(plain: &[u8]) -> BackupDrillDetails {
    let valid_magic = plain.starts_with(b"SQLite format 3\0");
    let page_size = if plain.len() >= 18 {
        u16::from_be_bytes([plain[16], plain[17]])
    } else {
        0
    };
    let is_valid_page = page_size == 1 || (page_size >= 512 && page_size.is_power_of_two());
    let integrity_check_passed = valid_magic && (is_valid_page || plain.len() >= 100);
    let summary = format!(
        "valid SQLite 3 database file, size: {} bytes, page size: {}",
        plain.len(),
        if page_size == 1 {
            65536
        } else {
            page_size as u32
        }
    );

    BackupDrillDetails {
        drill_mode: "sqlite_file_drill".to_string(),
        table_count: 1,
        tables_sample: vec!["main".to_string()],
        has_data: plain.len() > 100,
        integrity_check_passed,
        schema_objects_count: 1,
        drill_duration_ms: 0,
        summary,
    }
}

/// Simulates a dry-run restore drill to verify schema, table objects, and data integrity.
#[cfg(test)]
pub(super) fn simulate_restore_drill(
    engine: &str,
    plain: &[u8],
    started_at: std::time::Instant,
) -> BackupDrillDetails {
    let mut details = if plain.starts_with(b"REDIS") || engine == "redis" {
        analyze_redis_rdb(plain)
    } else if plain.starts_with(b"SQLite format 3\0") {
        analyze_sqlite_file(plain)
    } else {
        analyze_sql_dump(plain, engine)
    };
    details.drill_duration_ms = started_at.elapsed().as_millis().max(1) as u64;
    details
}

/// Identifies the format and engine signature of uncompressed dump bytes.
#[cfg(test)]
pub(super) fn detect_dump_format(engine: &str, plain: &[u8]) -> String {
    if plain.is_empty() {
        return "empty".to_string();
    }
    if plain.starts_with(b"REDIS") {
        return "redis_rdb".to_string();
    }
    if plain.starts_with(b"SQLite format 3\0") {
        return "sqlite3".to_string();
    }
    if plain.windows(10).any(|w| w == b"PostgreSQL") || plain.windows(7).any(|w| w == b"pg_dump") {
        return "postgres_dump".to_string();
    }
    if plain.windows(5).any(|w| w == b"MySQL") || plain.windows(7).any(|w| w == b"mariadb") {
        return "mysql_dump".to_string();
    }
    format!("{engine}_dump")
}

/// Calculates the SHA-256 hex checksum of a file without buffering it in memory.
pub(super) async fn compute_file_sha256(path: &std::path::Path) -> anyhow::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

async fn read_stream_header<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    target: &mut [u8],
) -> anyhow::Result<usize> {
    let mut total = 0;
    while total < target.len() {
        let n = reader.read(&mut target[total..]).await?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn detect_drill_format(header: &[u8], engine: &str) -> &'static str {
    if header.starts_with(b"REDIS") || engine == "redis" {
        "redis"
    } else if header.starts_with(b"SQLite format 3\0") {
        "sqlite"
    } else if header.starts_with(&MONGO_ARCHIVE_MAGIC) {
        "mongodb"
    } else {
        "sql"
    }
}

/// The CRC-64/Jones checksum that Redis appends to an RDB file: reflected polynomial
/// `0x95ac9329ac4bc9b5`, initial value 0, no final xor.
fn crc64_jones_update(mut crc: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        crc ^= u64::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0x95ac_9329_ac4b_c9b5 & mask);
        }
    }
    crc
}

#[cfg(test)]
pub(super) fn crc64_jones(bytes: &[u8]) -> u64 {
    crc64_jones_update(0, bytes)
}

fn build_redis_drill_details(
    version: String,
    total_bytes: u64,
    complete: bool,
) -> BackupDrillDetails {
    let integrity_check_passed = complete;
    let summary = format!(
        "Redis RDB v{}, size: {} bytes, eof marker and checksum: {}",
        version,
        total_bytes,
        if complete {
            "valid"
        } else {
            "missing or wrong"
        }
    );
    let sample = if total_bytes > 9 {
        vec!["keyspace_0".to_string()]
    } else {
        Vec::new()
    };
    let count = if total_bytes > 9 { 1 } else { 0 };

    BackupDrillDetails {
        drill_mode: "redis_rdb_drill".to_string(),
        table_count: count,
        tables_sample: sample,
        has_data: total_bytes > 9,
        integrity_check_passed,
        schema_objects_count: count,
        drill_duration_ms: 0,
        summary,
    }
}

async fn stream_analyze_redis<R: tokio::io::AsyncRead + Unpin>(
    header: &[u8],
    mut stream: R,
) -> anyhow::Result<(BackupDrillDetails, u64)> {
    let valid_magic = header.starts_with(b"REDIS");
    let version = if header.len() >= 9 {
        String::from_utf8_lossy(&header[5..9]).to_string()
    } else {
        "unknown".to_string()
    };
    let mut rdb = RdbTrailer::default();
    rdb.feed(header);
    let mut buf = vec![0u8; 65536];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        rdb.feed(&buf[..n]);
    }
    let complete = valid_magic && rdb.is_complete();
    let drill = build_redis_drill_details(version, rdb.total, complete);
    Ok((drill, rdb.total))
}

/// The end of an RDB file as it streams by. Redis ends a complete file with the EOF opcode
/// `0xFF` and the little-endian CRC-64/Jones of every byte before the checksum, or eight zero
/// bytes when `rdbchecksum` is off.
#[derive(Default)]
struct RdbTrailer {
    crc: u64,
    /// The last byte that went into the checksum.
    last: Option<u8>,
    /// The last eight bytes, the checksum of a complete file.
    tail: Vec<u8>,
    total: u64,
}

impl RdbTrailer {
    fn feed(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        self.tail.extend_from_slice(bytes);
        let Some(spill) = self.tail.len().checked_sub(8).filter(|n| *n > 0) else {
            return;
        };
        let body: Vec<u8> = self.tail.drain(..spill).collect();
        self.crc = crc64_jones_update(self.crc, &body);
        self.last = body.last().copied();
    }

    fn is_complete(&self) -> bool {
        let Ok(checksum) = <[u8; 8]>::try_from(self.tail.as_slice()) else {
            return false;
        };
        self.last == Some(0xFF) && (checksum == self.crc.to_le_bytes() || checksum == [0; 8])
    }
}

/// The magic of a `mongodump --archive` file.
const MONGO_ARCHIVE_MAGIC: [u8; 4] = [0x6d, 0xe2, 0x99, 0x81];

/// A `mongodump --archive` file ends with the terminator `ff ff ff ff` after its last
/// collection (read from mongodump 100.x output); an archive cut short has none.
async fn stream_analyze_mongo<R: tokio::io::AsyncRead + Unpin>(
    header: &[u8],
    mut stream: R,
) -> anyhow::Result<(BackupDrillDetails, u64)> {
    let mut total = header.len() as u64;
    let mut tail = header[header.len().saturating_sub(4)..].to_vec();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        tail.extend_from_slice(&buf[..n]);
        let spill = tail.len().saturating_sub(4);
        tail.drain(..spill);
    }
    let complete = total >= 8 && tail == [0xff; 4];
    let summary = format!(
        "MongoDB archive, size: {total} bytes, terminator: {}",
        if complete { "present" } else { "missing" }
    );
    let drill = BackupDrillDetails {
        drill_mode: "mongodb_archive_drill".to_string(),
        table_count: 0,
        tables_sample: Vec::new(),
        has_data: total > 8,
        integrity_check_passed: complete,
        schema_objects_count: 0,
        drill_duration_ms: 0,
        summary,
    };
    Ok((drill, total))
}

async fn stream_analyze_sqlite<R: tokio::io::AsyncRead + Unpin>(
    header: &[u8],
    mut stream: R,
) -> anyhow::Result<(BackupDrillDetails, u64)> {
    let valid_magic = header.starts_with(b"SQLite format 3\0");
    let page_size = if header.len() >= 18 {
        u16::from_be_bytes([header[16], header[17]])
    } else {
        0
    };
    let is_valid_page = page_size == 1 || (page_size >= 512 && page_size.is_power_of_two());

    let mut total_bytes = header.len() as u64;
    let mut buf = vec![0u8; 65536];
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total_bytes += n as u64;
    }

    let integrity_check_passed = valid_magic && (is_valid_page || total_bytes >= 100);
    let summary = format!(
        "valid SQLite 3 database file, size: {} bytes, page size: {}",
        total_bytes,
        if page_size == 1 {
            65536
        } else {
            page_size as u32
        }
    );

    Ok((
        BackupDrillDetails {
            drill_mode: "sqlite_file_drill".to_string(),
            table_count: 1,
            tables_sample: vec!["main".to_string()],
            has_data: total_bytes > 100,
            integrity_check_passed,
            schema_objects_count: 1,
            drill_duration_ms: 0,
            summary,
        },
        total_bytes,
    ))
}

async fn stream_analyze_sql<R: tokio::io::AsyncRead + Unpin>(
    engine: &str,
    header: &[u8],
    stream: R,
) -> anyhow::Result<(BackupDrillDetails, u64)> {
    let chained = tokio::io::AsyncReadExt::chain(header, stream);
    let mut reader = tokio::io::BufReader::new(chained);
    let mut line_bytes = Vec::new();
    let mut scan = SqlDumpScan::default();
    let mut total_bytes = 0u64;

    loop {
        line_bytes.clear();
        let n = reader.read_until(b'\n', &mut line_bytes).await?;
        if n == 0 {
            break;
        }
        total_bytes += n as u64;
        let line = String::from_utf8_lossy(&line_bytes);
        process_sql_line(&line, &mut scan);
        if line_bytes.capacity() > 1_000_000 {
            line_bytes = Vec::new();
        }
    }

    let integrity_check_passed = is_sql_integrity_valid(engine, &scan);

    let summary = format!(
        "verified {} uncompressed bytes, {} tables found, {} schema objects, data: {}",
        total_bytes,
        scan.table_count,
        scan.schema_objects_count,
        if scan.has_data { "present" } else { "none" }
    );

    Ok((
        BackupDrillDetails {
            drill_mode: format!("{engine}_schema_drill"),
            table_count: scan.table_count,
            tables_sample: scan.tables,
            has_data: scan.has_data,
            integrity_check_passed,
            schema_objects_count: scan.schema_objects_count,
            drill_duration_ms: 0,
            summary,
        },
        total_bytes,
    ))
}

pub(super) async fn stream_verify_drill(
    engine: &str,
    dump_path: &std::path::Path,
    started_at: std::time::Instant,
) -> anyhow::Result<(BackupDrillDetails, u64)> {
    let file = tokio::fs::File::open(dump_path).await?;
    let buf_reader = tokio::io::BufReader::new(file);
    let decoder = async_compression::tokio::bufread::GzipDecoder::new(buf_reader);
    let mut stream = tokio::io::BufReader::new(decoder);

    let mut header_buf = [0u8; 128];
    let header_len = read_stream_header(&mut stream, &mut header_buf).await?;
    let header = &header_buf[..header_len];

    let format = detect_drill_format(header, engine);
    let (mut drill, uncompressed_size) = match format {
        "redis" => stream_analyze_redis(header, stream).await?,
        "sqlite" => stream_analyze_sqlite(header, stream).await?,
        "mongodb" => stream_analyze_mongo(header, stream).await?,
        _ => stream_analyze_sql(engine, header, stream).await?,
    };
    drill.drill_duration_ms = started_at.elapsed().as_millis().max(1) as u64;
    Ok((drill, uncompressed_size))
}

pub(super) fn is_gzipped(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}
