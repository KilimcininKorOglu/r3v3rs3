//! SQLite-backed configuration and state storage for r3v3rs3.
//!
//! Stores server configuration, listening ports, reverse proxies, access lists,
//! ACME configs, sealed DNS credentials, accounts, certificate metadata, and sent notifications
//! in a single unified SQLite database (`r3v3rs3.db`).

use super::storage::{AccountEdit, Storage};
use super::{DATABASE_FILE, account, account_rows, acme_rows, config_secrets, oidc_rows};
use crate::audit::AuditStore;
use crate::cdn::CdnRanges;
use crate::certs::{Cert, acme::AcmeEntry};
use crate::dns_credential::StoredDnsCredential;
use crate::keys::crypto::ClusterKeys;
use crate::keys::key_file::{ensure_key_files, load_keys};
use anyhow::Context as _;
use indexmap::map::IndexMap;
use r3v3rs3_api::{
    access_list::{AccessList, AccessListEntry},
    acme::{DnsCredentialInfo, DnsProvider},
    app::AppConfig,
    app_proxy::AppProxySettings,
    auth::{Account, LoginMethod, LoginRequest, LoginResponse, Role},
    cert::CertKind,
    error::Error,
    git_connection::PublicUrl,
    id::ShortId,
    port::{Port, PortEntry},
    proxy::{Proxy, ProxyEntry},
    store::StoreCatalog,
};
use serde::de::DeserializeOwned;
use serde_derive::{Deserialize, Serialize};
use sqlx::{
    ConnectOptions as _, Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::fs;
use tracing::{error, info};

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS server_config (
        id         INTEGER PRIMARY KEY CHECK (id = 1),
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS server_config_secrets (
        path   TEXT PRIMARY KEY,
        sealed TEXT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS ports (
        id          TEXT PRIMARY KEY,
        listen_addr TEXT NOT NULL,
        name        TEXT NOT NULL,
        data        TEXT NOT NULL,
        updated_at  INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS proxies (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS proxies_name ON proxies (name)",
    "CREATE TABLE IF NOT EXISTS access_lists (
        id         TEXT PRIMARY KEY,
        name       TEXT NOT NULL,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS acme_configs (
        id         TEXT PRIMARY KEY,
        domain     TEXT NOT NULL,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS dns_credentials (
        id          TEXT PRIMARY KEY,
        name        TEXT NOT NULL UNIQUE,
        provider    TEXT NOT NULL,
        sealed      TEXT NOT NULL,
        created_at  INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS accounts (
        username   TEXT PRIMARY KEY,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS certificates (
        id          TEXT PRIMARY KEY,
        kind        TEXT NOT NULL,
        san_domains TEXT NOT NULL,
        issuer      TEXT,
        not_before  INTEGER NOT NULL,
        not_after   INTEGER NOT NULL,
        cert_path   TEXT NOT NULL,
        key_path    TEXT,
        fingerprint TEXT NOT NULL UNIQUE,
        created_at  INTEGER NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS certificates_domains ON certificates (san_domains)",
    "CREATE TABLE IF NOT EXISTS sent_notifications (
        id      TEXT PRIMARY KEY,
        sent_at INTEGER NOT NULL
    )",
    // The platform creates `apps` later. SQLite resolves the reference at the first write, and only
    // a saved app gets a row here.
    "CREATE TABLE IF NOT EXISTS app_proxy_settings (
        app_id     TEXT PRIMARY KEY REFERENCES apps (id) ON DELETE CASCADE,
        data       TEXT NOT NULL,
        updated_at INTEGER NOT NULL
    )",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "T: serde::Serialize",
    deserialize = "T: serde::de::DeserializeOwned"
))]
struct Versioned<T> {
    /// The version that wrote a legacy file. The migration reads only `data`, so a file without
    /// it reads as an empty string.
    #[serde(default)]
    pub version: String,
    #[serde(flatten, default)]
    pub data: T,
}

pub struct SqliteStorage {
    dir: PathBuf,
    db_path: PathBuf,
    pool: SqlitePool,
}

impl SqliteStorage {
    pub async fn open(dir: &Path) -> anyhow::Result<Self> {
        crate::private_fs::private_dir(dir, crate::private_fs::CONFIG_DIR_MODE)?;
        ensure_key_files(dir).await?;

        let db_path = dir.join(DATABASE_FILE);
        migrate_legacy_platform_db(dir, &db_path).await?;

        let pool = connect_db(&db_path).await?;
        init_schema(&pool).await?;

        let storage = Self {
            dir: dir.to_owned(),
            db_path,
            pool,
        };

        storage.migrate().await?;
        Ok(storage)
    }

    /// Moves the data of an older release to the current format. Without a readable key file the
    /// server still serves its ports, and the data stays as it is.
    async fn migrate(&self) -> anyhow::Result<()> {
        let keys = match self.secret_keys().await {
            Ok(keys) => keys,
            Err(err) => {
                error!(
                    "cannot read the encryption key, so the stored secrets stay closed: {err:#}"
                );
                return Ok(());
            }
        };
        migrate_legacy_files(&self.dir, &self.pool, &keys).await?;
        acme_rows::seal_plain_rows(&self.pool, &keys).await?;
        config_secrets::seal_plain_secrets(&self.pool, &keys).await?;
        account_rows::seal_plain_seeds(&self.pool, &keys).await?;
        oidc_rows::seal_plain_rows(&self.pool, &keys).await?;
        if let Err(err) = acme_rows::remove_plain_text(&self.dir, &self.pool).await {
            error!(
                "failed to remove the plain text of the sealed secrets, the next start tries again: {err:#}"
            );
        }
        Ok(())
    }

    /// The keys for the secrets of the settings, the TOTP seeds of the accounts and the OIDC
    /// client secrets. Without them the other settings, the accounts and the proxies still load.
    async fn settings_keys(&self) -> Option<ClusterKeys> {
        self.secret_keys()
            .await
            .inspect_err(|err| error!("cannot read the encryption key: {err:#}"))
            .ok()
    }

    /// Begins a transaction that reads the stored rows before it changes them. It takes the write
    /// lock first: a transaction that already read does not wait for another writer, such as the
    /// audit log, but fails at once.
    async fn begin_save(&self) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, Error> {
        self.pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(save_error)
    }

    async fn try_save_app_config(&self, config: &AppConfig) -> anyhow::Result<()> {
        let config = serde_json::to_value(config)?;
        let keys = self.settings_keys().await;
        // A key rotation that runs in the meantime waits, so it seals every secret that is saved.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        config_secrets::write(&mut tx, keys.as_ref(), &config).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn try_load_app_config(&self) -> anyhow::Result<AppConfig> {
        let keys = self.settings_keys().await;
        let mut conn = self.pool.acquire().await?;
        let Some(config) = config_secrets::read(&mut conn, keys.as_ref()).await? else {
            return Ok(AppConfig::default());
        };
        // No secret is of a wrong type here, because every secret is a string, so the message
        // of the parser quotes none.
        Ok(serde_json::from_value(config)?)
    }

    async fn try_save_acme(&self, entry: &AcmeEntry) -> anyhow::Result<()> {
        let keys = self.secret_keys().await?;
        acme_rows::save(&self.pool, &keys, entry).await
    }

    async fn try_load_acmes(&self) -> anyhow::Result<Vec<AcmeEntry>> {
        let rows = acme_rows::sealed_rows(&self.pool).await?;
        Ok(acme_rows::open_rows(&self.secret_keys().await?, rows))
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn read_local_config(config_dir: &Path) -> anyhow::Result<AppConfig> {
        let db_path = config_dir.join(DATABASE_FILE);
        if db_path.exists() {
            let storage = Self::open(config_dir).await?;
            return Ok(storage.load_app_config().await);
        }
        let config_file = config_dir.join("config.toml");
        if config_file.exists() {
            return super::file::FileStorage::new(config_dir)
                .read_app_config()
                .await;
        }
        Ok(AppConfig::default())
    }

    /// The keys in the key files. The platform can rotate them at any time, so they are read for
    /// each use.
    async fn secret_keys(&self) -> anyhow::Result<ClusterKeys> {
        load_keys(&self.dir).await
    }
}

async fn migrate_legacy_platform_db(dir: &Path, db_path: &Path) -> anyhow::Result<()> {
    let legacy_db = dir.join("platform.db");
    if !fs::try_exists(db_path).await? && fs::try_exists(&legacy_db).await? {
        fs::rename(&legacy_db, db_path).await?;
        let wal = dir.join("platform.db-wal");
        let shm = dir.join("platform.db-shm");
        if fs::try_exists(&wal).await? {
            let _ = fs::rename(&wal, dir.join(format!("{DATABASE_FILE}-wal"))).await;
        }
        if fs::try_exists(&shm).await? {
            let _ = fs::rename(&shm, dir.join(format!("{DATABASE_FILE}-shm"))).await;
        }
        info!("migrated platform.db to r3v3rs3.db");
    }
    Ok(())
}

async fn connect_db(db_path: &Path) -> anyhow::Result<SqlitePool> {
    crate::private_fs::private_database(db_path)?;
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(std::time::Duration::from_secs(5))
        .log_statements(log::LevelFilter::Trace);
    Ok(SqlitePool::connect_with(options).await?)
}

async fn init_schema(pool: &SqlitePool) -> anyhow::Result<()> {
    for query in SCHEMA {
        sqlx::query(*query).execute(pool).await?;
    }
    Ok(())
}

async fn migrate_legacy_files(
    dir: &Path,
    pool: &SqlitePool,
    keys: &ClusterKeys,
) -> anyhow::Result<()> {
    migrate_config_file(dir, pool).await?;
    migrate_ports_file(dir, pool).await?;
    migrate_proxies_file(dir, pool).await?;
    migrate_access_lists_file(dir, pool).await?;
    migrate_acme_file(dir, pool, keys).await?;
    migrate_dns_file(dir, pool, keys).await?;
    migrate_accounts_file(dir, pool).await?;
    migrate_notifications_file(dir, pool).await?;
    migrate_disk_certs(dir, pool).await?;
    Ok(())
}

async fn migrate_config_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("config.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    let doc = toml::from_str::<Versioned<AppConfig>>(&content)
        .with_context(|| format!("failed to parse {}", file.display()))?;
    let json = serde_json::to_string(&doc.data)?;
    let now = crate::clock::unix_ms() as i64;
    sqlx::query("INSERT OR REPLACE INTO server_config (id, data, updated_at) VALUES (1, ?, ?)")
        .bind(json)
        .bind(now)
        .execute(pool)
        .await?;
    retire_legacy(dir, "config.toml").await;
    Ok(())
}

async fn migrate_ports_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("ports.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    let table = toml::from_str::<Versioned<IndexMap<ShortId, Port>>>(&content)
        .with_context(|| format!("failed to parse {}", file.display()))?;
    let now = crate::clock::unix_ms() as i64;
    for (id, port) in table.data {
        let entry = PortEntry::from((id, port));
        let json = serde_json::to_string(&entry)?;
        sqlx::query(
            "INSERT OR REPLACE INTO ports (id, listen_addr, name, data, updated_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(entry.id.to_string())
        .bind(entry.port.listen.to_string())
        .bind(&entry.port.name)
        .bind(json)
        .bind(now)
        .execute(pool)
        .await?;
    }
    retire_legacy(dir, "ports.toml").await;
    Ok(())
}

async fn migrate_proxies_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("proxies.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    let table = toml::from_str::<Versioned<IndexMap<ShortId, Proxy>>>(&content)
        .with_context(|| format!("failed to parse {}", file.display()))?;
    let now = crate::clock::unix_ms() as i64;
    for (id, proxy) in table.data {
        let entry = ProxyEntry::from((id, proxy));
        let json = serde_json::to_string(&entry)?;
        sqlx::query(
            "INSERT OR REPLACE INTO proxies (id, name, data, updated_at) VALUES (?, ?, ?, ?)",
        )
        .bind(entry.id.to_string())
        .bind(&entry.proxy.name)
        .bind(json)
        .bind(now)
        .execute(pool)
        .await?;
    }
    retire_legacy(dir, "proxies.toml").await;
    Ok(())
}

/// Reads a legacy file. The server also starts without a file that does not parse, so the file
/// stays and the log names it.
fn parse_legacy<T: DeserializeOwned>(name: &str, content: &str) -> Option<T> {
    match toml::from_str::<Versioned<T>>(content) {
        Ok(file) => Some(file.data),
        Err(err) => {
            let before = err.span().and_then(|span| content.get(..span.start));
            report_unread_file(name, before.map(|text| text.matches('\n').count() + 1));
            None
        }
    }
}

/// The message of a parser can quote a secret of the file, so the log gets only the line.
fn report_unread_file(name: &str, line: Option<usize>) {
    error!(
        file = name,
        line, "cannot parse the legacy file, so its content is not in the database"
    );
}

/// Renames a file whose content is in the database. A file that keeps its name replaces the newer
/// content of the database at the next start.
async fn retire_legacy(dir: &Path, name: &str) {
    match fs::rename(dir.join(name), dir.join(format!("{name}.migrated"))).await {
        Ok(()) => info!("migrated {name} to database"),
        Err(err) => error!(
            file = name,
            "cannot rename the legacy file, so the next start migrates it again: {err}"
        ),
    }
}

async fn migrate_access_lists_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("access_lists.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    if let Some(lists) =
        parse_legacy::<IndexMap<ShortId, AccessList>>("access_lists.toml", &content)
    {
        let now = crate::clock::unix_ms() as i64;
        for (id, list) in lists {
            let entry = AccessListEntry { id, list };
            let json = serde_json::to_string(&entry)?;
            sqlx::query(
                "INSERT OR REPLACE INTO access_lists (id, name, data, updated_at) VALUES (?, ?, ?, ?)",
            )
            .bind(entry.id.to_string())
            .bind(&entry.list.name)
            .bind(json)
            .bind(now)
            .execute(pool)
            .await?;
        }
        retire_legacy(dir, "access_lists.toml").await;
    }
    Ok(())
}

async fn migrate_acme_file(
    dir: &Path,
    pool: &SqlitePool,
    keys: &ClusterKeys,
) -> anyhow::Result<()> {
    let file = dir.join("acme.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    if let Some(accounts) =
        parse_legacy::<IndexMap<ShortId, crate::certs::acme::AcmeAccount>>("acme.toml", &content)
    {
        for account in accounts {
            acme_rows::save(pool, keys, &account.into()).await?;
        }
        // `acme_rows::remove_plain_text` deletes the renamed file.
        fs::rename(&file, dir.join(acme_rows::MIGRATED_FILE)).await?;
        info!("migrated acme.toml to database");
    }
    Ok(())
}

async fn migrate_dns_file(
    dir: &Path,
    pool: &SqlitePool,
    _keys: &ClusterKeys,
) -> anyhow::Result<()> {
    let file = dir.join("dns-credentials.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    if let Some(credentials) =
        parse_legacy::<IndexMap<ShortId, StoredDnsCredential>>("dns-credentials.toml", &content)
    {
        let now = crate::clock::unix_ms() as i64;
        for (id, cred) in credentials {
            sqlx::query(
                "INSERT OR REPLACE INTO dns_credentials (id, name, provider, sealed, created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(&cred.name)
            .bind(&cred.provider)
            .bind(&cred.sealed)
            .bind(now)
            .execute(pool)
            .await?;
        }
        retire_legacy(dir, "dns-credentials.toml").await;
    }
    Ok(())
}

async fn migrate_accounts_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("accounts.toml");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let content = fs::read_to_string(&file).await?;
    if let Some(accounts) = parse_legacy::<HashMap<String, Account>>("accounts.toml", &content) {
        let now = crate::clock::unix_ms() as i64;
        for (name, account) in accounts {
            let json = serde_json::to_string(&account)?;
            sqlx::query(
                "INSERT OR REPLACE INTO accounts (username, data, updated_at) VALUES (?, ?, ?)",
            )
            .bind(name)
            .bind(json)
            .bind(now)
            .execute(pool)
            .await?;
        }
        retire_legacy(dir, "accounts.toml").await;
    }
    Ok(())
}

async fn migrate_notifications_file(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let file = dir.join("notifications.json");
    if !fs::try_exists(&file).await? {
        return Ok(());
    }
    let bytes = fs::read(&file).await?;
    let keys: HashSet<String> = match serde_json::from_slice(&bytes) {
        Ok(keys) => keys,
        Err(err) => {
            report_unread_file("notifications.json", Some(err.line()));
            return Ok(());
        }
    };
    let now = crate::clock::unix_ms() as i64;
    for key in keys {
        sqlx::query("INSERT OR IGNORE INTO sent_notifications (id, sent_at) VALUES (?, ?)")
            .bind(key)
            .bind(now)
            .execute(pool)
            .await?;
    }
    retire_legacy(dir, "notifications.json").await;
    Ok(())
}

async fn migrate_disk_certs(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let certs_dir = dir.join("certs");
    if !fs::try_exists(&certs_dir).await? {
        return Ok(());
    }
    for kind in [CertKind::Server, CertKind::Client, CertKind::Root] {
        migrate_kind_certs(dir, pool, &certs_dir, kind).await?;
    }
    Ok(())
}

async fn migrate_kind_certs(
    dir: &Path,
    pool: &SqlitePool,
    certs_dir: &Path,
    kind: CertKind,
) -> anyhow::Result<()> {
    let kind_dir = certs_dir.join(kind.to_string());
    if !fs::try_exists(&kind_dir).await? {
        return Ok(());
    }
    let walker = globwalk::GlobWalkerBuilder::from_patterns(&kind_dir, &["*/cert.pem"])
        .build()?
        .filter_map(Result::ok);
    for entry in walker {
        migrate_one_cert(dir, pool, entry.path(), kind).await?;
    }
    Ok(())
}

async fn migrate_one_cert(
    dir: &Path,
    pool: &SqlitePool,
    cert_path: &Path,
    kind: CertKind,
) -> anyhow::Result<()> {
    let key_path = cert_path.with_file_name("key.pem");
    let chain = fs::read(cert_path).await.unwrap_or_default();
    let key = if fs::try_exists(&key_path).await.unwrap_or(false) {
        Some(fs::read(&key_path).await.unwrap_or_default())
    } else {
        None
    };
    if let Ok(cert) = Cert::new(kind, chain, key) {
        insert_cert_row(dir, pool, &cert).await?;
    }
    Ok(())
}

async fn write_cert_files(cert_dir: &Path, cert: &Cert) -> Result<(), Error> {
    fs::write(cert_dir.join("cert.pem"), &cert.pem_chain)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    if let Some(key) = &cert.pem_key {
        let key_str = String::from_utf8_lossy(key).into_owned();
        super::file::write_private(&cert_dir.join("key.pem"), key_str)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
    }
    Ok(())
}

async fn persist_cert_data(
    dir: &Path,
    pool: &SqlitePool,
    cert_dir: &Path,
    cert: &Cert,
) -> Result<(), Error> {
    write_cert_files(cert_dir, cert).await?;
    insert_cert_row(dir, pool, cert)
        .await
        .map_err(|_| Error::FailedToSaveConfig)
}

async fn insert_cert_row(dir: &Path, pool: &SqlitePool, cert: &Cert) -> anyhow::Result<()> {
    let rel_cert = format!("certs/{}/{}/cert.pem", cert.kind, cert.id());
    let rel_key = if cert.pem_key.is_some() {
        Some(format!("certs/{}/{}/key.pem", cert.kind, cert.id()))
    } else {
        None
    };
    let san_domains = cert
        .san
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let not_before = cert.not_before.timestamp();
    let not_after = cert.not_after.timestamp();
    let now = crate::clock::unix_ms() as i64;
    sqlx::query(
        "INSERT OR REPLACE INTO certificates (id, kind, san_domains, issuer, not_before, not_after, cert_path, key_path, fingerprint, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(cert.id().to_string())
    .bind(cert.kind.to_string())
    .bind(san_domains)
    .bind(&cert.issuer)
    .bind(not_before)
    .bind(not_after)
    .bind(rel_cert)
    .bind(rel_key)
    .bind(&cert.fingerprint)
    .bind(now)
    .execute(pool)
    .await?;
    let _ = dir;
    Ok(())
}

fn app_proxy_settings_row(
    keys: Option<&ClusterKeys>,
    row: &sqlx::sqlite::SqliteRow,
) -> Result<(ShortId, AppProxySettings), Error> {
    let app: String = row.get(0);
    let policy_row = oidc_rows::Row {
        table: oidc_rows::APP_PROXY_SETTINGS.name,
        id: &app,
    };
    let data = oidc_rows::opened(keys, policy_row, row.get(1));
    let parsed = app
        .parse::<ShortId>()
        .map_err(anyhow::Error::from)
        .and_then(|id| Ok((id, serde_json::from_str(&data)?)));
    parsed.map_err(|err| {
        error!(%app, %err, "corrupted proxy settings of an app in database");
        Error::FailedToLoadAppProxySettings
    })
}

#[async_trait::async_trait]
impl Storage for SqliteStorage {
    async fn ensure_writable(&self) -> Result<(), Error> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    fn sqlite_pool(&self) -> Option<SqlitePool> {
        Some(self.pool.clone())
    }

    async fn save_app_config(&self, config: &AppConfig) -> Result<(), Error> {
        self.try_save_app_config(config).await.map_err(|err| {
            error!("failed to save the server settings: {err:#}");
            Error::FailedToSaveConfig
        })
    }

    async fn load_app_config(&self) -> AppConfig {
        self.try_load_app_config().await.unwrap_or_else(|err| {
            error!("failed to read the server settings from the database: {err:#}");
            panic!("failed to read the server settings: {err:#}");
        })
    }

    async fn save_ports(&self, entries: &[PortEntry]) -> Result<(), Error> {
        let mut tx = self.begin_save().await?;
        sync_ports(&mut tx, entries).await?;
        tx.commit().await.map_err(save_error)
    }

    async fn load_ports(&self) -> Vec<PortEntry> {
        load_json_list(&self.pool, "SELECT data FROM ports ORDER BY rowid ASC").await
    }

    async fn save_proxies(&self, proxies: &[ProxyEntry]) -> Result<(), Error> {
        let keys = self.settings_keys().await;
        let mut tx = self.begin_save().await?;
        sync_proxies(&mut tx, keys.as_ref(), proxies).await?;
        tx.commit().await.map_err(save_error)
    }

    async fn load_proxies(&self) -> Vec<ProxyEntry> {
        let keys = self.settings_keys().await;
        load_policy_rows(
            &self.pool,
            keys.as_ref(),
            &oidc_rows::PROXIES,
            "SELECT id, data FROM proxies ORDER BY rowid ASC",
        )
        .await
    }

    async fn load_app_proxy_settings(&self) -> Result<HashMap<ShortId, AppProxySettings>, Error> {
        let keys = self.settings_keys().await;
        sqlx::query("SELECT app_id, data FROM app_proxy_settings")
            .fetch_all(&self.pool)
            .await
            .map_err(|err| {
                error!(%err, "failed to query app_proxy_settings table");
                Error::FailedToLoadAppProxySettings
            })?
            .iter()
            .map(|row| app_proxy_settings_row(keys.as_ref(), row))
            .collect()
    }

    async fn save_app_proxy_settings(
        &self,
        app: ShortId,
        settings: &AppProxySettings,
    ) -> Result<(), Error> {
        let id = app.to_string();
        let query = if settings.is_empty() {
            sqlx::query("DELETE FROM app_proxy_settings WHERE app_id = ?").bind(app.to_string())
        } else {
            let keys = self.settings_keys().await;
            let json = serde_json::to_string(settings).map_err(|_| Error::FailedToSaveConfig)?;
            let row = oidc_rows::Row {
                table: oidc_rows::APP_PROXY_SETTINGS.name,
                id: &id,
            };
            let json = policy_row_to_store(keys.as_ref(), row, None, &json)?.unwrap_or(json);
            sqlx::query(
                "INSERT INTO app_proxy_settings (app_id, data, updated_at) VALUES (?, ?, ?)
                 ON CONFLICT(app_id) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
            )
            .bind(app.to_string())
            .bind(json)
            .bind(crate::clock::unix_ms() as i64)
        };
        query.execute(&self.pool).await.map_err(|err| {
            error!(%app, %err, "failed to save the proxy settings of an app");
            Error::FailedToSaveConfig
        })?;
        Ok(())
    }

    async fn save_access_lists(&self, lists: &[AccessListEntry]) -> Result<(), Error> {
        let keys = self.settings_keys().await;
        let mut tx = self.begin_save().await?;
        sync_access_lists(&mut tx, keys.as_ref(), lists).await?;
        tx.commit().await.map_err(save_error)
    }

    async fn load_access_lists(&self) -> Vec<AccessListEntry> {
        let keys = self.settings_keys().await;
        load_policy_rows(
            &self.pool,
            keys.as_ref(),
            &oidc_rows::ACCESS_LISTS,
            "SELECT id, data FROM access_lists ORDER BY rowid ASC",
        )
        .await
    }

    async fn save_cert(&self, cert: &Cert) -> Result<(), Error> {
        let cert_dir = self
            .dir
            .join("certs")
            .join(cert.kind.to_string())
            .join(cert.id().to_string());
        fs::create_dir_all(&cert_dir)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        if let Err(err) = persist_cert_data(&self.dir, &self.pool, &cert_dir, cert).await {
            let _ = fs::remove_dir_all(&cert_dir).await;
            return Err(err);
        }
        Ok(())
    }

    async fn delete_cert(&self, id: ShortId) -> Result<(), Error> {
        let row = sqlx::query("SELECT kind, cert_path FROM certificates WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        sqlx::query("DELETE FROM certificates WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        if let Some(r) = row {
            let kind: String = r.get(0);
            let cert_dir = self.dir.join("certs").join(kind).join(id.to_string());
            let _ = fs::remove_dir_all(&cert_dir).await;
        }
        Ok(())
    }

    async fn load_certs(&self) -> Vec<Arc<Cert>> {
        let rows = sqlx::query(
            "SELECT id, kind, cert_path, key_path FROM certificates ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await;
        let mut certs = Vec::new();
        if let Ok(rows) = rows {
            for row in rows {
                let kind_str: String = row.get(1);
                let cert_path_str: String = row.get(2);
                let key_path_opt: Option<String> = row.get(3);
                let kind = match kind_str.as_str() {
                    "client" => CertKind::Client,
                    "root" => CertKind::Root,
                    _ => CertKind::Server,
                };
                let cert_file = self.dir.join(&cert_path_str);
                let chain = fs::read(&cert_file).await.unwrap_or_default();
                let key = match key_path_opt {
                    Some(k) => fs::read(self.dir.join(&k)).await.ok(),
                    None => None,
                };
                if let Ok(cert) = Cert::new(kind, chain, key) {
                    certs.push(Arc::new(cert));
                }
            }
        }
        certs
    }

    async fn save_acme(&self, acme: &AcmeEntry) -> Result<(), Error> {
        self.try_save_acme(acme).await.map_err(|err| {
            error!(id = %acme.id, "failed to save the ACME entry: {err:#}");
            Error::FailedToSaveConfig
        })
    }

    async fn delete_acme(&self, id: ShortId) -> Result<(), Error> {
        sqlx::query("DELETE FROM acme_configs WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_acmes(&self) -> Vec<AcmeEntry> {
        self.try_load_acmes().await.unwrap_or_else(|err| {
            error!("failed to load the ACME entries: {err:#}");
            Vec::new()
        })
    }

    async fn save_dns_credential(
        &self,
        id: ShortId,
        name: &str,
        provider: &DnsProvider,
    ) -> Result<(), Error> {
        let keys = self
            .secret_keys()
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        let stored = StoredDnsCredential::seal(id, name, provider, &keys)
            .map_err(|_| Error::FailedToSaveConfig)?;
        let now = crate::clock::unix_ms() as i64;
        sqlx::query(
            "INSERT INTO dns_credentials (id, name, provider, sealed, created_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, provider = excluded.provider, sealed = excluded.sealed",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(&stored.provider)
        .bind(&stored.sealed)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn delete_dns_credential(&self, id: ShortId) -> Result<(), Error> {
        sqlx::query("DELETE FROM dns_credentials WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_dns_credentials(&self) -> Result<Vec<DnsCredentialInfo>, Error> {
        let rows = sqlx::query("SELECT id, name, provider FROM dns_credentials ORDER BY name ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(|_| Error::FailedToLoadDnsCredentials)?;
        let mut list = Vec::new();
        for r in rows {
            let id_str: String = r.get(0);
            let name: String = r.get(1);
            let provider: String = r.get(2);
            if let Ok(id) = id_str.parse() {
                list.push(DnsCredentialInfo { id, name, provider });
            }
        }
        Ok(list)
    }

    async fn dns_provider_of(&self, id: ShortId) -> Result<Option<DnsProvider>, Error> {
        let row = sqlx::query("SELECT name, provider, sealed FROM dns_credentials WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await
            .map_err(|_| Error::FailedToLoadDnsCredentials)?;
        let Some(r) = row else { return Ok(None) };
        let name: String = r.get(0);
        let provider_name: String = r.get(1);
        let sealed: String = r.get(2);
        let stored = StoredDnsCredential {
            name,
            provider: provider_name,
            sealed,
        };
        let keys = self
            .secret_keys()
            .await
            .map_err(|_| Error::FailedToLoadDnsCredentials)?;
        let provider = stored
            .open(id, &keys)
            .map_err(|_| Error::FailedToLoadDnsCredentials)?;
        Ok(Some(provider))
    }

    async fn add_account(
        &self,
        name: &str,
        password: &str,
        totp: bool,
        role: Role,
    ) -> Result<Account, Error> {
        r3v3rs3_api::auth::validate_username(name)?;
        let mut account =
            account::new_account(password, totp).map_err(|_| Error::FailedToCreateAccount)?;
        account.role = role;
        let keys = self.settings_keys().await;
        account_rows::edit(&self.pool, keys.as_ref(), move |accounts| {
            if let Some(prev) = accounts.get(name) {
                account.credentials_changed_at = account
                    .credentials_changed_at
                    .max(prev.credentials_changed_at);
            }
            accounts.insert(name.to_string(), account.clone());
            Ok((account, true))
        })
        .await
    }

    async fn verify_account(
        &self,
        request: LoginRequest,
        public_url: Option<&PublicUrl>,
    ) -> Result<LoginResponse, Error> {
        // A password sign-in changes no account, and its slow hash must not hold up the writes.
        if matches!(request.method, LoginMethod::Password { .. }) {
            let mut accounts = self.load_accounts().await?;
            let (response, _) = tokio::task::spawn_blocking(move || {
                account::verify_and_update(&mut accounts, request, None)
            })
            .await
            .map_err(|_| Error::InvalidLoginCredentials)??;
            return Ok(response);
        }
        let keys = self.settings_keys().await;
        account_rows::edit(&self.pool, keys.as_ref(), move |accounts| {
            account::verify_and_update(accounts, request, public_url)
        })
        .await
    }

    async fn load_accounts(&self) -> Result<HashMap<String, Account>, Error> {
        let keys = self.settings_keys().await;
        account_rows::load(&self.pool, keys.as_ref()).await
    }

    async fn edit_accounts(&self, edit: AccountEdit<'_>) -> Result<bool, Error> {
        let keys = self.settings_keys().await;
        account_rows::edit(&self.pool, keys.as_ref(), move |accounts| {
            edit(accounts).map(|changed| (changed, changed))
        })
        .await
    }

    async fn save_cdn_ranges(&self, ranges: &CdnRanges) -> Result<(), Error> {
        let path = self.dir.join("cdn-ranges.json");
        let bytes = serde_json::to_vec(ranges).map_err(|_| Error::FailedToSaveConfig)?;
        fs::write(&path, bytes)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_cdn_ranges(&self) -> Option<CdnRanges> {
        let path = self.dir.join("cdn-ranges.json");
        let bytes = fs::read(&path).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn save_app_store(&self, catalog: &StoreCatalog) -> Result<(), Error> {
        let path = self.dir.join("app-store.json");
        let bytes = serde_json::to_vec(catalog).map_err(|_| Error::FailedToSaveConfig)?;
        fs::write(&path, bytes)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_app_store(&self) -> Option<StoreCatalog> {
        let path = self.dir.join("app-store.json");
        let bytes = fs::read(&path).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn save_engines(
        &self,
        catalog: &r3v3rs3_api::platform::EnginesCatalog,
    ) -> Result<(), Error> {
        let path = self.dir.join("engines.json");
        let bytes = serde_json::to_vec(catalog).map_err(|_| Error::FailedToSaveConfig)?;
        fs::write(&path, bytes)
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_engines(&self) -> Option<r3v3rs3_api::platform::EnginesCatalog> {
        let path = self.dir.join("engines.json");
        let bytes = fs::read(&path).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    async fn save_sent_notifications(&self, keys: &HashSet<String>) -> Result<(), Error> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| Error::FailedToSaveConfig)?;
        let now = crate::clock::unix_ms() as i64;
        for key in keys {
            sqlx::query("INSERT OR IGNORE INTO sent_notifications (id, sent_at) VALUES (?, ?)")
                .bind(key)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|_| Error::FailedToSaveConfig)?;
        }
        tx.commit().await.map_err(|_| Error::FailedToSaveConfig)?;
        Ok(())
    }

    async fn load_sent_notifications(&self) -> HashSet<String> {
        let rows = sqlx::query("SELECT id FROM sent_notifications")
            .fetch_all(&self.pool)
            .await;
        match rows {
            Ok(r) => r.into_iter().map(|row| row.get(0)).collect(),
            Err(_) => HashSet::new(),
        }
    }

    fn audit_store(self: Arc<Self>) -> Option<Arc<dyn AuditStore>> {
        Some(Arc::new(crate::audit::SqliteAuditStore::new(
            self.db_path.clone(),
        )))
    }
}

async fn load_json_list<T: DeserializeOwned>(pool: &SqlitePool, query: &'static str) -> Vec<T> {
    load_json_rows(pool, query, |row| row.get(0)).await
}

/// The rows of a table whose JSON can hold OIDC client secrets, with the secrets opened. The
/// query selects the id and the JSON.
async fn load_policy_rows<T: DeserializeOwned>(
    pool: &SqlitePool,
    keys: Option<&ClusterKeys>,
    table: &oidc_rows::Table,
    query: &'static str,
) -> Vec<T> {
    let opened = |stored: &sqlx::sqlite::SqliteRow| {
        let id: String = stored.get(0);
        let row = oidc_rows::Row {
            table: table.name,
            id: &id,
        };
        oidc_rows::opened(keys, row, stored.get(1))
    };
    load_json_rows(pool, query, opened).await
}

/// The JSON that the database gets for a row whose JSON can hold OIDC client secrets. `None`
/// when the stored row already holds these settings.
fn policy_row_to_store(
    keys: Option<&ClusterKeys>,
    row: oidc_rows::Row<'_>,
    stored: Option<&String>,
    json: &str,
) -> Result<Option<String>, Error> {
    if oidc_rows::is_unchanged(keys, row, stored, json) {
        return Ok(None);
    }
    let sealed = oidc_rows::sealed(keys, row, json).map_err(|err| {
        error!(
            table = row.table,
            id = row.id,
            "cannot seal the OIDC client secret: {err:#}"
        );
        Error::FailedToSaveConfig
    })?;
    Ok(Some(sealed))
}

async fn load_json_rows<T: DeserializeOwned>(
    pool: &SqlitePool,
    query: &'static str,
    data_of: impl Fn(&sqlx::sqlite::SqliteRow) -> String,
) -> Vec<T> {
    let rows = sqlx::query(query)
        .fetch_all(pool)
        .await
        .unwrap_or_else(|err| {
            error!(query, %err, "failed to query database for records");
            panic!("failed to execute {query}: {err}");
        });
    rows.into_iter()
        .map(|r| {
            let data = data_of(&r);
            serde_json::from_str(&data).unwrap_or_else(|err| {
                error!(query, %err, "corrupted or forward-incompatible JSON record in database");
                panic!("failed to parse database record for {query}: {err}");
            })
        })
        .collect()
}

async fn fetch_existing_ports(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<HashMap<String, String>, Error> {
    let rows = sqlx::query("SELECT id, data FROM ports")
        .fetch_all(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect())
}

async fn delete_removed_ports(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    existing: &HashMap<String, String>,
    new_ids: &HashSet<String>,
) -> Result<(), Error> {
    for id in existing.keys() {
        if !new_ids.contains(id) {
            sqlx::query("DELETE FROM ports WHERE id = ?")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::FailedToSaveConfig)?;
        }
    }
    Ok(())
}

fn save_error(err: sqlx::Error) -> Error {
    error!(%err, "failed to save the configuration");
    Error::FailedToSaveConfig
}

async fn sync_ports(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    entries: &[PortEntry],
) -> Result<(), Error> {
    let existing = fetch_existing_ports(tx).await?;
    let new_ids: HashSet<String> = entries.iter().map(|e| e.id.to_string()).collect();
    delete_removed_ports(tx, &existing, &new_ids).await?;

    let now = crate::clock::unix_ms() as i64;
    for entry in entries {
        let id = entry.id.to_string();
        let json = serde_json::to_string(entry).map_err(|_| Error::FailedToSaveConfig)?;
        if existing.get(&id).map(String::as_str) == Some(&json) {
            continue;
        }
        sqlx::query(
            "INSERT INTO ports (id, listen_addr, name, data, updated_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET listen_addr = excluded.listen_addr, name = excluded.name, data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(entry.port.listen.to_string())
        .bind(&entry.port.name)
        .bind(json)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    }
    Ok(())
}

async fn fetch_existing_proxies(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<HashMap<String, String>, Error> {
    let rows = sqlx::query("SELECT id, data FROM proxies")
        .fetch_all(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect())
}

async fn delete_removed_proxies(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    existing: &HashMap<String, String>,
    new_ids: &HashSet<String>,
) -> Result<(), Error> {
    for id in existing.keys() {
        if !new_ids.contains(id) {
            sqlx::query("DELETE FROM proxies WHERE id = ?")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::FailedToSaveConfig)?;
        }
    }
    Ok(())
}

async fn sync_proxies(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    keys: Option<&ClusterKeys>,
    proxies: &[ProxyEntry],
) -> Result<(), Error> {
    let existing = fetch_existing_proxies(tx).await?;
    let new_ids: HashSet<String> = proxies.iter().map(|e| e.id.to_string()).collect();
    delete_removed_proxies(tx, &existing, &new_ids).await?;

    let now = crate::clock::unix_ms() as i64;
    for entry in proxies {
        let id = entry.id.to_string();
        let json = serde_json::to_string(entry).map_err(|_| Error::FailedToSaveConfig)?;
        let row = oidc_rows::Row {
            table: oidc_rows::PROXIES.name,
            id: &id,
        };
        let Some(json) = policy_row_to_store(keys, row, existing.get(&id), &json)? else {
            continue;
        };
        sqlx::query(
            "INSERT INTO proxies (id, name, data, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(&entry.proxy.name)
        .bind(json)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    }
    Ok(())
}

async fn fetch_existing_access_lists(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
) -> Result<HashMap<String, String>, Error> {
    let rows = sqlx::query("SELECT id, data FROM access_lists")
        .fetch_all(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect())
}

async fn delete_removed_access_lists(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    existing: &HashMap<String, String>,
    new_ids: &HashSet<String>,
) -> Result<(), Error> {
    for id in existing.keys() {
        if !new_ids.contains(id) {
            sqlx::query("DELETE FROM access_lists WHERE id = ?")
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(|_| Error::FailedToSaveConfig)?;
        }
    }
    Ok(())
}

async fn sync_access_lists(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    keys: Option<&ClusterKeys>,
    lists: &[AccessListEntry],
) -> Result<(), Error> {
    let existing = fetch_existing_access_lists(tx).await?;
    let new_ids: HashSet<String> = lists.iter().map(|e| e.id.to_string()).collect();
    delete_removed_access_lists(tx, &existing, &new_ids).await?;

    let now = crate::clock::unix_ms() as i64;
    for entry in lists {
        let id = entry.id.to_string();
        let json = serde_json::to_string(entry).map_err(|_| Error::FailedToSaveConfig)?;
        let row = oidc_rows::Row {
            table: oidc_rows::ACCESS_LISTS.name,
            id: &id,
        };
        let Some(json) = policy_row_to_store(keys, row, existing.get(&id), &json)? else {
            continue;
        };
        sqlx::query(
            "INSERT INTO access_lists (id, name, data, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(&entry.list.name)
        .bind(json)
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(|_| Error::FailedToSaveConfig)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let rand_hex = hex::encode(rand::random::<[u8; 8]>());
        std::env::temp_dir().join(format!("r3v3rs3-sqlite-{name}-{rand_hex}"))
    }

    async fn check_config_and_ports(storage: &SqliteStorage) -> anyhow::Result<()> {
        let cfg = AppConfig {
            public_url: Some("https://example.com".parse()?),
            ..Default::default()
        };
        storage.save_app_config(&cfg).await?;
        let loaded_cfg = storage.load_app_config().await;
        assert_eq!(loaded_cfg.public_url, cfg.public_url);

        let port_entry = PortEntry::from((
            "p1".parse()?,
            Port {
                active: true,
                name: "http".into(),
                listen: "/ip4/0.0.0.0/tcp/80".parse()?,
                opts: Default::default(),
            },
        ));
        storage
            .save_ports(std::slice::from_ref(&port_entry))
            .await?;
        let ports = storage.load_ports().await;
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].id, port_entry.id);
        Ok(())
    }

    async fn check_proxies_and_accounts(storage: &SqliteStorage) -> anyhow::Result<()> {
        let proxy_entry = ProxyEntry::from((
            "px1".parse()?,
            Proxy {
                active: true,
                name: "web-app".into(),
                ports: vec![],
                kind: r3v3rs3_api::proxy::ProxyKind::Tcp(Default::default()),
            },
        ));
        storage
            .save_proxies(std::slice::from_ref(&proxy_entry))
            .await?;
        let proxies = storage.load_proxies().await;
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].proxy.name, "web-app");

        storage
            .add_account("admin", "super-secret-pass", false, Role::Admin)
            .await?;
        let accounts = storage.load_accounts().await?;
        assert!(accounts.contains_key("admin"));
        let prev_changed = accounts["admin"].credentials_changed_at;
        assert!(prev_changed > 0);

        let login_res = storage
            .verify_account(password_login("admin", "super-secret-pass"), None)
            .await?;
        assert!(matches!(login_res, LoginResponse::Success));

        storage
            .add_account("admin", "new-secret-pass", false, Role::Admin)
            .await?;
        let updated_accounts = storage.load_accounts().await?;
        assert!(updated_accounts["admin"].credentials_changed_at >= prev_changed);

        let old_login = storage
            .verify_account(password_login("admin", "super-secret-pass"), None)
            .await;
        assert!(matches!(old_login, Err(Error::InvalidLoginCredentials)));

        let new_login = storage
            .verify_account(password_login("admin", "new-secret-pass"), None)
            .await?;
        assert!(matches!(new_login, LoginResponse::Success));
        Ok(())
    }

    fn password_login(username: &str, password: &str) -> LoginRequest {
        LoginRequest {
            username: username.into(),
            method: LoginMethod::Password {
                password: password.into(),
            },
        }
    }

    async fn check_dns_and_notifications(storage: &SqliteStorage) -> anyhow::Result<()> {
        let cred_id: ShortId = "dns1".parse()?;
        let provider = DnsProvider::Token(r3v3rs3_api::acme::TokenProvider {
            provider: r3v3rs3_api::acme::TokenApi::Cloudflare,
            api_token: "mock-cf-token".into(),
            api_url: None,
        });
        storage
            .save_dns_credential(cred_id, "mock", &provider)
            .await?;
        let creds = storage.load_dns_credentials().await?;
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].name, "mock");
        let opened_provider = storage.dns_provider_of(cred_id).await?;
        assert!(opened_provider.is_some());

        let notifs = HashSet::from(["alert-1".to_string(), "alert-2".to_string()]);
        storage.save_sent_notifications(&notifs).await?;
        let loaded_notifs = storage.load_sent_notifications().await;
        assert!(loaded_notifs.contains("alert-1"));
        assert!(loaded_notifs.contains("alert-2"));
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_storage_lifecycle() -> anyhow::Result<()> {
        let dir = temp_test_dir("lifecycle");
        let storage = SqliteStorage::open(&dir).await?;
        check_config_and_ports(&storage).await?;
        check_proxies_and_accounts(&storage).await?;
        check_dns_and_notifications(&storage).await?;
        let _ = fs::remove_dir_all(&dir).await;
        Ok(())
    }

    async fn prepare_legacy_files(dir: &Path) -> anyhow::Result<()> {
        let config_toml = "version = \"2.4.3\"\n[telemetry]\n";
        fs::write(dir.join("config.toml"), config_toml).await?;

        let legacy_key = dir.join("platform.key");
        crate::keys::key_file::write_new_key_file(&legacy_key).await?;

        let account = crate::config::account::new_account("admin-pass-123", false)?;
        let accounts = HashMap::from([("operator".to_string(), account)]);
        let doc = toml::to_string(&Versioned {
            version: "2.4.3".into(),
            data: accounts,
        })?;
        super::super::file::write_private(&dir.join("accounts.toml"), doc).await?;
        Ok(())
    }

    async fn verify_migrated_state(dir: &Path, storage: &SqliteStorage) -> anyhow::Result<()> {
        assert!(fs::try_exists(dir.join("r3v3rs3.key")).await?);
        assert!(!fs::try_exists(dir.join("platform.key")).await?);
        assert!(fs::try_exists(dir.join("config.toml.migrated")).await?);
        assert!(fs::try_exists(dir.join("accounts.toml.migrated")).await?);

        let loaded_accs = storage.load_accounts().await?;
        assert!(loaded_accs.contains_key("operator"));
        let resp = storage
            .verify_account(password_login("operator", "admin-pass-123"), None)
            .await?;
        assert!(matches!(resp, LoginResponse::Success));
        Ok(())
    }

    /// The install guide gives the configuration directory the mode `0700`. The database holds
    /// password hashes and sealed secrets, so a local user outside the owner must not read it
    /// or the files that SQLite keeps beside it, also in a directory that an earlier release
    /// created with the default umask (`0755`).
    #[tokio::test]
    async fn the_storage_keeps_its_directory_and_database_owner_only() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_test_dir("modes");
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        let storage = SqliteStorage::open(&dir).await?;
        storage.save_app_config(&AppConfig::default()).await?;

        let mode = |path: &Path| std::fs::metadata(path).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode(&dir)?, 0o700);
        assert_eq!(mode(&dir.join(DATABASE_FILE))?, 0o600);
        let wal = dir.join(format!("{DATABASE_FILE}-wal"));
        assert_eq!(mode(&wal)? & 0o077, 0, "the WAL file is readable by others");
        drop(storage);
        let _ = fs::remove_dir_all(&dir).await;
        Ok(())
    }

    /// An earlier release created the database and its WAL file with the default umask
    /// (`0644`). The first start of this release must close both for other users.
    #[tokio::test]
    async fn a_database_of_an_earlier_release_becomes_owner_only() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_test_dir("old-modes");
        let storage = SqliteStorage::open(&dir).await?;
        storage.pool.close().await;
        drop(storage);
        let db = dir.join(DATABASE_FILE);
        let wal = dir.join(format!("{DATABASE_FILE}-wal"));
        std::fs::write(&wal, b"")?;
        for file in [&db, &wal] {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644))?;
        }

        let storage = SqliteStorage::open(&dir).await?;
        let mode = |path: &Path| std::fs::metadata(path).map(|m| m.permissions().mode() & 0o777);
        let modes = (mode(&db)?, mode(&wal)?);
        drop(storage);
        let _ = fs::remove_dir_all(&dir).await;
        assert_eq!(modes, (0o600, 0o600));
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_migration_from_files() -> anyhow::Result<()> {
        let dir = temp_test_dir("migrate");
        fs::create_dir_all(&dir).await?;
        prepare_legacy_files(&dir).await?;
        let storage = SqliteStorage::open(&dir).await?;
        verify_migrated_state(&dir, &storage).await?;
        let _ = fs::remove_dir_all(&dir).await;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_storage_corrupted_json_handling() -> anyhow::Result<()> {
        let dir = temp_test_dir("corrupted");
        let storage = SqliteStorage::open(&dir).await?;

        sqlx::query(
            "INSERT INTO accounts (username, data, updated_at) VALUES ('bad', '{not-json}', 1)",
        )
        .execute(&storage.pool)
        .await?;
        assert!(matches!(
            storage.load_accounts().await,
            Err(Error::FailedToLoadAccounts)
        ));

        sqlx::query("INSERT INTO ports (id, listen_addr, name, data, updated_at) VALUES ('p_bad', '127.0.0.1:80', 'bad', '{corrupted}', 1)")
            .execute(&storage.pool)
            .await?;
        let res = tokio::spawn({
            let storage = SqliteStorage::open(&dir).await?;
            async move { storage.load_ports().await }
        })
        .await;
        assert!(res.is_err());
        assert!(res.unwrap_err().is_panic());

        let _ = fs::remove_dir_all(&dir).await;
        Ok(())
    }

    fn make_test_port(id: &str, port_num: u16, name: &str) -> PortEntry {
        PortEntry::from((
            id.parse().unwrap(),
            Port {
                active: true,
                name: name.into(),
                listen: format!("/ip4/0.0.0.0/tcp/{port_num}").parse().unwrap(),
                opts: Default::default(),
            },
        ))
    }

    async fn assert_port_updated_at(storage: &SqliteStorage, id: &str, expected: i64) {
        let r = sqlx::query("SELECT updated_at FROM ports WHERE id = ?")
            .bind(id)
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(r.get::<i64, _>(0), expected);
    }

    /// Runs `save` while another connection writes, as the audit log does right after a request.
    async fn save_during_a_write(
        storage: &SqliteStorage,
        save: impl Future<Output = Result<(), Error>>,
    ) -> anyhow::Result<()> {
        let mut other = storage.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut save = std::pin::pin!(save);
        let early = tokio::time::timeout(std::time::Duration::from_millis(500), &mut save).await;
        assert!(early.is_err(), "the save did not wait: {early:?}");
        sqlx::query("INSERT INTO sent_notifications (id, sent_at) VALUES (?, 1)")
            .bind(hex::encode(rand::random::<[u8; 8]>()))
            .execute(&mut *other)
            .await?;
        other.commit().await?;
        Ok(save.await?)
    }

    /// SQLite has one writer at a time. A change that an administrator saves while another part
    /// of the server writes must wait for its turn and must not fail.
    #[tokio::test]
    async fn a_save_waits_for_another_writer() -> anyhow::Result<()> {
        let dir = temp_test_dir("busy");
        let storage = SqliteStorage::open(&dir).await?;
        let port = make_test_port("p1", 80, "http");
        let proxy = ProxyEntry::from((
            "px1".parse()?,
            Proxy {
                active: true,
                name: "web".into(),
                ports: vec![],
                kind: r3v3rs3_api::proxy::ProxyKind::Tcp(Default::default()),
            },
        ));
        let list = AccessListEntry::from((
            "al1".parse()?,
            AccessList {
                name: "office".into(),
                ..Default::default()
            },
        ));

        save_during_a_write(&storage, storage.save_ports(std::slice::from_ref(&port))).await?;
        save_during_a_write(&storage, storage.save_proxies(std::slice::from_ref(&proxy))).await?;
        save_during_a_write(
            &storage,
            storage.save_access_lists(std::slice::from_ref(&list)),
        )
        .await?;

        assert_eq!(storage.load_ports().await, [port]);
        assert_eq!(storage.load_proxies().await, [proxy]);
        assert_eq!(storage.load_access_lists().await, [list]);
        fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_granular_save_preserves_updated_at_and_deletes_removed() -> anyhow::Result<()> {
        let dir = temp_test_dir("granular");
        let storage = SqliteStorage::open(&dir).await?;

        let p1 = make_test_port("p1", 80, "http");
        let p2 = make_test_port("p2", 443, "https");

        let initial_ts: i64 = 1_000_000;
        let p1_json = serde_json::to_string(&p1)?;
        sqlx::query("INSERT INTO ports (id, listen_addr, name, data, updated_at) VALUES ('p1', '/ip4/0.0.0.0/tcp/80', 'http', ?, ?)")
            .bind(&p1_json)
            .bind(initial_ts)
            .execute(&storage.pool)
            .await?;

        storage.save_ports(&[p1.clone(), p2.clone()]).await?;
        assert_port_updated_at(&storage, "p1", initial_ts).await;

        let r2 = sqlx::query("SELECT updated_at FROM ports WHERE id = 'p2'")
            .fetch_one(&storage.pool)
            .await?;
        assert!(r2.get::<i64, _>(0) > initial_ts);

        storage.save_ports(std::slice::from_ref(&p2)).await?;
        let remaining = storage.load_ports().await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, p2.id);

        let _ = fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
