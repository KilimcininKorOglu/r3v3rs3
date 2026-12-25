//! The audit log of the admin API. A single server keeps it in the log database. A cluster keeps it
//! in the cluster store, so every node reads the entries of every node.

use crate::clock::unix_ms;
use crate::log::open_database;
use crate::write_queue::{FLUSH_TIMEOUT, WriteQueue};
use anyhow::Context;
use r3v3rs3_api::audit::{
    AuditAction, AuditEntry, AuditQuery, DEFAULT_QUERY_LIMIT, MAX_QUERY_LIMIT, MAX_SUMMARY_LENGTH,
};
use sqlx::{Row, SqlitePool};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell};
use tracing::{error, warn};

/// One day in milliseconds.
pub const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The days of a query without `since`. The cluster store also reads at most these days before
/// `until`, because it lists the keys of each day separately.
pub const MAX_QUERY_DAYS: u64 = 31;

/// The longest username of an entry in bytes. A failed sign-in keeps the typed username.
const MAX_USERNAME_LENGTH: usize = 128;

/// The entries that can wait for a slow store.
const MAX_WAITING_ENTRIES: usize = 4096;

/// The entries to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFilter {
    /// The earliest time in Unix milliseconds.
    pub since: u64,
    /// The latest time in Unix milliseconds.
    pub until: u64,
    pub username: Option<String>,
    pub resource_id: Option<String>,
    pub action: Option<AuditAction>,
    pub search: Option<String>,
    pub limit: usize,
}

impl AuditFilter {
    /// The filter of an admin API query at `now` in Unix milliseconds.
    pub fn new(query: &AuditQuery, now: u64) -> Self {
        let until = query.until.unwrap_or(now);
        let since = until.saturating_sub(MAX_QUERY_DAYS * DAY_MS);
        let limit = query
            .limit
            .unwrap_or(DEFAULT_QUERY_LIMIT)
            .min(MAX_QUERY_LIMIT);
        Self {
            since: query.since.unwrap_or(since),
            until,
            username: query.username.clone(),
            resource_id: query.resource_id.clone(),
            action: query.action,
            search: query
                .search
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            limit: limit as usize,
        }
    }

    pub fn matches(&self, entry: &AuditEntry) -> bool {
        (self.since..=self.until).contains(&entry.time)
            && self.matches_username(&entry.username)
            && self.matches_resource(entry.resource_id.as_deref())
            && self.matches_action(entry.action)
            && self.matches_search(entry)
    }

    fn matches_username(&self, username: &str) -> bool {
        self.username.as_deref().is_none_or(|u| u == username)
    }

    fn matches_resource(&self, resource_id: Option<&str>) -> bool {
        self.resource_id
            .as_deref()
            .is_none_or(|id| resource_id == Some(id))
    }

    fn matches_action(&self, action: AuditAction) -> bool {
        self.action.is_none_or(|a| a == action)
    }

    fn matches_search(&self, entry: &AuditEntry) -> bool {
        let Some(ref search) = self.search else {
            return true;
        };
        let needle = search.to_ascii_lowercase();
        entry.username.to_ascii_lowercase().contains(&needle)
            || entry.summary.to_ascii_lowercase().contains(&needle)
            || entry
                .resource_id
                .as_ref()
                .is_some_and(|r| r.to_ascii_lowercase().contains(&needle))
    }
}

#[async_trait::async_trait]
pub trait AuditStore: Send + Sync {
    async fn append(&self, entry: &AuditEntry) -> anyhow::Result<()>;

    /// The entries that the filter matches, newest first.
    async fn query(&self, filter: &AuditFilter) -> anyhow::Result<Vec<AuditEntry>>;

    /// Deletes the entries before the time in Unix milliseconds.
    async fn remove_before(&self, time: u64) -> anyhow::Result<()>;
}

/// An audit log that a worker process keeps in memory. The master owns the real audit log.
#[derive(Default)]
pub struct MemoryAuditStore {
    entries: Mutex<Vec<AuditEntry>>,
}

impl MemoryAuditStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl AuditStore for MemoryAuditStore {
    async fn append(&self, entry: &AuditEntry) -> anyhow::Result<()> {
        self.entries.lock().await.push(entry.clone());
        Ok(())
    }

    async fn query(&self, filter: &AuditFilter) -> anyhow::Result<Vec<AuditEntry>> {
        let entries = self.entries.lock().await;
        Ok(entries
            .iter()
            .filter(|entry| filter.matches(entry))
            .take(filter.limit)
            .cloned()
            .collect())
    }

    async fn remove_before(&self, time: u64) -> anyhow::Result<()> {
        self.entries.lock().await.retain(|entry| entry.time >= time);
        Ok(())
    }
}

/// An action to record. The audit log adds the account, the time and the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub action: AuditAction,
    pub resource_id: Option<String>,
    pub summary: String,
}

impl AuditRecord {
    pub fn new(action: AuditAction) -> Self {
        Self {
            action,
            resource_id: None,
            summary: String::new(),
        }
    }

    pub fn id(mut self, id: impl ToString) -> Self {
        self.resource_id = Some(id.to_string());
        self
    }

    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = summary.into();
        self
    }

    /// The entry of the action, which `username` did now.
    pub fn into_entry(self, username: &str, client: Option<IpAddr>, node: String) -> AuditEntry {
        AuditEntry {
            time: unix_ms(),
            username: truncate(username, MAX_USERNAME_LENGTH),
            client,
            action: self.action,
            resource_id: self.resource_id,
            summary: truncate(&self.summary, MAX_SUMMARY_LENGTH),
            node,
        }
    }
}

/// The audit log of a server.
pub struct AuditLog {
    store: Arc<dyn AuditStore>,
    /// The entries that wait for the store.
    queue: WriteQueue<AuditEntry>,
    /// The name of the cluster node. Empty without a cluster.
    node: String,
}

impl AuditLog {
    /// Starts the writer of the log, so the caller needs a Tokio runtime.
    pub fn new(store: Arc<dyn AuditStore>, node: String) -> Self {
        let writer = store.clone();
        let queue = WriteQueue::start(MAX_WAITING_ENTRIES, move |entries| {
            append_all(writer.clone(), entries)
        });
        Self { store, queue, node }
    }

    /// Writes an entry in the background, so a slow store does not delay the server. A failed
    /// write is logged, and the recorded change stays.
    pub fn record(&self, username: &str, client: Option<IpAddr>, record: AuditRecord) {
        let entry = record.into_entry(username, client, self.node.clone());
        let (action, resource_id) = (entry.action, entry.resource_id.clone());
        if !self.queue.push(entry) {
            error!(
                ?action,
                ?resource_id,
                "the audit entry is lost: too many entries wait for the audit log"
            );
        }
    }

    /// Waits until the entries recorded so far are in the store, for a stop of the server.
    pub async fn flush(&self) {
        if !self.queue.flush(FLUSH_TIMEOUT).await {
            error!("the server stopped before it wrote every audit entry");
        }
    }

    /// The entries that the filter matches, newest first.
    pub async fn query(&self, filter: &AuditFilter) -> anyhow::Result<Vec<AuditEntry>> {
        self.store.query(filter).await
    }

    pub async fn remove_before(&self, time: u64) -> anyhow::Result<()> {
        self.store.remove_before(time).await
    }
}

async fn append_all(store: Arc<dyn AuditStore>, entries: Vec<AuditEntry>) {
    for entry in entries {
        if let Err(err) = store.append(&entry).await {
            error!(action = ?entry.action, "failed to record the audit entry: {err:#}");
        }
    }
}

/// The longest start of `text` with at most `max` bytes that ends on a character boundary.
fn truncate(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The audit log in the `audit_log` table of the log database.
pub struct SqliteAuditStore {
    path: PathBuf,
    pool: OnceCell<SqlitePool>,
}

impl SqliteAuditStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            pool: OnceCell::new(),
        }
    }

    /// Connects at the first use, so a server without an audited change creates no database.
    async fn pool(&self) -> anyhow::Result<&SqlitePool> {
        self.pool.get_or_try_init(|| connect(&self.path)).await
    }

    /// Closes the connections, so the caller can move the database file.
    pub async fn close(self) {
        if let Some(pool) = self.pool.into_inner() {
            pool.close().await;
        }
    }
}

async fn connect(path: &Path) -> anyhow::Result<SqlitePool> {
    let pool = open_database(path).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS audit_log
        (
            time     INTEGER NOT NULL,
            username TEXT    NOT NULL,
            entry    TEXT    NOT NULL
        );",
    )
    .execute(&pool)
    .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS audit_log_time ON audit_log (time)")
        .execute(&pool)
        .await?;
    rename_old_actions(&pool).await?;
    Ok(pool)
}

/// Moves the entries that older releases wrote under a renamed action to its current name, so
/// the log reads them and the action filter finds them. An entry with a current name is not
/// touched, so a second run changes nothing.
async fn rename_old_actions(pool: &SqlitePool) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    for (old, new) in r3v3rs3_api::audit::RENAMED_ACTIONS {
        sqlx::query(
            "UPDATE audit_log SET entry = json_set(entry, '$.action', ?1)
            WHERE json_extract(entry, '$.action') = ?2",
        )
        .bind(new)
        .bind(old)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("cannot rename the audit action {old} to {new}"))?;
    }
    tx.commit().await?;
    Ok(())
}

/// SQLite stores signed 64-bit integers. A larger value is the largest integer.
fn sql_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn parse_audit_row(row: &sqlx::sqlite::SqliteRow) -> Option<AuditEntry> {
    let json: &str = match row.try_get(0) {
        Ok(s) => s,
        Err(err) => {
            warn!("failed to read audit log column: {err:#}");
            return None;
        }
    };
    match serde_json::from_str::<AuditEntry>(json) {
        Ok(entry) => Some(entry),
        Err(err) => {
            warn!("skipping unreadable audit log row: {err:#}");
            None
        }
    }
}

#[async_trait::async_trait]
impl AuditStore for SqliteAuditStore {
    async fn append(&self, entry: &AuditEntry) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO audit_log (time, username, entry) VALUES (?, ?, ?)")
            .bind(sql_int(entry.time))
            .bind(&entry.username)
            .bind(serde_json::to_string(entry)?)
            .execute(self.pool().await?)
            .await?;
        Ok(())
    }

    async fn query(&self, filter: &AuditFilter) -> anyhow::Result<Vec<AuditEntry>> {
        let action_str = filter.action.and_then(|a| {
            serde_json::to_value(a)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
        });
        let search_pattern = filter.search.as_ref().map(|s| format!("%{s}%"));
        let rows = sqlx::query(
            "SELECT entry FROM audit_log
            WHERE time BETWEEN ?1 AND ?2 AND (?3 IS NULL OR username = ?3)
            AND (?5 IS NULL OR json_extract(entry, '$.resource_id') = ?5)
            AND (?6 IS NULL OR json_extract(entry, '$.action') = ?6)
            AND (?7 IS NULL OR username LIKE ?7 OR json_extract(entry, '$.resource_id') LIKE ?7 OR json_extract(entry, '$.summary') LIKE ?7)
            ORDER BY time DESC LIMIT ?4",
        )
        .bind(sql_int(filter.since))
        .bind(sql_int(filter.until))
        .bind(filter.username.as_deref())
        .bind(sql_int(filter.limit as u64))
        .bind(filter.resource_id.as_deref())
        .bind(action_str.as_deref())
        .bind(search_pattern.as_deref())
        .fetch_all(self.pool().await?)
        .await?;
        let entries = rows.iter().filter_map(parse_audit_row).collect();
        Ok(entries)
    }

    async fn remove_before(&self, time: u64) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM audit_log WHERE time < ?")
            .bind(sql_int(time))
            .execute(self.pool().await?)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(time: u64, username: &str) -> AuditEntry {
        AuditEntry {
            time,
            username: username.to_string(),
            client: None,
            action: AuditAction::CreateProxy,
            resource_id: None,
            summary: String::new(),
            node: String::new(),
        }
    }

    fn times(entries: Vec<AuditEntry>) -> Vec<u64> {
        entries.iter().map(|entry| entry.time).collect()
    }

    #[test]
    fn a_query_without_a_period_covers_31_days_and_at_most_500_entries() {
        let now = 100 * DAY_MS;
        let filter = AuditFilter::new(&AuditQuery::default(), now);
        assert_eq!(
            (filter.since, filter.until, filter.limit),
            (69 * DAY_MS, now, 100)
        );
        let query = AuditQuery {
            since: Some(5),
            limit: Some(10_000),
            ..Default::default()
        };
        let filter = AuditFilter::new(&query, now);
        assert_eq!((filter.since, filter.limit), (5, 500));
    }

    #[test]
    fn a_long_text_is_cut_at_a_character_boundary() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("aç", 2), "a");
        assert_eq!(truncate("açb", 3), "aç");
    }

    /// A store whose first append takes longer than the later ones.
    #[derive(Default)]
    struct SlowStart {
        slow: std::sync::atomic::AtomicBool,
        entries: MemoryAuditStore,
    }

    #[async_trait::async_trait]
    impl AuditStore for SlowStart {
        async fn append(&self, entry: &AuditEntry) -> anyhow::Result<()> {
            if !self.slow.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            self.entries.append(entry).await
        }

        async fn query(&self, filter: &AuditFilter) -> anyhow::Result<Vec<AuditEntry>> {
            self.entries.query(filter).await
        }

        async fn remove_before(&self, time: u64) -> anyhow::Result<()> {
            self.entries.remove_before(time).await
        }
    }

    /// The log shows what happened first, so a slow write must not move an entry behind the
    /// later ones.
    #[tokio::test]
    async fn the_entries_reach_the_store_in_their_order() -> anyhow::Result<()> {
        let log = AuditLog::new(Arc::new(SlowStart::default()), String::new());
        for id in ["a", "b", "c"] {
            log.record(
                "admin",
                None,
                AuditRecord::new(AuditAction::CreateProxy).id(id),
            );
        }
        log.flush().await;
        let ids: Vec<Option<String>> = log
            .query(&all_entries())
            .await?
            .into_iter()
            .map(|entry| entry.resource_id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"].map(|id| Some(id.to_string())));
        Ok(())
    }

    /// A store on its own database file, with three entries.
    async fn filled_store() -> anyhow::Result<(SqliteAuditStore, std::path::PathBuf)> {
        let name = format!(
            "r3v3rs3-audit-{}.db",
            hex::encode(rand::random::<[u8; 8]>())
        );
        let path = std::env::temp_dir().join(name);
        let store = SqliteAuditStore::new(path.clone());
        store.append(&entry(1_000, "admin")).await?;
        store.append(&entry(9_000, "editor")).await?;
        store.append(&entry(5_000, "admin")).await?;
        Ok((store, path))
    }

    fn all_entries() -> AuditFilter {
        AuditFilter {
            since: 0,
            until: u64::MAX,
            username: None,
            resource_id: None,
            action: None,
            search: None,
            limit: 10,
        }
    }

    #[tokio::test]
    async fn the_log_database_returns_the_newest_entry_first() -> anyhow::Result<()> {
        let (store, path) = filled_store().await?;
        assert_eq!(
            times(store.query(&all_entries()).await?),
            [9_000, 5_000, 1_000]
        );
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_log_database_filters_by_user_and_by_resource() -> anyhow::Result<()> {
        let (store, path) = filled_store().await?;
        let admin = AuditFilter {
            username: Some("admin".into()),
            limit: 1,
            ..all_entries()
        };
        assert_eq!(times(store.query(&admin).await?), [5_000]);

        let web = AuditEntry {
            resource_id: Some("web".into()),
            ..entry(7_000, "editor")
        };
        store.append(&web).await?;
        let resource = AuditFilter {
            resource_id: Some("web".into()),
            ..all_entries()
        };
        assert_eq!(times(store.query(&resource).await?), [7_000]);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_log_database_filters_by_action_and_search() -> anyhow::Result<()> {
        let (store, path) = filled_store().await?;
        let mut custom = entry(8_000, "operator");
        custom.action = AuditAction::DeployApp;
        custom.summary = "special deployment summary".into();
        store.append(&custom).await?;

        let by_action = AuditFilter {
            action: Some(AuditAction::DeployApp),
            ..all_entries()
        };
        assert_eq!(times(store.query(&by_action).await?), [8_000]);

        let by_search = AuditFilter {
            search: Some("special deployment".into()),
            ..all_entries()
        };
        assert_eq!(times(store.query(&by_search).await?), [8_000]);

        std::fs::remove_file(path)?;
        Ok(())
    }

    /// Writes rows the way a release before the rename did: raw JSON with the old action names.
    async fn seed_old_rows(path: &Path) -> anyhow::Result<()> {
        let pool = open_database(path).await?;
        sqlx::query("CREATE TABLE audit_log (time INTEGER NOT NULL, username TEXT NOT NULL, entry TEXT NOT NULL)")
            .execute(&pool)
            .await?;
        let rows = [
            (
                1_000,
                r#"{"time":1000,"username":"admin","action":"add_proxy","summary":"web"}"#,
            ),
            (
                2_000,
                r#"{"time":2000,"username":"admin","action":"backup_database","summary":"nightly"}"#,
            ),
            (
                3_000,
                r#"{"time":3000,"username":"admin","action":"deploy_app","summary":"kept"}"#,
            ),
        ];
        for (time, json) in rows {
            sqlx::query("INSERT INTO audit_log (time, username, entry) VALUES (?, 'admin', ?)")
                .bind(time)
                .bind(json)
                .execute(&pool)
                .await?;
        }
        pool.close().await;
        Ok(())
    }

    fn summaries(entries: &[AuditEntry]) -> Vec<(u64, AuditAction, &str)> {
        entries
            .iter()
            .map(|e| (e.time, e.action, e.summary.as_str()))
            .collect()
    }

    /// Source: the decision to name audit actions after their API operations and to move the
    /// entries of older releases. No entry may be lost, and the filter must find old entries
    /// under the new name.
    #[tokio::test]
    async fn entries_of_older_releases_move_to_the_new_action_names() -> anyhow::Result<()> {
        let path = std::env::temp_dir().join(format!(
            "r3v3rs3-audit-old-{}.db",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        seed_old_rows(&path).await?;
        let expected = [
            (3_000, AuditAction::DeployApp, "kept"),
            (2_000, AuditAction::CreateDatabaseBackup, "nightly"),
            (1_000, AuditAction::CreateProxy, "web"),
        ];
        for _ in 0..2 {
            let store = SqliteAuditStore::new(path.clone());
            let entries = store.query(&all_entries()).await?;
            assert_eq!(summaries(&entries), expected);
            let by_new_name = AuditFilter {
                action: Some(AuditAction::CreateDatabaseBackup),
                ..all_entries()
            };
            assert_eq!(times(store.query(&by_new_name).await?), [2_000]);
            store.pool().await?.close().await;
        }
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_log_database_keeps_the_entries_until_the_retention() -> anyhow::Result<()> {
        let (store, path) = filled_store().await?;
        store.remove_before(5_000).await?;
        assert_eq!(times(store.query(&all_entries()).await?), [9_000, 5_000]);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn the_log_database_skips_unreadable_rows() -> anyhow::Result<()> {
        let (store, path) = filled_store().await?;
        sqlx::query("INSERT INTO audit_log (time, username, entry) VALUES (?, ?, ?)")
            .bind(6_000)
            .bind("admin")
            .bind("{\"action\":\"unknown_future_action\"}")
            .execute(store.pool().await?)
            .await?;
        assert_eq!(
            times(store.query(&all_entries()).await?),
            [9_000, 5_000, 1_000]
        );
        std::fs::remove_file(path)?;
        Ok(())
    }
}
