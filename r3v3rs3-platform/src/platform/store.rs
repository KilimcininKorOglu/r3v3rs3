//! The SQLite database of the deployment platform: the targets, the apps, their environment
//! variables and their deployments. The schema is created at the first connection, and every query
//! binds its values.

use anyhow::{Context as _, anyhow, ensure};
use r3v3rs3_api::container::{AppName, ResourceLimits};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppEntry, AppHook, AppSpec, DeploymentEntry, DeploymentStatus, DeploymentTrigger,
    ImageUpdateStatus, LOCAL_TARGET, TargetEntry, TargetKind,
};
use serde_derive::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteRow, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::path::Path;

/// The OAuth clients of the MCP endpoint.
pub const SCHEMA_CLIENTS: &str = "CREATE TABLE IF NOT EXISTS mcp_clients (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    redirect_uris TEXT NOT NULL,
    created_at    INTEGER NOT NULL
)";

/// The OAuth tokens of the MCP endpoint.
pub const SCHEMA_TOKENS: &str = "CREATE TABLE IF NOT EXISTS mcp_tokens (
    id                 TEXT PRIMARY KEY,
    access_token       TEXT NOT NULL UNIQUE,
    refresh_token      TEXT NOT NULL UNIQUE,
    client_id          TEXT NOT NULL,
    username           TEXT NOT NULL,
    scope              TEXT NOT NULL,
    expires_at         INTEGER NOT NULL,
    refresh_expires_at INTEGER NOT NULL,
    created_at         INTEGER NOT NULL
)";

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS targets (
        id               TEXT PRIMARY KEY,
        name             TEXT NOT NULL UNIQUE,
        kind             TEXT NOT NULL,
        token_hash       TEXT,
        cert_fingerprint TEXT,
        last_seen_at     INTEGER,
        created_at       INTEGER NOT NULL,
        drained          INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE TABLE IF NOT EXISTS apps (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL UNIQUE,
        target_id  TEXT NOT NULL REFERENCES targets (id),
        spec       TEXT NOT NULL,
        proxy_id   TEXT,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS apps_host_port_idx ON apps (json_extract(spec, '$.host_port')) WHERE json_extract(spec, '$.host_port') IS NOT NULL",
    "CREATE TABLE IF NOT EXISTS app_env (
        app_id TEXT    NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
        key    TEXT    NOT NULL,
        value  BLOB    NOT NULL,
        secret INTEGER NOT NULL,
        PRIMARY KEY (app_id, key)
    )",
    "CREATE TABLE IF NOT EXISTS deployments (
        id           TEXT PRIMARY KEY,
        app_id       TEXT    NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
        status       TEXT    NOT NULL,
        trigger      TEXT    NOT NULL,
        commit_sha   TEXT,
        image_digest TEXT,
        spec         TEXT    NOT NULL,
        env          BLOB    NOT NULL,
        username     TEXT    NOT NULL,
        message      TEXT,
        started_at   INTEGER NOT NULL,
        finished_at  INTEGER
    )",
    "CREATE INDEX IF NOT EXISTS deployments_app ON deployments (app_id, started_at)",
    "CREATE TABLE IF NOT EXISTS app_secrets (
        app_id TEXT NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
        name   TEXT NOT NULL,
        value  BLOB NOT NULL,
        PRIMARY KEY (app_id, name)
    )",
    "CREATE TABLE IF NOT EXISTS git_connections (
        id            TEXT PRIMARY KEY,
        name          TEXT NOT NULL UNIQUE,
        provider      TEXT NOT NULL,
        url           TEXT NOT NULL,
        client_id     TEXT NOT NULL,
        client_secret BLOB NOT NULL,
        status        TEXT NOT NULL,
        account       TEXT,
        access_token  BLOB,
        refresh_token BLOB,
        expires_at    INTEGER,
        redirect_uri  TEXT,
        created_at    INTEGER NOT NULL,
        updated_at    INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS github_apps (
        connection_id   TEXT PRIMARY KEY REFERENCES git_connections (id) ON DELETE CASCADE,
        html_url        TEXT    NOT NULL,
        private_key     BLOB    NOT NULL,
        installation_id INTEGER
    )",
    "CREATE TABLE IF NOT EXISTS platform_settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS app_hooks (
        app_id        TEXT PRIMARY KEY REFERENCES apps (id) ON DELETE CASCADE,
        connection_id TEXT    NOT NULL,
        repository    TEXT    NOT NULL,
        remote_id     TEXT,
        error         TEXT,
        failure       TEXT,
        updated_at    INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS app_metrics (
        app_id  TEXT NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
        ts      INTEGER NOT NULL,
        running INTEGER NOT NULL,
        health  TEXT    NOT NULL,
        cpu     REAL    NOT NULL,
        memory  INTEGER NOT NULL,
        rx_bytes INTEGER NOT NULL,
        tx_bytes INTEGER NOT NULL,
        requests INTEGER NOT NULL,
        PRIMARY KEY (app_id, ts)
    )",
    "CREATE INDEX IF NOT EXISTS app_metrics_app ON app_metrics (app_id, ts)",
    "CREATE TABLE IF NOT EXISTS app_updates (
        app_id           TEXT PRIMARY KEY REFERENCES apps (id) ON DELETE CASCADE,
        update_available INTEGER NOT NULL,
        current_tag      TEXT,
        latest_tag       TEXT,
        current_digest   TEXT,
        latest_digest    TEXT,
        checked_at       INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS app_scheduled_commands (
        id          TEXT PRIMARY KEY,
        app_id      TEXT NOT NULL REFERENCES apps (id) ON DELETE CASCADE,
        name        TEXT NOT NULL,
        schedule    TEXT NOT NULL,
        command     TEXT NOT NULL,
        enabled     INTEGER NOT NULL,
        last_run_at INTEGER,
        last_status TEXT,
        last_output TEXT,
        created_at  INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS app_scheduled_commands_app ON app_scheduled_commands (app_id)",
    "CREATE TABLE IF NOT EXISTS registries (
        id         TEXT PRIMARY KEY,
        server     TEXT NOT NULL UNIQUE,
        username   TEXT NOT NULL,
        secret     BLOB NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS prune_policy (
        id                      TEXT PRIMARY KEY,
        enabled                 INTEGER NOT NULL,
        interval                TEXT NOT NULL,
        disk_pressure_threshold INTEGER,
        prune_images            INTEGER NOT NULL,
        prune_volumes           INTEGER NOT NULL,
        prune_build_cache       INTEGER NOT NULL,
        prune_containers        INTEGER NOT NULL,
        prune_logs              INTEGER NOT NULL DEFAULT 1,
        log_vacuum_threshold_mb INTEGER,
        container_log_max_size  TEXT,
        container_log_max_file  TEXT,
        build_cache_keep_storage_mb INTEGER,
        kept_builds_count           INTEGER,
        dangling_layers_only        INTEGER NOT NULL DEFAULT 1,
        last_pruned_at          INTEGER,
        last_pressure_pruned_at INTEGER,
        last_reclaimed_bytes    INTEGER
    )",
    "CREATE TABLE IF NOT EXISTS env_groups (
        id          TEXT PRIMARY KEY,
        name        TEXT NOT NULL UNIQUE,
        description TEXT,
        created_at  INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS env_group_vars (
        group_id TEXT    NOT NULL REFERENCES env_groups (id) ON DELETE CASCADE,
        key      TEXT    NOT NULL,
        value    BLOB    NOT NULL,
        secret   INTEGER NOT NULL,
        PRIMARY KEY (group_id, key)
    )",
    "CREATE TABLE IF NOT EXISTS projects (
        id          TEXT PRIMARY KEY,
        name        TEXT NOT NULL UNIQUE,
        description TEXT,
        created_at  INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS project_environments (
        id          TEXT PRIMARY KEY,
        project_id  TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name        TEXT NOT NULL,
        description TEXT,
        created_at  INTEGER NOT NULL,
        updated_at  INTEGER NOT NULL,
        UNIQUE (project_id, name)
    )",
    "CREATE TABLE IF NOT EXISTS project_env_vars (
        environment_id TEXT NOT NULL REFERENCES project_environments (id) ON DELETE CASCADE,
        key            TEXT NOT NULL,
        value          BLOB NOT NULL,
        secret         INTEGER NOT NULL,
        PRIMARY KEY (environment_id, key)
    )",
    "CREATE TABLE IF NOT EXISTS outbound_webhooks (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL,
        url        TEXT NOT NULL,
        secret     BLOB,
        enabled    INTEGER NOT NULL,
        events     TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS node_alert_rules (
        id                            TEXT PRIMARY KEY,
        enabled                       INTEGER NOT NULL,
        min_free_disk_percent         INTEGER,
        bandwidth_spike_bytes_per_sec INTEGER,
        max_fd_ratio_percent          INTEGER,
        max_time_wait_sockets         INTEGER
    )",
    SCHEMA_CLIENTS,
    SCHEMA_TOKENS,
];

mod commands;
mod connections;
mod env_groups;
mod hooks;
mod metrics;
mod node_alerts;
mod projects;
mod prune;
mod registries;
mod webhooks;
pub use connections::{PUBLIC_URL, StoredConnection, StoredGithubApp, StoredTokens};
pub use env_groups::StoredEnvGroup;
pub use hooks::StoredHook;
pub use metrics::AppMetricRow;
pub use projects::{StoredProject, StoredProjectEnvironment};
pub use webhooks::StoredWebhook;

/// The secret of an app that holds its Git token.
pub const GIT_TOKEN: &str = "git_token";

/// The secret of an app that verifies the signatures of its webhook requests.
pub const WEBHOOK_SECRET: &str = "webhook_secret";

/// The query of the app entries, followed by `$rest`. A literal, because sqlx takes only a
/// static query.
macro_rules! select_apps {
    ($rest:literal) => {
        concat!(
            "SELECT id, name, target_id, spec, stopped, created_at, apps.updated_at AS updated_at,
                EXISTS (SELECT 1 FROM app_secrets s WHERE s.app_id = apps.id
                    AND s.name = 'git_token') AS git_token_set,
                EXISTS (SELECT 1 FROM app_secrets s WHERE s.app_id = apps.id
                    AND s.name = 'webhook_secret') AS webhook_secret_set,
                h.connection_id AS hook_connection, h.repository AS hook_repository,
                h.remote_id AS hook_remote_id, h.error AS hook_error, h.failure AS hook_failure,
                h.updated_at AS hook_updated_at,
                u.update_available AS update_available, u.current_tag AS update_current_tag,
                u.latest_tag AS update_latest_tag, u.current_digest AS update_current_digest,
                u.latest_digest AS update_latest_digest, u.checked_at AS update_checked_at
            FROM apps LEFT JOIN app_hooks h ON h.app_id = apps.id
            LEFT JOIN app_updates u ON u.app_id = apps.id ",
            $rest
        )
    };
}

/// One stored environment variable. The value is sealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEnv {
    pub key: String,
    pub sealed: Vec<u8>,
    pub secret: bool,
}

/// A deployment at its start. The spec and the sealed environment are the snapshot that the
/// deployment and a later rollback run.
pub struct NewDeployment<'a> {
    pub id: ShortId,
    pub app: ShortId,
    pub status: DeploymentStatus,
    pub trigger: DeploymentTrigger,
    pub username: &'a str,
    pub spec: &'a AppSpec,
    pub env: &'a [StoredEnv],
    pub image_digest: Option<&'a str>,
    pub commit_sha: Option<&'a str>,
    pub message: Option<&'a str>,
    /// The branch of the saved app, when the deployment runs another branch or a tag.
    pub app_branch: Option<&'a str>,
    pub started_at: u64,
}

impl<'a> NewDeployment<'a> {
    pub fn new(
        app: &AppEntry,
        trigger: DeploymentTrigger,
        username: &'a str,
        spec: &'a AppSpec,
        env: &'a [StoredEnv],
    ) -> anyhow::Result<Self> {
        Ok(Self {
            id: super::new_id()?,
            app: app.id,
            status: DeploymentStatus::Queued,
            trigger,
            username,
            spec,
            env,
            image_digest: None,
            commit_sha: None,
            message: None,
            app_branch: None,
            started_at: crate::clock::unix_ms(),
        })
    }

    pub fn with_app_branch(mut self, branch: Option<&'a str>) -> Self {
        self.app_branch = branch;
        self
    }

    pub fn with_source_info(mut self, digest: Option<&'a str>, commit: Option<&'a str>) -> Self {
        self.image_digest = digest;
        self.commit_sha = commit;
        self
    }

    pub fn pending(mut self, reason: &'a str) -> Self {
        self.status = DeploymentStatus::PendingApproval;
        self.message = Some(reason);
        self
    }
}

/// The failure message of a deployment that a stopped server left unfinished.
pub const UNFINISHED_MESSAGE: &str = "the server stopped during the deployment";

/// A deployment that a restart of the server failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfinishedDeployment {
    pub id: ShortId,
    pub app: ShortId,
    pub app_name: AppName,
    pub trigger: DeploymentTrigger,
}

/// A deployment whose container serves its app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningDeployment {
    pub id: ShortId,
    pub app: ShortId,
    /// The target of the app, which runs the container.
    pub target: ShortId,
    pub app_name: AppName,
    /// The spec that started the containers, with the proxy settings of the app as they were
    /// last saved ([`AppSpec::apply_live_fields`]).
    pub spec: AppSpec,
    /// Whether an account stopped the app, whose containers then do not run.
    pub stopped: bool,
}

/// The running deployment of an app as the database holds it, to compare it with the saved app.
pub struct RunningSnapshot {
    spec: String,
    env: Vec<u8>,
    app_branch: Option<String>,
    /// Whether the deployment is a rollback.
    pub rollback: bool,
}

impl RunningSnapshot {
    /// The spec and the sealed environment of the containers. A branch or tag that only this
    /// deployment ran is replaced by the branch that the app had. `None` when a part is not
    /// readable.
    pub fn content(&self) -> Option<(AppSpec, Vec<StoredEnv>)> {
        let mut spec: AppSpec = serde_json::from_str(&self.spec).ok()?;
        let env = serde_json::from_slice(&self.env).ok()?;
        if let Some(branch) = &self.app_branch {
            spec.set_source_branch(branch.parse().ok()?);
        }
        Some((spec, env))
    }
}

/// The outcome of a write that a unique app name or host port can refuse.
#[derive(Debug, PartialEq, Eq)]
pub enum Write {
    Done,
    NotFound,
    NameTaken,
    HostPortTaken,
}

pub struct PlatformStore {
    pool: SqlitePool,
    /// `open` made the pool, so `close` closes it.
    owns_pool: bool,
}

/// A column that a release added to a table of an older database.
struct AddedColumn {
    table: &'static str,
    column: &'static str,
    alter: &'static str,
}

const fn added(table: &'static str, column: &'static str, alter: &'static str) -> AddedColumn {
    AddedColumn {
        table,
        column,
        alter,
    }
}

/// Every column added after the first release of its table, in release order.
const ADDED_COLUMNS: &[AddedColumn] = &[
    added(
        "targets",
        "drained",
        "ALTER TABLE targets ADD COLUMN drained INTEGER NOT NULL DEFAULT 0",
    ),
    added(
        "targets",
        "region",
        "ALTER TABLE targets ADD COLUMN region TEXT",
    ),
    added(
        "prune_policy",
        "disk_pressure_threshold",
        "ALTER TABLE prune_policy ADD COLUMN disk_pressure_threshold INTEGER",
    ),
    added(
        "prune_policy",
        "last_pressure_pruned_at",
        "ALTER TABLE prune_policy ADD COLUMN last_pressure_pruned_at INTEGER",
    ),
    added(
        "prune_policy",
        "prune_logs",
        "ALTER TABLE prune_policy ADD COLUMN prune_logs INTEGER NOT NULL DEFAULT 1",
    ),
    added(
        "prune_policy",
        "log_vacuum_threshold_mb",
        "ALTER TABLE prune_policy ADD COLUMN log_vacuum_threshold_mb INTEGER",
    ),
    added(
        "prune_policy",
        "container_log_max_size",
        "ALTER TABLE prune_policy ADD COLUMN container_log_max_size TEXT",
    ),
    added(
        "prune_policy",
        "container_log_max_file",
        "ALTER TABLE prune_policy ADD COLUMN container_log_max_file TEXT",
    ),
    added(
        "prune_policy",
        "build_cache_keep_storage_mb",
        "ALTER TABLE prune_policy ADD COLUMN build_cache_keep_storage_mb INTEGER",
    ),
    added(
        "prune_policy",
        "kept_builds_count",
        "ALTER TABLE prune_policy ADD COLUMN kept_builds_count INTEGER",
    ),
    added(
        "prune_policy",
        "dangling_layers_only",
        "ALTER TABLE prune_policy ADD COLUMN dangling_layers_only INTEGER NOT NULL DEFAULT 1",
    ),
    added(
        "node_alert_rules",
        "max_fd_ratio_percent",
        "ALTER TABLE node_alert_rules ADD COLUMN max_fd_ratio_percent INTEGER",
    ),
    added(
        "node_alert_rules",
        "max_time_wait_sockets",
        "ALTER TABLE node_alert_rules ADD COLUMN max_time_wait_sockets INTEGER",
    ),
    added(
        "apps",
        "stopped",
        "ALTER TABLE apps ADD COLUMN stopped INTEGER NOT NULL DEFAULT 0",
    ),
    added(
        "deployments",
        "app_branch",
        "ALTER TABLE deployments ADD COLUMN app_branch TEXT",
    ),
];

/// Adds `column` when its table lacks it. Every other failure, such as a locked or full
/// database, stops the start instead of leaving a table without the column.
async fn add_column_if_missing(pool: &SqlitePool, column: &AddedColumn) -> anyhow::Result<()> {
    let present = sqlx::query("SELECT 1 FROM pragma_table_info(?) WHERE name = ?")
        .bind(column.table)
        .bind(column.column)
        .fetch_optional(pool)
        .await?
        .is_some();
    if !present {
        sqlx::query(column.alter)
            .execute(pool)
            .await
            .with_context(|| format!("failed to add {}.{}", column.table, column.column))?;
    }
    Ok(())
}

impl PlatformStore {
    pub async fn from_pool(pool: SqlitePool) -> anyhow::Result<Self> {
        for &statement in SCHEMA {
            sqlx::query(statement).execute(&pool).await?;
        }
        for column in ADDED_COLUMNS {
            add_column_if_missing(&pool, column).await?;
        }
        Ok(Self {
            pool,
            owns_pool: false,
        })
    }

    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        crate::private_fs::private_database(path)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePool::connect_with(options)
            .await
            .with_context(|| format!("failed to open {}", path.display()))?;
        Ok(Self {
            owns_pool: true,
            ..Self::from_pool(pool).await?
        })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Closes the pool that `open` made. A pool from `from_pool` belongs to its caller, who may
    /// still use it.
    pub async fn close(&self) {
        if self.owns_pool {
            self.pool.close().await;
        }
    }

    /// Adds the local target unless it exists.
    pub async fn ensure_local_target(&self, now: u64) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO targets (id, name, kind, created_at, drained) VALUES (?, ?, 'local', ?, 0)
            ON CONFLICT (id) DO NOTHING",
        )
        .bind(LOCAL_TARGET)
        .bind(LOCAL_TARGET)
        .bind(sql_int(now))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn targets(&self) -> anyhow::Result<Vec<TargetEntry>> {
        let rows = sqlx::query(
            "SELECT id, name, kind, last_seen_at, cert_fingerprint IS NOT NULL AS enrolled, drained, region
            FROM targets ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(target_of).collect()
    }

    /// Sets or clears the geographical region of a target.
    pub async fn set_target_region(
        &self,
        id: ShortId,
        region: Option<&str>,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query("UPDATE targets SET region = ? WHERE id = ?")
            .bind(region)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Adds an agent target that waits for its enrollment with the token of `token_hash`.
    pub async fn add_agent_target(
        &self,
        id: ShortId,
        (name, region): (&str, Option<&str>),
        token_hash: &str,
        now: u64,
    ) -> anyhow::Result<Write> {
        let result = sqlx::query(
            "INSERT INTO targets (id, name, kind, region, token_hash, created_at)
            VALUES (?, ?, 'agent', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(region)
        .bind(token_hash)
        .bind(sql_int(now))
        .execute(&self.pool)
        .await
        .map(|_| Write::Done);
        written_name(result, "targets.name")
    }

    /// Gives an agent target a new enrollment token. The certificate of the target stays valid
    /// until an agent enrolls with the new token.
    pub async fn set_target_token(&self, id: ShortId, token_hash: &str) -> anyhow::Result<bool> {
        let result =
            sqlx::query("UPDATE targets SET token_hash = ? WHERE id = ? AND kind = 'agent'")
                .bind(token_hash)
                .bind(id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() == 1)
    }

    /// The agent target whose enrollment token has `token_hash`.
    pub async fn target_by_token(&self, token_hash: &str) -> anyhow::Result<Option<ShortId>> {
        let row = sqlx::query("SELECT id FROM targets WHERE token_hash = ? AND kind = 'agent'")
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await?;
        row.map(|row| id_of(&row, "id")).transpose()
    }

    /// Stores the certificate of an enrolled agent and clears the token, so the token enrolls
    /// only once. Returns false when another enrollment used the token first.
    pub async fn enroll_target(
        &self,
        id: ShortId,
        token_hash: &str,
        fingerprint: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            "UPDATE targets SET cert_fingerprint = ?, token_hash = NULL
            WHERE id = ? AND token_hash = ?",
        )
        .bind(fingerprint)
        .bind(id.to_string())
        .bind(token_hash)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// The agent target of the client certificate with `fingerprint`.
    pub async fn target_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> anyhow::Result<Option<ShortId>> {
        let row =
            sqlx::query("SELECT id FROM targets WHERE cert_fingerprint = ? AND kind = 'agent'")
                .bind(fingerprint)
                .fetch_optional(&self.pool)
                .await?;
        row.map(|row| id_of(&row, "id")).transpose()
    }

    pub async fn target_seen(&self, id: ShortId, now: u64) -> anyhow::Result<()> {
        sqlx::query("UPDATE targets SET last_seen_at = ? WHERE id = ?")
            .bind(sql_int(now))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes an agent target. Returns false when no agent target has the id.
    pub async fn delete_target(&self, id: ShortId) -> anyhow::Result<bool> {
        let result = sqlx::query("DELETE FROM targets WHERE id = ? AND kind = 'agent'")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Sets the drained state of a target for maintenance.
    pub async fn set_target_drained(&self, id: ShortId, drained: bool) -> anyhow::Result<bool> {
        let result = sqlx::query("UPDATE targets SET drained = ? WHERE id = ?")
            .bind(if drained { 1 } else { 0 })
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Whether an app runs on the target: as its target, as one of its replica targets, or as a
    /// replica target of its running deployment, whose containers stay there until the next
    /// deployment of the app.
    pub async fn target_has_apps(&self, id: ShortId) -> anyhow::Result<bool> {
        let row = sqlx::query(
            "SELECT 1 FROM apps WHERE target_id = ?1
                OR EXISTS (SELECT 1 FROM json_each(apps.spec, '$.targets') WHERE value = ?1)
            UNION ALL
            SELECT 1 FROM deployments WHERE status = 'running'
                AND EXISTS (SELECT 1 FROM json_each(deployments.spec, '$.targets') WHERE value = ?1)
            LIMIT 1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    pub async fn has_target(&self, id: ShortId) -> anyhow::Result<bool> {
        let row = sqlx::query("SELECT 1 FROM targets WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.is_some())
    }

    pub async fn apps(&self) -> anyhow::Result<Vec<AppEntry>> {
        let rows = sqlx::query(select_apps!("ORDER BY name"))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(app_of).collect()
    }

    pub async fn app(&self, id: ShortId) -> anyhow::Result<Option<AppEntry>> {
        let row = sqlx::query(select_apps!("WHERE id = ?"))
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(app_of).transpose()
    }

    /// True if any registered app (excluding `excluding_app`) has configured `port` as its host port.
    pub async fn is_host_port_used(
        &self,
        port: u16,
        excluding_app: Option<ShortId>,
    ) -> anyhow::Result<bool> {
        let excluding_id = excluding_app.map(|id| id.to_string()).unwrap_or_default();
        let row = sqlx::query(
            "SELECT 1 FROM apps
             WHERE json_extract(spec, '$.host_port') = ?
               AND id != ?",
        )
        .bind(port as i64)
        .bind(excluding_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    /// The sealed value of a secret of an app.
    pub async fn secret(&self, app: ShortId, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let row = sqlx::query("SELECT value FROM app_secrets WHERE app_id = ? AND name = ?")
            .bind(app.to_string())
            .bind(name)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|row| row.try_get("value")).transpose()?)
    }

    pub async fn set_secret(&self, app: ShortId, name: &str, sealed: &[u8]) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO app_secrets (app_id, name, value) VALUES (?, ?, ?)
            ON CONFLICT (app_id, name) DO UPDATE SET value = excluded.value",
        )
        .bind(app.to_string())
        .bind(name)
        .bind(sealed)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The names of the secrets of an app that start with `prefix`, sorted.
    pub async fn secret_names(&self, app: ShortId, prefix: &str) -> anyhow::Result<Vec<String>> {
        let rows = sqlx::query(
            "SELECT name FROM app_secrets WHERE app_id = ? AND substr(name, 1, length(?)) = ?
            ORDER BY name",
        )
        .bind(app.to_string())
        .bind(prefix)
        .bind(prefix)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|row| Ok(row.try_get("name")?)).collect()
    }

    pub async fn delete_secret(&self, app: ShortId, name: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM app_secrets WHERE app_id = ? AND name = ?")
            .bind(app.to_string())
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn insert_app(&self, app: &AppEntry) -> anyhow::Result<Write> {
        let result = sqlx::query(
            "INSERT INTO apps (id, name, target_id, spec, created_at, updated_at)
            VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(app.id.to_string())
        .bind(app.name.as_str())
        .bind(app.target.to_string())
        .bind(serde_json::to_string(&app.spec)?)
        .bind(sql_int(app.created_at))
        .bind(sql_int(app.updated_at))
        .execute(&self.pool)
        .await;
        written(result.map(|_| Write::Done))
    }

    /// Replaces the name, the target and the spec of an app.
    pub async fn update_app(&self, app: &AppEntry) -> anyhow::Result<Write> {
        self.write_app(app, None).await
    }

    /// [`Self::update_app`] for a writer that read the app when its `updated_at` was `read_at`.
    /// It writes only while that still holds, and answers `NotFound` when another write came
    /// first, so a job never puts an old copy of the settings over a newer one.
    pub async fn update_app_unchanged(
        &self,
        app: &AppEntry,
        read_at: u64,
    ) -> anyhow::Result<Write> {
        self.write_app(app, Some(read_at)).await
    }

    async fn write_app(&self, app: &AppEntry, read_at: Option<u64>) -> anyhow::Result<Write> {
        let read_at = read_at.map(sql_int);
        let result = sqlx::query(
            "UPDATE apps SET name = ?, target_id = ?, spec = ?, updated_at = ?
            WHERE id = ? AND (? IS NULL OR updated_at = ?)",
        )
        .bind(app.name.as_str())
        .bind(app.target.to_string())
        .bind(serde_json::to_string(&app.spec)?)
        .bind(sql_int(app.updated_at))
        .bind(app.id.to_string())
        .bind(read_at)
        .bind(read_at)
        .execute(&self.pool)
        .await;
        written(result.map(|done| match done.rows_affected() {
            0 => Write::NotFound,
            _ => Write::Done,
        }))
    }

    /// Marks an app stopped or running. Returns false when the app does not exist.
    pub async fn set_app_stopped(&self, id: ShortId, stopped: bool) -> anyhow::Result<bool> {
        let done = sqlx::query("UPDATE apps SET stopped = ? WHERE id = ?")
            .bind(stopped)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes an app with its environment and its deployments. Returns false when the app does
    /// not exist.
    pub async fn delete_app(&self, id: ShortId) -> anyhow::Result<bool> {
        let done = sqlx::query("DELETE FROM apps WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn env(&self, app: ShortId) -> anyhow::Result<Vec<StoredEnv>> {
        let rows =
            sqlx::query("SELECT key, value, secret FROM app_env WHERE app_id = ? ORDER BY key")
                .bind(app.to_string())
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(env_of).collect()
    }

    /// The saved environment variables of every app, or of `only` that app.
    pub async fn saved_env(
        &self,
        only: Option<ShortId>,
    ) -> anyhow::Result<HashMap<ShortId, Vec<StoredEnv>>> {
        let rows = sqlx::query(
            "SELECT app_id, key, value, secret FROM app_env WHERE ?1 IS NULL OR app_id = ?1",
        )
        .bind(only.map(|id| id.to_string()))
        .fetch_all(&self.pool)
        .await?;
        let mut saved: HashMap<ShortId, Vec<StoredEnv>> = HashMap::new();
        for row in &rows {
            let app = id_of(row, "app_id")?;
            saved.entry(app).or_default().push(env_of(row)?);
        }
        Ok(saved)
    }

    /// Replaces every environment variable of an app in one transaction.
    pub async fn replace_env(&self, app: ShortId, env: &[StoredEnv]) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM app_env WHERE app_id = ?")
            .bind(app.to_string())
            .execute(&mut *tx)
            .await?;
        for var in env {
            sqlx::query("INSERT INTO app_env (app_id, key, value, secret) VALUES (?, ?, ?, ?)")
                .bind(app.to_string())
                .bind(&var.key)
                .bind(&var.sealed)
                .bind(var.secret)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The latest deployments of an app, the newest first.
    pub async fn deployments(
        &self,
        app: ShortId,
        limit: u32,
    ) -> anyhow::Result<Vec<DeploymentEntry>> {
        let rows = sqlx::query(
            "SELECT id, app_id, status, trigger, commit_sha, image_digest, username, message,
                started_at, finished_at
            FROM deployments WHERE app_id = ? ORDER BY started_at DESC, id LIMIT ?",
        )
        .bind(app.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(deployment_of).collect()
    }

    /// The latest deployments across all apps, the newest first.
    pub async fn recent_deployments(&self, limit: u32) -> anyhow::Result<Vec<DeploymentEntry>> {
        let rows = sqlx::query(
            "SELECT id, app_id, status, trigger, commit_sha, image_digest, username, message,
                started_at, finished_at
            FROM deployments ORDER BY started_at DESC, id LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(deployment_of).collect()
    }
}

impl PlatformStore {
    pub async fn insert_deployment(&self, deployment: &NewDeployment<'_>) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO deployments (id, app_id, status, trigger, image_digest, commit_sha, spec, env,
                username, message, app_branch, started_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(deployment.id.to_string())
        .bind(deployment.app.to_string())
        .bind(deployment.status.as_str())
        .bind(deployment.trigger.as_str())
        .bind(deployment.image_digest)
        .bind(deployment.commit_sha)
        .bind(serde_json::to_string(deployment.spec)?)
        .bind(serde_json::to_vec(deployment.env)?)
        .bind(deployment.username)
        .bind(deployment.message)
        .bind(deployment.app_branch)
        .bind(sql_int(deployment.started_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Moves a pending deployment to queued and clears its message if still pending approval.
    pub async fn approve_deployment(&self, id: ShortId, now: u64) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE deployments SET status = 'queued', message = NULL, started_at = ? WHERE id = ? AND status = 'pending_approval'",
        )
        .bind(sql_int(now))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Rejects a pending deployment with cancelled status if still pending approval.
    pub async fn reject_deployment(
        &self,
        id: ShortId,
        message: &str,
        now: u64,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE deployments SET status = 'cancelled', message = ?, finished_at = ? WHERE id = ? AND status = 'pending_approval'",
        )
        .bind(message)
        .bind(sql_int(now))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// The deployments waiting for manual approval or for their deploy window.
    pub async fn pending_deployments(&self) -> anyhow::Result<Vec<DeploymentEntry>> {
        let rows = sqlx::query(
            "SELECT id, app_id, status, trigger, commit_sha, image_digest, username, message,
                started_at, finished_at
            FROM deployments WHERE status = 'pending_approval' ORDER BY started_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(deployment_of).collect()
    }

    /// Sets the status of a deployment that has not finished.
    pub async fn set_status(&self, id: ShortId, status: DeploymentStatus) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE deployments SET status = ?
            WHERE id = ? AND status IN ('queued', 'pending_approval', 'building', 'deploying')",
        )
        .bind(status.as_str())
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_image_digest(&self, id: ShortId, digest: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE deployments SET image_digest = ? WHERE id = ?")
            .bind(digest)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Sets the message of a deployment that has not finished, such as a warning; a failure
    /// replaces it with its reason.
    pub async fn set_message(&self, id: ShortId, message: &str) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE deployments SET message = ?
            WHERE id = ? AND status IN ('queued', 'pending_approval', 'building', 'deploying')",
        )
        .bind(message)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_commit_sha(&self, id: ShortId, sha: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE deployments SET commit_sha = ? WHERE id = ?")
            .bind(sha)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Ends a deployment with `failed` or `cancelled` and the reason. Returns false and changes
    /// nothing when the deployment serves or ended already.
    pub async fn fail_deployment(
        &self,
        id: ShortId,
        status: DeploymentStatus,
        message: &str,
        now: u64,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE deployments SET status = ?, message = ?, finished_at = ?
            WHERE id = ? AND status IN ('queued', 'pending_approval', 'building', 'deploying')",
        )
        .bind(status.as_str())
        .bind(message)
        .bind(sql_int(now))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Marks a deployment `running` and ends its job at `now`.
    pub async fn finish_deployment(
        &self,
        app: ShortId,
        id: ShortId,
        now: u64,
    ) -> anyhow::Result<()> {
        let served = self.serve_deployment(app, id).await?;
        ensure!(served, "the deployment {id} ended already");
        self.end_deployment(id, now).await
    }

    /// Ends the job of a deployment at `now`, after the old containers of its app are gone.
    pub async fn end_deployment(&self, id: ShortId, now: u64) -> anyhow::Result<()> {
        sqlx::query("UPDATE deployments SET finished_at = ? WHERE id = ?")
            .bind(sql_int(now))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Marks a deployment `running` and the running deployment of the same app `superseded`, in
    /// one transaction. Its job goes on until `end_deployment`. A deployment that serves runs
    /// its containers, so a stopped app runs again. Returns false and changes nothing when the
    /// deployment ended already, such as by a cancellation.
    pub async fn serve_deployment(&self, app: ShortId, id: ShortId) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let served = sqlx::query(
            "UPDATE deployments SET status = 'running'
            WHERE id = ? AND status IN ('queued', 'pending_approval', 'building', 'deploying')",
        )
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if served.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("UPDATE apps SET stopped = 0 WHERE id = ?")
            .bind(app.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE deployments SET status = 'superseded'
            WHERE app_id = ? AND status = 'running' AND id <> ?",
        )
        .bind(app.to_string())
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Ends the deployments that a stopped server left unfinished, and returns them.
    pub async fn fail_unfinished(&self, now: u64) -> anyhow::Result<Vec<UnfinishedDeployment>> {
        // It reads before it writes, so it takes the write lock first. Otherwise it fails at once
        // when another connection writes, such as the old server process of an upgrade.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let rows = sqlx::query(
            "SELECT d.id, d.app_id, d.trigger, a.name FROM deployments d
                JOIN apps a ON a.id = d.app_id
            WHERE d.status IN ('queued', 'building', 'deploying')",
        )
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE deployments SET status = 'failed', finished_at = ?,
                message = ?
            WHERE status IN ('queued', 'building', 'deploying')",
        )
        .bind(sql_int(now))
        .bind(UNFINISHED_MESSAGE)
        .execute(&mut *tx)
        .await?;
        // A deployment that served already when the server stopped keeps serving; only the
        // cleanup of its old containers did not end.
        sqlx::query(
            "UPDATE deployments SET finished_at = ? WHERE status = 'running' AND finished_at IS NULL",
        )
        .bind(sql_int(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        rows.iter().map(unfinished_of).collect()
    }

    pub async fn deployment(&self, id: ShortId) -> anyhow::Result<Option<DeploymentEntry>> {
        let row = sqlx::query(
            "SELECT id, app_id, status, trigger, commit_sha, image_digest, username, message,
                started_at, finished_at
            FROM deployments WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(deployment_of).transpose()
    }

    /// The spec and the sealed environment that a deployment ran.
    pub async fn deployment_snapshot(
        &self,
        id: ShortId,
    ) -> anyhow::Result<Option<(AppSpec, Vec<StoredEnv>)>> {
        let row = sqlx::query("SELECT spec, env FROM deployments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.map(|row| {
            let spec = serde_json::from_str(row.try_get("spec")?)?;
            let env = serde_json::from_slice(row.try_get("env")?)?;
            Ok((spec, env))
        })
        .transpose()
    }

    /// The branch that the app had when a deployment ran another branch or a tag.
    pub async fn deployment_app_branch(&self, id: ShortId) -> anyhow::Result<Option<String>> {
        let row = sqlx::query("SELECT app_branch FROM deployments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        Ok(row
            .map(|row| row.try_get("app_branch"))
            .transpose()?
            .flatten())
    }

    /// Records the limits that the running containers of a deployment took.
    pub async fn set_deployment_limits(
        &self,
        id: ShortId,
        limits: &ResourceLimits,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "UPDATE deployments SET spec = json_set(spec, '$.limits', json(?)) WHERE id = ?",
        )
        .bind(serde_json::to_string(limits)?)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The running deployment of every app, or of `only` that app.
    pub async fn running_snapshots(
        &self,
        only: Option<ShortId>,
    ) -> anyhow::Result<HashMap<ShortId, RunningSnapshot>> {
        let rows = sqlx::query(
            "SELECT app_id, spec, env, app_branch, trigger FROM deployments
            WHERE status = 'running' AND (?1 IS NULL OR app_id = ?1) ORDER BY started_at",
        )
        .bind(only.map(|id| id.to_string()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let trigger: &str = row.try_get("trigger")?;
                let snapshot = RunningSnapshot {
                    spec: row.try_get("spec")?,
                    env: row.try_get("env")?,
                    app_branch: row.try_get("app_branch")?,
                    rollback: trigger == DeploymentTrigger::Rollback.as_str(),
                };
                Ok((id_of(row, "app_id")?, snapshot))
            })
            .collect()
    }

    /// The id of the running deployment of an app.
    pub async fn running_deployment(&self, app: ShortId) -> anyhow::Result<Option<ShortId>> {
        let row = sqlx::query(
            "SELECT id FROM deployments WHERE app_id = ? AND status = 'running'
            ORDER BY started_at DESC LIMIT 1",
        )
        .bind(app.to_string())
        .fetch_optional(&self.pool)
        .await?;
        row.map(|row| id_of(&row, "id")).transpose()
    }

    /// The replica targets in the spec of the running deployment of an app: `None` without a
    /// running deployment, and an empty list for one that runs only on the target of the app.
    pub async fn running_targets(&self, app: ShortId) -> anyhow::Result<Option<Vec<ShortId>>> {
        let row = sqlx::query(
            "SELECT json_extract(spec, '$.targets') AS targets FROM deployments
            WHERE app_id = ? AND status = 'running' ORDER BY started_at DESC LIMIT 1",
        )
        .bind(app.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let targets: Option<String> = row.try_get("targets")?;
        let targets = targets
            .map(|list| serde_json::from_str(&list))
            .transpose()?;
        Ok(Some(targets.unwrap_or_default()))
    }

    /// The running deployment of every app, with the app name.
    pub async fn running_deployments(&self) -> anyhow::Result<Vec<RunningDeployment>> {
        let rows = sqlx::query(
            "SELECT d.id, d.app_id, a.target_id, a.name, a.stopped, d.spec, a.spec AS saved_spec
            FROM deployments d JOIN apps a ON a.id = d.app_id
            WHERE d.status = 'running' ORDER BY a.name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(RunningDeployment {
                    id: id_of(row, "id")?,
                    app: id_of(row, "app_id")?,
                    target: id_of(row, "target_id")?,
                    app_name: row.try_get::<&str, _>("name")?.parse()?,
                    spec: running_spec(row)?,
                    stopped: row.try_get("stopped")?,
                })
            })
            .collect()
    }

    pub async fn set_image_update(
        &self,
        app_id: ShortId,
        status: &ImageUpdateStatus,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO app_updates (app_id, update_available, current_tag, latest_tag, current_digest, latest_digest, checked_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(app_id) DO UPDATE SET
                update_available = excluded.update_available,
                current_tag = excluded.current_tag,
                latest_tag = excluded.latest_tag,
                current_digest = excluded.current_digest,
                latest_digest = excluded.latest_digest,
                checked_at = excluded.checked_at",
        )
        .bind(app_id.to_string())
        .bind(status.update_available)
        .bind(&status.current_tag)
        .bind(&status.latest_tag)
        .bind(&status.current_digest)
        .bind(&status.latest_digest)
        .bind(sql_int(status.checked_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_image_update(&self, app_id: ShortId) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM app_updates WHERE app_id = ?")
            .bind(app_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// Maps a unique constraint failure on the app name to `NameTaken` or host port to `HostPortTaken`.
fn written(result: Result<Write, sqlx::Error>) -> anyhow::Result<Write> {
    match result {
        Err(sqlx::Error::Database(err)) if err.is_unique_violation() => {
            let msg = err.message();
            if msg.contains("apps_host_port_idx") {
                Ok(Write::HostPortTaken)
            } else if msg.contains("apps.name") {
                Ok(Write::NameTaken)
            } else {
                Err(sqlx::Error::Database(err).into())
            }
        }
        other => Ok(other?),
    }
}

/// Maps a unique constraint failure on the `column` of a name to `NameTaken`.
fn written_name(result: Result<Write, sqlx::Error>, column: &str) -> anyhow::Result<Write> {
    match result {
        Err(sqlx::Error::Database(err))
            if err.is_unique_violation() && err.message().contains(column) =>
        {
            Ok(Write::NameTaken)
        }
        other => Ok(other?),
    }
}

/// SQLite stores signed 64-bit integers. A larger value is the largest integer.
fn sql_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn id_of(row: &SqliteRow, column: &str) -> anyhow::Result<ShortId> {
    Ok(row.try_get::<&str, _>(column)?.parse()?)
}

fn time_of(row: &SqliteRow, column: &str) -> anyhow::Result<u64> {
    Ok(u64::try_from(row.try_get::<i64, _>(column)?)?)
}

fn optional_time_of(row: &SqliteRow, column: &str) -> anyhow::Result<Option<u64>> {
    let value = row.try_get::<Option<i64>, _>(column)?;
    Ok(value.map(u64::try_from).transpose()?)
}

fn target_of(row: &SqliteRow) -> anyhow::Result<TargetEntry> {
    let kind = match row.try_get::<&str, _>("kind")? {
        "local" => TargetKind::Local,
        "agent" => TargetKind::Agent,
        other => return Err(anyhow!("unknown target kind {other}")),
    };
    // The local target runs on the server itself, so it is enrolled and online.
    let local = kind == TargetKind::Local;
    let drained = row
        .try_get::<i64, _>("drained")
        .map(|v| v != 0)
        .unwrap_or(false);
    let region = row.try_get::<Option<String>, _>("region").ok().flatten();
    Ok(TargetEntry {
        id: id_of(row, "id")?,
        name: row.try_get("name")?,
        kind,
        last_seen_at: optional_time_of(row, "last_seen_at")?,
        enrolled: local || row.try_get::<bool, _>("enrolled")?,
        online: local,
        drained,
        version: None,
        latency_ms: None,
        jitter_ms: None,
        packet_loss_percent: None,
        quality: None,
        latency_samples: Vec::new(),
        region,
    })
}

fn env_of(row: &SqliteRow) -> anyhow::Result<StoredEnv> {
    Ok(StoredEnv {
        key: row.try_get("key")?,
        sealed: row.try_get("value")?,
        secret: row.try_get("secret")?,
    })
}

fn running_spec(row: &SqliteRow) -> anyhow::Result<AppSpec> {
    let mut spec: AppSpec = serde_json::from_str(row.try_get("spec")?)?;
    spec.apply_live_fields(&serde_json::from_str(row.try_get("saved_spec")?)?);
    Ok(spec)
}

fn unfinished_of(row: &SqliteRow) -> anyhow::Result<UnfinishedDeployment> {
    Ok(UnfinishedDeployment {
        id: id_of(row, "id")?,
        app: id_of(row, "app_id")?,
        app_name: row.try_get::<&str, _>("name")?.parse()?,
        trigger: parse_trigger(row.try_get("trigger")?)?,
    })
}

fn app_identity(row: &SqliteRow) -> anyhow::Result<(ShortId, AppName, ShortId)> {
    Ok((
        id_of(row, "id")?,
        row.try_get::<&str, _>("name")?.parse::<AppName>()?,
        id_of(row, "target_id")?,
    ))
}

fn app_of(row: &SqliteRow) -> anyhow::Result<AppEntry> {
    let (id, name, target) = app_identity(row)?;
    let spec: AppSpec = serde_json::from_str(row.try_get("spec")?)?;
    let (git_token_set, webhook_secret_set, hook) = app_extras(row)?;
    let update = app_update_of(row)?;
    Ok(AppEntry {
        id,
        name,
        target,
        spec,
        git_token_set,
        webhook_secret_set,
        hook,
        update,
        catalog_update: None,
        stopped: row.try_get("stopped")?,
        deploy_needed: false,
        running_rollback: false,
        created_at: time_of(row, "created_at")?,
        updated_at: time_of(row, "updated_at")?,
    })
}

fn app_update_of(row: &SqliteRow) -> anyhow::Result<Option<ImageUpdateStatus>> {
    let checked_at: Option<i64> = row.try_get("update_checked_at")?;
    let Some(checked_at) = checked_at else {
        return Ok(None);
    };
    let update_available: bool = row.try_get("update_available")?;
    let current_tag: Option<String> = row.try_get("update_current_tag")?;
    let latest_tag: Option<String> = row.try_get("update_latest_tag")?;
    let current_digest: Option<String> = row.try_get("update_current_digest")?;
    let latest_digest: Option<String> = row.try_get("update_latest_digest")?;
    let checked_at = u64::try_from(checked_at).unwrap_or(0);
    Ok(Some(ImageUpdateStatus {
        update_available,
        current_tag,
        latest_tag,
        current_digest,
        latest_digest,
        checked_at,
    }))
}

/// Whether the app has a Git token, whether it has a webhook secret, and its webhook at its Git
/// provider.
fn app_extras(row: &SqliteRow) -> anyhow::Result<(bool, bool, Option<AppHook>)> {
    Ok((
        row.try_get("git_token_set")?,
        row.try_get("webhook_secret_set")?,
        hooks::app_hook_of(row)?,
    ))
}

fn deployment_of(row: &SqliteRow) -> anyhow::Result<DeploymentEntry> {
    let (status, trigger) = deployment_state(row)?;
    let (started_at, finished_at) = deployment_times(row)?;
    Ok(DeploymentEntry {
        id: id_of(row, "id")?,
        app: id_of(row, "app_id")?,
        status,
        trigger,
        commit_sha: row.try_get("commit_sha")?,
        image_digest: row.try_get("image_digest")?,
        username: row.try_get("username")?,
        started_at,
        finished_at,
        message: row.try_get("message")?,
    })
}

fn deployment_state(row: &SqliteRow) -> anyhow::Result<(DeploymentStatus, DeploymentTrigger)> {
    let status = parse_status(row.try_get("status")?)?;
    let trigger = parse_trigger(row.try_get("trigger")?)?;
    Ok((status, trigger))
}

fn deployment_times(row: &SqliteRow) -> anyhow::Result<(u64, Option<u64>)> {
    Ok((
        time_of(row, "started_at")?,
        optional_time_of(row, "finished_at")?,
    ))
}

fn parse_status(value: &str) -> anyhow::Result<DeploymentStatus> {
    serde_json::from_value(serde_json::Value::from(value))
        .with_context(|| format!("unknown deployment status {value}"))
}

fn parse_trigger(value: &str) -> anyhow::Result<DeploymentTrigger> {
    serde_json::from_value(serde_json::Value::from(value))
        .with_context(|| format!("unknown deployment trigger {value}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{sqlite::SqliteStorage, storage::Storage};
    use r3v3rs3_api::app_proxy::AppProxySettings;
    use r3v3rs3_api::platform::AppSource;
    use r3v3rs3_api::policy::{AuthPolicy, BasicAuth};

    async fn store() -> anyhow::Result<(PlatformStore, tempfile_path::TempPath)> {
        let path = tempfile_path::TempPath::new("platform-store");
        let store = PlatformStore::open(&path.0).await?;
        store.ensure_local_target(1).await?;
        Ok((store, path))
    }

    async fn has_column(pool: &SqlitePool, table: &str, column: &str) -> anyhow::Result<bool> {
        Ok(
            sqlx::query("SELECT 1 FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_optional(pool)
                .await?
                .is_some(),
        )
    }

    /// A database of an older release lacks a later column: the start adds it, a second start
    /// changes nothing, and a database that cannot take the column stops the start instead of
    /// running on without it.
    #[tokio::test]
    async fn an_older_database_gets_its_missing_columns_or_fails() -> anyhow::Result<()> {
        let path = tempfile_path::TempPath::new("platform-migrate");
        let store = PlatformStore::open(&path.0).await?;
        sqlx::query("ALTER TABLE targets DROP COLUMN region")
            .execute(store.pool())
            .await?;
        store.pool().close().await;

        let read_only = SqliteConnectOptions::new()
            .filename(&path.0)
            .read_only(true);
        let pool = SqlitePool::connect_with(read_only).await?;
        let refused = PlatformStore::from_pool(pool).await;
        let err = refused.err().map(|e| format!("{e:#}")).unwrap_or_default();
        assert!(
            err.contains("targets.region"),
            "a read-only start went on: {err:?}"
        );

        let store = PlatformStore::open(&path.0).await?;
        assert!(has_column(store.pool(), "targets", "region").await?);
        store.pool().close().await;
        let again = PlatformStore::open(&path.0).await?;
        assert!(has_column(again.pool(), "targets", "region").await?);
        Ok(())
    }

    /// A database path under the temporary directory that is removed after the test.
    mod tempfile_path {
        pub struct TempPath(pub std::path::PathBuf);

        impl TempPath {
            pub fn new(name: &str) -> Self {
                let unique = hex::encode(rand::random::<[u8; 8]>());
                Self(std::env::temp_dir().join(format!("r3v3rs3-{name}-{unique}.db")))
            }
        }

        impl Drop for TempPath {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }

    fn app(id: &str, name: &str) -> AppEntry {
        AppEntry {
            id: id.parse().unwrap(),
            name: name.parse().unwrap(),
            target: LOCAL_TARGET.parse().unwrap(),
            spec: AppSpec {
                source: AppSource::Image {
                    image: "nginx:1.27".parse().unwrap(),
                },
                port: 80,
                domains: vec!["shop.example.com".parse().unwrap()],
                canonical_domain: None,
                ports: Vec::new(),
                health_check_path: None,
                volumes: Vec::new(),
                restart: Default::default(),
                limits: Default::default(),
                host_port: None,
                database: None,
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
                bot_blocker: false,
                grpc_web: false,
                frame_protection: true,
                compression: true,
                project_id: None,
                environment_id: None,
                lifecycle_hooks: None,
                request_timeout: None,
            },
            git_token_set: false,
            webhook_secret_set: false,
            hook: None,
            update: None,
            catalog_update: None,
            stopped: false,
            deploy_needed: false,
            running_rollback: false,
            created_at: 10,
            updated_at: 10,
        }
    }

    /// The proxy settings of an app hold password hashes, so they end with the app. They stay for
    /// every other app, also after a restart.
    #[tokio::test]
    async fn the_proxy_settings_of_an_app_end_with_the_app() -> anyhow::Result<()> {
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let dir = std::env::temp_dir().join(format!("r3v3rs3-app-proxy-{unique}"));
        let storage = SqliteStorage::open(&dir).await?;
        let store = PlatformStore::open(&dir.join("r3v3rs3.db")).await?;
        store.ensure_local_target(1).await?;
        let (shop, blog) = (app("abc-def", "shop"), app("xyz-123", "blog"));
        let settings = AppProxySettings {
            auth: Some(AuthPolicy::Basic(BasicAuth::default())),
            connect_timeout: Some(std::time::Duration::from_millis(1500)),
            ..Default::default()
        };
        for app in [&shop, &blog] {
            store.insert_app(app).await?;
            storage.save_app_proxy_settings(app.id, &settings).await?;
        }

        assert!(store.delete_app(shop.id).await?);
        let kept = proxy_settings_after_a_restart(&dir).await?;
        assert_eq!(kept, HashMap::from([(blog.id, settings)]));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    async fn proxy_settings_after_a_restart(
        dir: &Path,
    ) -> anyhow::Result<HashMap<ShortId, AppProxySettings>> {
        let storage = SqliteStorage::open(dir).await?;
        Ok(storage.load_app_proxy_settings().await?)
    }

    #[tokio::test]
    async fn image_update_can_be_saved_read_and_cleared() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;

        let status = ImageUpdateStatus {
            update_available: true,
            current_tag: Some("1.27".into()),
            latest_tag: Some("1.28".into()),
            current_digest: Some("sha256:1111".into()),
            latest_digest: Some("sha256:2222".into()),
            checked_at: 500,
        };
        store.set_image_update(shop.id, &status).await?;
        let loaded = store.app(shop.id).await?.unwrap();
        assert_eq!(loaded.update, Some(status));

        store.clear_image_update(shop.id).await?;
        let cleared = store.app(shop.id).await?.unwrap();
        assert!(cleared.update.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn a_second_secret_value_replaces_the_first() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        store.set_secret(shop.id, GIT_TOKEN, &[1]).await?;
        store.set_secret(shop.id, GIT_TOKEN, &[2]).await?;
        assert_eq!(store.secret(shop.id, GIT_TOKEN).await?, Some(vec![2]));
        let entry = store.app(shop.id).await?.context("app")?;
        assert!(entry.git_token_set && !entry.webhook_secret_set);
        Ok(())
    }

    #[tokio::test]
    async fn each_secret_has_its_own_flag() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        store.set_secret(shop.id, WEBHOOK_SECRET, &[4]).await?;
        let entry = &store.apps().await?[0];
        assert!(entry.webhook_secret_set && !entry.git_token_set);
        Ok(())
    }

    async fn edge_store() -> anyhow::Result<(PlatformStore, tempfile_path::TempPath, ShortId)> {
        let (store, path) = store().await?;
        let edge: ShortId = "fzn-txd".parse()?;
        assert_eq!(
            store
                .add_agent_target(edge, ("edge", None), "hash-1", 5)
                .await?,
            Write::Done
        );
        Ok((store, path, edge))
    }

    #[tokio::test]
    async fn an_enrollment_token_enrolls_one_certificate_once() -> anyhow::Result<()> {
        let (store, _path, edge) = edge_store().await?;
        let other: ShortId = "bcd-fgh".parse()?;
        let taken = store
            .add_agent_target(other, ("edge", None), "hash-2", 5)
            .await?;
        assert_eq!(taken, Write::NameTaken);
        assert_eq!(store.target_by_token("hash-1").await?, Some(edge));
        assert!(store.enroll_target(edge, "hash-1", "cert-1").await?);
        assert!(!store.enroll_target(edge, "hash-1", "cert-2").await?);
        assert_eq!(store.target_by_token("hash-1").await?, None);
        assert_eq!(store.target_by_fingerprint("cert-1").await?, Some(edge));
        assert_eq!(store.target_by_fingerprint("cert-2").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_token_keeps_the_certificate_until_the_new_enrollment() -> anyhow::Result<()> {
        let (store, _path, edge) = edge_store().await?;
        assert!(store.enroll_target(edge, "hash-1", "cert-1").await?);
        assert!(store.set_target_token(edge, "hash-3").await?);
        assert_eq!(store.target_by_fingerprint("cert-1").await?, Some(edge));
        assert!(store.enroll_target(edge, "hash-3", "cert-3").await?);
        assert_eq!(store.target_by_fingerprint("cert-1").await?, None);
        // The local target has no token.
        let local: ShortId = LOCAL_TARGET.parse()?;
        assert!(!store.set_target_token(local, "hash-4").await?);
        Ok(())
    }

    #[tokio::test]
    async fn the_contact_time_of_an_agent_is_stored() -> anyhow::Result<()> {
        let (store, _path, edge) = edge_store().await?;
        store.target_seen(edge, 42).await?;
        let targets = store.targets().await?;
        let entry = targets.iter().find(|t| t.id == edge).context("edge")?;
        assert_eq!(entry.last_seen_at, Some(42));
        assert_eq!(entry.kind, TargetKind::Agent);
        Ok(())
    }

    #[tokio::test]
    async fn a_deleted_secret_is_gone() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        store.set_secret(shop.id, GIT_TOKEN, &[1]).await?;
        store.delete_secret(shop.id, GIT_TOKEN).await?;
        assert_eq!(store.secret(shop.id, GIT_TOKEN).await?, None);
        assert!(!store.apps().await?[0].git_token_set);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_an_app_removes_its_secrets() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        store.set_secret(shop.id, GIT_TOKEN, &[3]).await?;
        store.delete_app(shop.id).await?;
        assert_eq!(store.secret(shop.id, GIT_TOKEN).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn the_local_target_exists_once() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        store.ensure_local_target(2).await?;
        let targets = store.targets().await?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].kind, TargetKind::Local);
        assert!(store.has_target(LOCAL_TARGET.parse()?).await?);
        assert!(!store.has_target("other".parse()?).await?);
        Ok(())
    }

    #[tokio::test]
    async fn an_app_round_trips_and_its_name_is_unique() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        assert_eq!(store.insert_app(&shop).await?, Write::Done);
        assert_eq!(store.app(shop.id).await?, Some(shop.clone()));
        let copy = app("ghj-klm", "shop");
        assert_eq!(store.insert_app(&copy).await?, Write::NameTaken);

        store.insert_app(&app("ghj-klm", "blog")).await?;
        let names = store
            .apps()
            .await?
            .into_iter()
            .map(|app| app.name.to_string())
            .collect::<Vec<_>>();
        assert_eq!(names, ["blog", "shop"]);
        Ok(())
    }

    #[tokio::test]
    async fn host_port_is_unique_across_apps() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let mut app1 = app("abc-def", "app1");
        app1.spec.host_port = Some(15432);
        assert_eq!(store.insert_app(&app1).await?, Write::Done);
        assert!(store.is_host_port_used(15432, None).await?);
        assert!(!store.is_host_port_used(15432, Some(app1.id)).await?);
        assert!(!store.is_host_port_used(15433, None).await?);

        let mut app2 = app("ghj-klm", "app2");
        app2.spec.host_port = Some(15432);
        assert_eq!(store.insert_app(&app2).await?, Write::HostPortTaken);
        Ok(())
    }

    /// A job reads an app, works for a while and then writes it back. When another write
    /// landed in between, the job holds an old copy: its write must change nothing, or it
    /// puts the old settings over the newer ones.
    #[tokio::test]
    async fn a_write_from_an_old_read_changes_nothing() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let read = app("abc-def", "shop");
        store.insert_app(&read).await?;
        let mut edited = read.clone();
        edited.spec.port = 8080;
        edited.updated_at = read.updated_at + 1;
        assert_eq!(store.update_app(&edited).await?, Write::Done);

        let mut job = read.clone();
        job.spec.port = 9090;
        job.updated_at = read.updated_at + 2;
        let stale = store.update_app_unchanged(&job, read.updated_at).await?;
        assert_eq!(stale, Write::NotFound);
        assert_eq!(store.app(read.id).await?, Some(edited.clone()));

        let fresh = store.update_app_unchanged(&job, edited.updated_at).await?;
        assert_eq!(fresh, Write::Done);
        assert_eq!(store.app(read.id).await?, Some(job));
        Ok(())
    }

    #[tokio::test]
    async fn an_update_keeps_the_names_unique() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        store.insert_app(&app("abc-def", "shop")).await?;
        let mut blog = app("ghj-klm", "blog");
        store.insert_app(&blog).await?;

        blog.name = "shop".parse()?;
        assert_eq!(store.update_app(&blog).await?, Write::NameTaken);
        blog.name = "news".parse()?;
        blog.updated_at = 20;
        assert_eq!(store.update_app(&blog).await?, Write::Done);
        assert_eq!(store.app(blog.id).await?, Some(blog));
        let missing = app("zzz-zzz", "none");
        assert_eq!(store.update_app(&missing).await?, Write::NotFound);
        Ok(())
    }

    /// A new app runs; a stopped app stays stopped across an edit of its settings and a restart
    /// of the server, until it is started again.
    #[tokio::test]
    async fn the_stopped_state_survives_an_edit_and_a_restart() -> anyhow::Result<()> {
        let (store, path) = store().await?;
        let mut shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        assert!(!is_stopped(&store, shop.id).await?);

        assert!(store.set_app_stopped(shop.id, true).await?);
        shop.updated_at = 20;
        assert_eq!(store.update_app(&shop).await?, Write::Done);
        store.pool().close().await;
        let store = PlatformStore::open(&path.0).await?;
        assert!(is_stopped(&store, shop.id).await?);
        assert!(store.apps().await?.iter().all(|app| app.stopped));
        Ok(())
    }

    /// Starting clears the mark; an unknown app reports that it does not exist.
    #[tokio::test]
    async fn a_start_clears_the_stopped_mark() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        assert!(store.set_app_stopped(shop.id, true).await?);
        assert!(store.set_app_stopped(shop.id, false).await?);
        assert!(!is_stopped(&store, shop.id).await?);
        assert!(!store.set_app_stopped("zzz-zzz".parse()?, true).await?);
        Ok(())
    }

    async fn is_stopped(store: &PlatformStore, id: ShortId) -> anyhow::Result<bool> {
        let app = store.app(id).await?.context("the app is missing")?;
        Ok(app.stopped)
    }

    #[tokio::test]
    async fn an_app_needs_an_existing_target() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let mut orphan = app("abc-def", "shop");
        orphan.target = "missing".parse()?;
        assert!(store.insert_app(&orphan).await.is_err());
        Ok(())
    }

    fn stored(key: &str, sealed: &[u8], secret: bool) -> StoredEnv {
        StoredEnv {
            key: key.into(),
            sealed: sealed.to_vec(),
            secret,
        }
    }

    #[tokio::test]
    async fn an_env_update_replaces_every_variable() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        let env = vec![stored("A", &[1, 2], false), stored("B", &[3], true)];
        store.replace_env(shop.id, &env).await?;
        assert_eq!(store.env(shop.id).await?, env);
        store.replace_env(shop.id, &env[1..]).await?;
        assert_eq!(store.env(shop.id).await?, env[1..]);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_an_app_removes_its_environment_and_deployments() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        store
            .replace_env(shop.id, &[stored("A", &[1], false)])
            .await?;
        insert_deployment(&store, "dpl-bcd", shop.id).await?;

        assert!(store.delete_app(shop.id).await?);
        assert!(!store.delete_app(shop.id).await?);
        assert!(store.env(shop.id).await?.is_empty());
        assert!(store.deployments(shop.id, 10).await?.is_empty());
        Ok(())
    }

    async fn insert_deployment(
        store: &PlatformStore,
        id: &str,
        app: ShortId,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO deployments (id, app_id, status, trigger, image_digest, spec, env,
                username, message, started_at, finished_at)
            VALUES (?, ?, 'failed', 'rollback', 'sha256:ab', '{}', x'00', 'alice', 'no health', 5, 9)",
        )
        .bind(id)
        .bind(app.to_string())
        .execute(&store.pool)
        .await?;
        Ok(())
    }

    fn new_deployment<'a>(id: &str, app: &'a AppEntry, env: &'a [StoredEnv]) -> NewDeployment<'a> {
        NewDeployment {
            id: id.parse().unwrap(),
            app: app.id,
            status: DeploymentStatus::Queued,
            trigger: DeploymentTrigger::Manual,
            username: "alice",
            spec: &app.spec,
            env,
            image_digest: None,
            commit_sha: None,
            message: None,
            app_branch: None,
            started_at: 5,
        }
    }

    /// Deploys `shop` twice. The first deployment has the environment and an image digest.
    async fn deploy_twice(
        store: &PlatformStore,
        shop: &AppEntry,
        env: &[StoredEnv],
    ) -> anyhow::Result<(ShortId, ShortId)> {
        store.insert_app(shop).await?;
        let first = new_deployment("fff-bcd", shop, env);
        store.insert_deployment(&first).await?;
        store.set_image_digest(first.id, "nginx@sha256:ab").await?;
        store.finish_deployment(shop.id, first.id, 7).await?;
        let second = new_deployment("fff-cdf", shop, &[]);
        store.insert_deployment(&second).await?;
        store.finish_deployment(shop.id, second.id, 9).await?;
        Ok((first.id, second.id))
    }

    #[tokio::test]
    async fn one_deployment_of_an_app_runs_and_keeps_its_snapshot() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        let env = [stored("A", &[1, 2], true)];
        let (first, second) = deploy_twice(&store, &shop, &env).await?;

        let running = store.running_deployments().await?;
        assert_eq!(running.len(), 1);
        assert_eq!(
            (running[0].id, running[0].app_name.as_str()),
            (second, "shop")
        );
        let old = store.deployment(first).await?.context("first")?;
        assert_eq!(old.status, DeploymentStatus::Superseded);
        assert_eq!(old.image_digest.as_deref(), Some("nginx@sha256:ab"));
        let (spec, sealed) = store
            .deployment_snapshot(first)
            .await?
            .context("snapshot")?;
        assert_eq!((spec, sealed), (shop.spec.clone(), env.to_vec()));
        Ok(())
    }

    #[tokio::test]
    async fn a_restart_fails_the_unfinished_deployments() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        let deployment = new_deployment("fff-bcd", &shop, &[]);
        store.insert_deployment(&deployment).await?;
        store
            .set_status(deployment.id, DeploymentStatus::Deploying)
            .await?;
        store.fail_unfinished(8).await?;
        let entry = store.deployment(deployment.id).await?.context("entry")?;
        assert_eq!(entry.status, DeploymentStatus::Failed);
        assert_eq!(entry.finished_at, Some(8));
        assert!(store.running_deployments().await?.is_empty());
        Ok(())
    }

    /// The platform of a new server process starts while the old process of an upgrade can still
    /// write. The start must wait for that write and must not fail.
    #[tokio::test]
    async fn a_restart_waits_for_another_writer() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        let deployment = new_deployment("fff-bcd", &shop, &[]);
        store.insert_deployment(&deployment).await?;

        let other = store.pool().begin_with("BEGIN IMMEDIATE").await?;
        let mut start = std::pin::pin!(store.fail_unfinished(8));
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut start).await;
        assert!(early.is_err(), "the start did not wait for the other write");
        other.commit().await?;
        assert_eq!(start.await?.len(), 1);
        let entry = store.deployment(deployment.id).await?.context("entry")?;
        assert_eq!(entry.status, DeploymentStatus::Failed);
        Ok(())
    }

    /// The writes that a job can still send after the end of its deployment.
    async fn write_late(store: &PlatformStore, app: ShortId, id: ShortId) -> anyhow::Result<()> {
        store.set_status(id, DeploymentStatus::Deploying).await?;
        store.set_message(id, "a warning").await?;
        assert!(!store.serve_deployment(app, id).await?);
        let failed = DeploymentStatus::Failed;
        assert!(!store.fail_deployment(id, failed, "an error", 11).await?);
        Ok(())
    }

    /// The job of a deployment runs on for a moment after a cancellation. Its writes must not
    /// bring the cancelled deployment back or take the running one away.
    #[tokio::test]
    async fn a_cancelled_deployment_takes_no_write_of_its_job() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        let (_, running) = deploy_twice(&store, &shop, &[]).await?;
        let cancelled = new_deployment("fff-dfg", &shop, &[]);
        store.insert_deployment(&cancelled).await?;
        let (id, status) = (cancelled.id, DeploymentStatus::Cancelled);
        store.fail_deployment(id, status, "by bob", 10).await?;

        write_late(&store, shop.id, id).await?;
        let entry = store.deployment(id).await?.context("cancelled")?;
        assert_eq!(entry.status, status);
        assert_eq!(entry.message.as_deref(), Some("by bob"));
        assert_eq!(entry.finished_at, Some(10));
        let entry = store.deployment(running).await?.context("running")?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        Ok(())
    }

    /// A cancellation that arrives after the switch is too late: the deployment serves.
    #[tokio::test]
    async fn a_running_deployment_takes_no_cancellation() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        let (_, running) = deploy_twice(&store, &shop, &[]).await?;
        let cancelled = DeploymentStatus::Cancelled;
        store
            .fail_deployment(running, cancelled, "by bob", 10)
            .await?;
        let entry = store.deployment(running).await?.context("running")?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        assert_eq!((entry.message, entry.finished_at), (None, Some(9)));
        Ok(())
    }

    /// A server that stopped while a serving deployment drained its old container leaves the
    /// job without an end; the next start ends it and keeps the deployment serving.
    #[tokio::test]
    async fn a_restart_ends_a_serving_deployment_whose_cleanup_stopped() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        let deployment = new_deployment("fff-bcd", &shop, &[]);
        store.insert_deployment(&deployment).await?;
        store.serve_deployment(shop.id, deployment.id).await?;
        store.fail_unfinished(8).await?;
        let entry = store.deployment(deployment.id).await?.context("entry")?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        assert_eq!(entry.finished_at, Some(8));
        Ok(())
    }

    #[tokio::test]
    async fn a_deployment_row_maps_to_its_entry() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let shop = app("abc-def", "shop");
        store.insert_app(&shop).await?;
        insert_deployment(&store, "dpl-bcd", shop.id).await?;
        let expected = DeploymentEntry {
            id: "dpl-bcd".parse()?,
            app: shop.id,
            status: DeploymentStatus::Failed,
            trigger: DeploymentTrigger::Rollback,
            commit_sha: None,
            image_digest: Some("sha256:ab".into()),
            username: "alice".into(),
            started_at: 5,
            finished_at: Some(9),
            message: Some("no health".into()),
        };
        assert_eq!(store.deployments(shop.id, 10).await?, [expected]);
        Ok(())
    }

    #[tokio::test]
    async fn node_alert_rules_round_trip() -> anyhow::Result<()> {
        let (store, _path) = store().await?;
        let default_rules = store.get_node_alert_rules().await?;
        assert!(default_rules.enabled);
        assert_eq!(default_rules.min_free_disk_percent, Some(10));
        assert_eq!(default_rules.max_fd_ratio_percent, Some(80));
        assert_eq!(default_rules.max_time_wait_sockets, None);

        let custom = r3v3rs3_api::platform::NodeAlertRules {
            enabled: false,
            min_free_disk_percent: Some(25),
            bandwidth_spike_bytes_per_sec: Some(50_000_000),
            max_fd_ratio_percent: Some(85),
            max_time_wait_sockets: Some(15_000),
        };
        store.save_node_alert_rules(&custom).await?;
        let fetched = store.get_node_alert_rules().await?;
        assert_eq!(fetched, custom);
        Ok(())
    }
}
