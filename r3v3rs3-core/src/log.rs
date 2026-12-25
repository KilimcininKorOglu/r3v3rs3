use clap::ValueEnum;
use dashmap::DashMap;
use sqlx::{ConnectOptions, SqlitePool, sqlite::SqliteConnectOptions};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use time::OffsetDateTime;
use tokio::runtime::Handle;
use tracing::{
    Event,
    field::{Field, Visit},
};
use tracing::{Subscriber, span};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::layer;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[clap(rename_all = "snake_case")]
pub enum LogFormat {
    Text,
    Json,
}

pub fn create_layer<S>(
    log_dir: &Path,
    file: Option<PathBuf>,
    default_file: &str,
    log_level: LevelFilter,
    format: LogFormat,
) -> anyhow::Result<(
    Box<dyn Layer<S> + Send + Sync + 'static>,
    Option<WorkerGuard>,
)>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    let Some(level) = log_level.into_level() else {
        return Ok((layer::Identity::new().boxed(), None));
    };
    let Some(file) = file else {
        return Ok((stdout_layer(level, format), None));
    };
    let file = file.to_string_lossy();
    let file = shellexpand::tilde(&file);
    let (dir, prefix) = log_file_location(Path::new(file.as_ref()), default_file, log_dir);
    fs::create_dir_all(dir)?;
    let file_appender = tracing_appender::rolling::hourly(dir, prefix);
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let writer = non_blocking.with_max_level(level);
    let layer = if format == LogFormat::Json {
        fmt::layer().json().with_writer(writer).boxed()
    } else {
        fmt::layer().with_ansi(false).with_writer(writer).boxed()
    };
    Ok((layer, Some(guard)))
}

/// The directory and the file name prefix of the log file. A bare file name goes into the log
/// directory, and a path with a directory keeps that directory. A path without a name keeps the
/// default file name.
fn log_file_location<'a>(
    file: &'a Path,
    default_file: &'a str,
    log_dir: &'a Path,
) -> (&'a Path, &'a str) {
    let (dir, prefix) = match (
        file.parent(),
        file.file_name().and_then(|name| name.to_str()),
    ) {
        (Some(dir), Some(prefix)) => (dir, prefix),
        _ => (file, default_file),
    };
    if dir.as_os_str().is_empty() {
        (log_dir, prefix)
    } else {
        (dir, prefix)
    }
}

fn stdout_layer<S>(
    level: tracing::Level,
    format: LogFormat,
) -> Box<dyn Layer<S> + Send + Sync + 'static>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    let writer = std::io::stdout.with_max_level(level);
    if format == LogFormat::Json {
        fmt::layer().with_writer(writer).json().boxed()
    } else {
        fmt::layer().with_writer(writer).boxed()
    }
}

#[derive(Clone)]
pub struct DatabaseLayer {
    pool: SqlitePool,
    handle: Handle,
    span_map: Arc<DashMap<span::Id, ResourceSpan>>,
    level_filter: LevelFilter,
}

/// The fields of a span that every log row of its events carries.
struct ResourceSpan {
    resource_id: String,
    request_id: Option<String>,
}

const REQUEST_ID_FIELD: &str = "request_id";
const MAX_LOGGED_REQUEST_ID: usize = 128;

/// The request id as a log line shows it. A client can send any `X-Request-Id`, so a long value is
/// cut, and a character that could forge another field of the line becomes `_`.
pub fn logged_request_id(request_id: &str) -> String {
    request_id
        .chars()
        .take(MAX_LOGGED_REQUEST_ID)
        .map(|c| if is_id_character(c) { c } else { '_' })
        .collect()
}

fn is_id_character(c: char) -> bool {
    c.is_ascii_graphic() && !matches!(c, '=' | '"' | '\\')
}

/// Opens the log database and creates it when it does not exist.
pub async fn open_database(path: &Path) -> anyhow::Result<SqlitePool> {
    crate::private_fs::private_database(path)?;
    let opt = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .log_statements(log::LevelFilter::Trace);
    Ok(SqlitePool::connect_with(opt).await?)
}

impl DatabaseLayer {
    pub async fn new(path: &Path, level_filter: LevelFilter) -> anyhow::Result<Self> {
        let pool = open_database(path).await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS system_log
        (
            timestamp   INTEGER NOT NULL,
            level       TINYINT NOT NULL,
            resource_id STRING          ,
            message     STRING          ,
            fields      STRING              
        );",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS system_log_resource_timestamp_idx
            ON system_log (resource_id, timestamp);",
        )
        .execute(&pool)
        .await?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS system_log_timestamp_idx
            ON system_log (timestamp);",
        )
        .execute(&pool)
        .await?;

        Ok(Self {
            pool,
            handle: Handle::current(),
            span_map: Arc::new(DashMap::new()),
            level_filter,
        })
    }

    pub async fn cleanup(&self, retention: Duration) -> anyhow::Result<()> {
        let oldest = time::Duration::try_from(retention)
            .ok()
            .and_then(|retention| OffsetDateTime::now_utc().checked_sub(retention));
        // A retention that is longer than the calendar keeps every entry.
        let Some(timestamp) = oldest else {
            return Ok(());
        };
        sqlx::query("DELETE FROM system_log WHERE timestamp < ?")
            .bind(timestamp)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

static LAST_LOG_FAILURE_REPORT: AtomicU64 = AtomicU64::new(0);

fn should_report_failure(now: u64) -> bool {
    let last = LAST_LOG_FAILURE_REPORT.load(Ordering::Relaxed);
    now > last.saturating_add(5)
        && LAST_LOG_FAILURE_REPORT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

fn report_log_failure(err: &dyn std::fmt::Display) {
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs(),
        Err(_) => 0,
    };
    if should_report_failure(now) {
        tracing::error!(target: "r3v3rs3::system_log", "failed to write system log entry: {err:#}");
        eprintln!("r3v3rs3: failed to write system log entry: {err}");
    }
}

fn level_to_number(level: &tracing::Level) -> i32 {
    match *level {
        tracing::Level::ERROR => 1,
        tracing::Level::WARN => 2,
        tracing::Level::INFO => 3,
        tracing::Level::DEBUG => 4,
        tracing::Level::TRACE => 5,
    }
}

fn serialize_fields(values: &HashMap<String, String>) -> String {
    match serde_json::to_string(values) {
        Ok(json) => json,
        Err(err) => {
            report_log_failure(&err);
            "{}".to_string()
        }
    }
}

async fn insert_system_log(
    pool: &SqlitePool,
    timestamp: OffsetDateTime,
    level: i32,
    resource_id: String,
    message: String,
    fields: String,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO system_log (timestamp, level, resource_id, message, fields)
        VALUES (?, ?, ?, ?, ?)",
    )
    .bind(timestamp)
    .bind(level)
    .bind(resource_id)
    .bind(message)
    .bind(fields)
    .execute(pool)
    .await?;
    Ok(())
}

impl<S> Layer<S> for DatabaseLayer
where
    S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, _ctx: Context<'_, S>) {
        let mut visitor = KeyValueVisitor::default();
        attrs.record(&mut visitor);
        if let Some(resource_id) = visitor.values.remove("resource_id") {
            let request_id = visitor.values.remove(REQUEST_ID_FIELD);
            let span = ResourceSpan {
                resource_id,
                request_id,
            };
            self.span_map.insert(id.clone(), span);
        }
    }

    fn on_close(&self, id: span::Id, _ctx: Context<'_, S>) {
        self.span_map.remove(&id);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.level() > &self.level_filter {
            return;
        }
        if metadata.target().starts_with("r3v3rs3::access_log")
            || metadata.target().starts_with("r3v3rs3::system_log")
        {
            return;
        }

        if let Some(span) = ctx.lookup_current()
            && let Some(entry) = self.span_map.get(&span.id())
        {
            let resource_id = entry.resource_id.clone();
            let timestamp = OffsetDateTime::now_utc();
            let level = level_to_number(metadata.level());
            let mut visitor = KeyValueVisitor::default();
            event.record(&mut visitor);
            if let Some(request_id) = &entry.request_id {
                visitor
                    .values
                    .insert(REQUEST_ID_FIELD.to_string(), request_id.clone());
            }
            let message = visitor.values.remove("message").unwrap_or_default();
            let fields = serialize_fields(&visitor.values);

            let pool = self.pool.clone();
            self.handle.spawn(async move {
                if let Err(err) =
                    insert_system_log(&pool, timestamp, level, resource_id, message, fields).await
                {
                    report_log_failure(&err);
                }
            });
        }
    }
}

#[derive(Default)]
struct KeyValueVisitor {
    pub values: HashMap<String, String>,
}

impl Visit for KeyValueVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.values
            .insert(field.name().to_string(), format!("{:?}", value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.values
            .insert(field.name().to_string(), value.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::log_file_location;
    use std::path::Path;

    const LOG_DIR: &str = "/data/logs";

    fn location(file: &str) -> (String, String) {
        let (dir, prefix) = log_file_location(Path::new(file), "r3v3rs3.log", Path::new(LOG_DIR));
        (dir.display().to_string(), prefix.to_string())
    }

    #[test]
    fn a_path_with_a_directory_keeps_it() {
        assert_eq!(
            location("/var/log/r3v3rs3.log"),
            ("/var/log".into(), "r3v3rs3.log".into())
        );
        assert_eq!(location("./access.log"), (".".into(), "access.log".into()));
        assert_eq!(
            location("logs/access.log"),
            ("logs".into(), "access.log".into())
        );
    }

    #[test]
    fn a_bare_file_name_goes_into_the_log_directory() {
        assert_eq!(
            location("access.log"),
            (LOG_DIR.into(), "access.log".into())
        );
    }

    #[test]
    fn a_path_without_a_name_keeps_the_default_name() {
        assert_eq!(location("/"), ("/".into(), "r3v3rs3.log".into()));
    }

    #[tokio::test]
    async fn database_layer_evicts_span_on_close() {
        use r3v3rs3_api::id::ShortId;
        use tracing_subscriber::layer::SubscriberExt;
        let temp_dir = std::env::temp_dir().join(format!("r3-log-test-{}", ShortId::new()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let layer = super::DatabaseLayer::new(&db_path, super::LevelFilter::INFO)
            .await
            .unwrap();

        let subscriber = tracing_subscriber::registry().with(layer.clone());
        tracing::subscriber::with_default(subscriber, || {
            assert!(layer.span_map.is_empty());
            {
                let span = tracing::info_span!("request", resource_id = "res-123");
                let _enter = span.enter();
                assert_eq!(layer.span_map.len(), 1);
            }
            assert!(layer.span_map.is_empty());
        });
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// The audit log names accounts and client addresses, so only its owner may read `log.db`,
    /// whatever the umask of the process is.
    #[tokio::test]
    async fn the_log_database_is_owner_only() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("r3-log-mode-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("log.db");
        let pool = super::open_database(&path).await?;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o600);
        Ok(())
    }

    /// The requirement: the log page of a proxy names the request of each entry, so the id that a
    /// client reports finds its entries.
    #[tokio::test]
    async fn an_entry_of_a_request_holds_its_request_id() -> anyhow::Result<()> {
        use tracing_subscriber::layer::SubscriberExt;
        let dir = std::env::temp_dir().join(format!("r3-log-id-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir)?;
        let layer =
            super::DatabaseLayer::new(&dir.join("log.db"), super::LevelFilter::INFO).await?;
        let subscriber = tracing_subscriber::registry().with(layer.clone());
        // A second subscriber keeps the callsite on while other tests run without one.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("http", resource_id = "prx", request_id = "req-42");
            span.in_scope(|| tracing::info!(attempt = 2, "retrying the request"));
        });

        let mut entries: Vec<(String, String)> = Vec::new();
        for _ in 0..100 {
            entries = sqlx::query_as("SELECT message, fields FROM system_log")
                .fetch_all(&layer.pool)
                .await?;
            if !entries.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "retrying the request");
        let fields: std::collections::HashMap<String, String> =
            serde_json::from_str(&entries[0].1)?;
        assert_eq!(fields.get("request_id").map(String::as_str), Some("req-42"));
        assert_eq!(fields.get("attempt").map(String::as_str), Some("2"));
        layer.pool.close().await;
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn system_log_indices_exist() {
        use r3v3rs3_api::id::ShortId;
        let temp_dir = std::env::temp_dir().join(format!("r3-log-idx-{}", ShortId::new()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let layer = super::DatabaseLayer::new(&db_path, super::LevelFilter::INFO)
            .await
            .unwrap();

        let indices: Vec<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'system_log';",
        )
        .fetch_all(&layer.pool)
        .await
        .unwrap();
        let names: Vec<String> = indices.into_iter().map(|(n,)| n).collect();
        assert!(names.contains(&"system_log_resource_timestamp_idx".to_string()));
        assert!(names.contains(&"system_log_timestamp_idx".to_string()));
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// The retention is a setting. One that is longer than the calendar keeps every entry, and the
    /// cleanup must not end with a panic, because it then never runs again.
    #[tokio::test]
    async fn a_retention_longer_than_the_calendar_keeps_every_entry() -> anyhow::Result<()> {
        use std::time::Duration;
        let dir = std::env::temp_dir().join(format!("r3-log-keep-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir)?;
        let layer = super::DatabaseLayer::new(&dir.join("log.db"), super::LevelFilter::OFF).await?;
        let written = time::OffsetDateTime::now_utc() - Duration::from_secs(3600);
        let text = String::new;
        super::insert_system_log(&layer.pool, written, 3, text(), text(), text()).await?;

        let kept = tokio::spawn({
            let layer = layer.clone();
            async move { layer.cleanup(Duration::MAX).await }
        });
        assert!(matches!(kept.await, Ok(Ok(()))), "the cleanup failed");
        assert_eq!(count_logs(&layer).await?, 1);
        layer.cleanup(Duration::from_secs(60)).await?;
        assert_eq!(count_logs(&layer).await?, 0);
        layer.pool.close().await;
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    async fn count_logs(layer: &super::DatabaseLayer) -> anyhow::Result<i64> {
        let (count,) = sqlx::query_as("SELECT COUNT(*) FROM system_log")
            .fetch_one(&layer.pool)
            .await?;
        Ok(count)
    }

    #[test]
    fn should_report_failure_rate_limiting() {
        use super::should_report_failure;
        assert!(should_report_failure(100));
        assert!(!should_report_failure(102));
        assert!(should_report_failure(106));
    }

    #[test]
    fn serialize_fields_encodes_json() {
        use super::serialize_fields;
        use std::collections::HashMap;
        let mut map = HashMap::new();
        map.insert("key".to_string(), "val".to_string());
        let json = serialize_fields(&map);
        assert!(json.contains("\"key\":\"val\""));
    }
}
