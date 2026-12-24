//! The secrets of the server settings in the database: the token of the notification webhook, the
//! MaxMind license key and the etcd password. The settings row stays plain JSON without them, so
//! the server reads its settings without the key file. Each secret is sealed with the key file of
//! the config directory. Releases up to 3.10.2 stored the secrets in the settings row.

use crate::keys::crypto::ClusterKeys;
use anyhow::Context as _;
use serde_json::{Map, Value};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::HashMap;
use tracing::{error, info};

/// The JSON pointers of the secrets in the settings.
const SECRET_PATHS: [&str; 3] = [
    "/notifications/webhook/token",
    "/geoip/license_key",
    "/discovery/etcd/password",
];

/// The associated data that binds a sealed secret to its place in the settings.
fn kv_key(path: &str) -> String {
    format!("server-config{path}")
}

fn field_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The JSON object that holds the secret of `path`.
fn holder<'a>(config: &'a mut Value, path: &str) -> Option<&'a mut Map<String, Value>> {
    let (parent, _) = path.rsplit_once('/')?;
    config.pointer_mut(parent)?.as_object_mut()
}

/// Takes the secrets out of the settings.
fn take_secrets(config: &mut Value) -> HashMap<&'static str, String> {
    let mut secrets = HashMap::new();
    for path in SECRET_PATHS {
        let removed = holder(config, path).and_then(|map| map.remove(field_name(path)));
        if let Some(Value::String(secret)) = removed {
            secrets.insert(path, secret);
        }
    }
    secrets
}

fn holds_secrets(config: &Value) -> bool {
    SECRET_PATHS
        .iter()
        .any(|path| config.pointer(path).is_some_and(Value::is_string))
}

/// The settings row as it is stored.
async fn stored_row(conn: &mut SqliteConnection) -> anyhow::Result<Option<Value>> {
    let data: Option<String> = sqlx::query_scalar("SELECT data FROM server_config WHERE id = 1")
        .fetch_optional(&mut *conn)
        .await?;
    let Some(data) = data else {
        return Ok(None);
    };
    // The message of the parser can quote a secret of an older release, so it stays out of the
    // error.
    let config = serde_json::from_str(&data).map_err(|err| {
        anyhow::anyhow!(
            "the stored server settings are invalid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })?;
    Ok(Some(config))
}

async fn stored_secret(conn: &mut SqliteConnection, path: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT sealed FROM server_config_secrets WHERE path = ?")
        .bind(path)
        .fetch_optional(&mut *conn)
        .await
}

fn open_secret(keys: Option<&ClusterKeys>, path: &str, sealed: &str) -> anyhow::Result<String> {
    let keys = keys.context("the encryption key is not readable")?;
    let secret = keys.open_text(&kv_key(path), sealed)?;
    String::from_utf8(secret).context("the secret is not text")
}

/// Seals a stored secret with the primary key again.
pub fn reseal(keys: &ClusterKeys, path: &str, sealed: &str) -> anyhow::Result<String> {
    keys.seal_text(&kv_key(path), &keys.open_text(&kv_key(path), sealed)?)
}

/// The settings with their secrets. A secret that no key opens is left out and stays stored. A
/// secret that an older release left in the settings row wins, because that release wrote it last.
pub(super) async fn read(
    conn: &mut SqliteConnection,
    keys: Option<&ClusterKeys>,
) -> anyhow::Result<Option<Value>> {
    let Some(mut config) = stored_row(conn).await? else {
        return Ok(None);
    };
    for path in SECRET_PATHS {
        let Some(sealed) = stored_secret(conn, path).await? else {
            continue;
        };
        match open_secret(keys, path, &sealed) {
            Ok(secret) => put_secret(&mut config, path, secret),
            Err(err) => error!(path, "cannot open a secret of the server settings: {err:#}"),
        }
    }
    Ok(Some(config))
}

fn put_secret(config: &mut Value, path: &str, secret: String) {
    if let Some(map) = holder(config, path) {
        map.entry(field_name(path)).or_insert(Value::String(secret));
    }
}

/// Writes the settings row without the secrets and seals each secret. The caller holds the
/// transaction.
pub(super) async fn write(
    conn: &mut SqliteConnection,
    keys: Option<&ClusterKeys>,
    config: &Value,
) -> anyhow::Result<()> {
    let mut plain = config.clone();
    let secrets = take_secrets(&mut plain);
    sqlx::query(
        "INSERT INTO server_config (id, data, updated_at) VALUES (1, ?, ?)
         ON CONFLICT(id) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
    )
    .bind(plain.to_string())
    .bind(crate::clock::unix_ms() as i64)
    .execute(&mut *conn)
    .await?;
    for path in SECRET_PATHS {
        match secrets.get(path) {
            Some(secret) => store_secret(conn, keys, path, secret).await?,
            None => remove_secret(conn, keys, path).await?,
        }
    }
    Ok(())
}

async fn store_secret(
    conn: &mut SqliteConnection,
    keys: Option<&ClusterKeys>,
    path: &str,
    secret: &str,
) -> anyhow::Result<()> {
    let keys = keys.context("the encryption key is not readable, so no secret can be saved")?;
    let sealed = keys.seal_text(&kv_key(path), secret.as_bytes())?;
    sqlx::query(
        "INSERT INTO server_config_secrets (path, sealed) VALUES (?, ?)
         ON CONFLICT(path) DO UPDATE SET sealed = excluded.sealed",
    )
    .bind(path)
    .bind(sealed)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Deletes the stored secret that the settings no longer hold. A secret that no key opens stays:
/// the settings in memory never held it, so its absence there is no removal.
async fn remove_secret(
    conn: &mut SqliteConnection,
    keys: Option<&ClusterKeys>,
    path: &str,
) -> anyhow::Result<()> {
    let Some(sealed) = stored_secret(conn, path).await? else {
        return Ok(());
    };
    if open_secret(keys, path, &sealed).is_ok() {
        sqlx::query("DELETE FROM server_config_secrets WHERE path = ?")
            .bind(path)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Seals the secrets that an older release stored in the settings row.
pub(super) async fn seal_plain_secrets(
    pool: &SqlitePool,
    keys: &ClusterKeys,
) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    let is_plain = stored_row(&mut conn)
        .await?
        .as_ref()
        .is_some_and(holds_secrets);
    drop(conn);
    if !is_plain {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(config) = read(&mut tx, Some(keys)).await? {
        write(&mut tx, Some(keys), &config).await?;
    }
    // The file still holds the plain text in its free space until `acme_rows::remove_plain_text`
    // ran.
    sqlx::query("PRAGMA user_version = 0")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    info!("sealed the secrets of the server settings");
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The requirement: a copy of the database file gives nobody the token of the notification
    //! webhook, the MaxMind license key or the etcd password without the key file of the config
    //! directory (OWASP A02, cryptographic failures: sensitive data in plain text at rest).

    use crate::config::sqlite::SqliteStorage;
    use crate::config::storage::Storage as _;
    use crate::config::{DATABASE_FILE, KEY_FILE};
    use crate::keys::key_file::write_new_key_file;
    use r3v3rs3_api::app::AppConfig;
    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool};
    use std::path::PathBuf;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> anyhow::Result<Self> {
            let unique = hex::encode(rand::random::<[u8; 8]>());
            let dir = std::env::temp_dir().join(format!("r3v3rs3-settings-{name}-{unique}"));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// Whether a copy of the database, with the changes in its WAL, holds the text.
        fn database_holds(&self, text: &str) -> anyhow::Result<bool> {
            let mut bytes = std::fs::read(self.path(DATABASE_FILE))?;
            let wal = self.path(&format!("{DATABASE_FILE}-wal"));
            if wal.exists() {
                bytes.extend(std::fs::read(wal)?);
            }
            Ok(bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes()))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("failed to delete {}: {err}", self.0.display());
            }
        }
    }

    const SECRETS: [&str; 3] = [
        "hook-bearer-value-0001",
        "maxmind-license-value-0001",
        "etcd-password-value-0001",
    ];

    /// Settings with the three secrets and one setting that is no secret.
    fn settings(secrets: [&str; 3]) -> anyhow::Result<AppConfig> {
        let mut config = AppConfig {
            public_url: Some("https://panel.example.com".parse()?),
            ..Default::default()
        };
        config.notifications.webhook = Some(serde_json::from_value(json!({
            "url": "https://hooks.example.com/r3v3rs3",
            "token": secrets[0],
        }))?);
        config.geoip.license_key = Some(secrets[1].into());
        config.discovery.etcd.password = Some(secrets[2].into());
        Ok(config)
    }

    fn assert_no_secrets(dir: &TestDir, secrets: [&str; 3]) -> anyhow::Result<()> {
        for secret in secrets {
            assert!(!dir.database_holds(secret)?, "{secret}");
        }
        Ok(())
    }

    async fn sealed_rows(pool: &SqlitePool) -> anyhow::Result<Vec<(String, String)>> {
        let query = "SELECT path, sealed FROM server_config_secrets ORDER BY path";
        Ok(sqlx::query_as(query).fetch_all(pool).await?)
    }

    /// Replaces the key file with a key that opens no stored secret.
    async fn lose_the_key(dir: &TestDir) -> anyhow::Result<()> {
        std::fs::remove_file(dir.path(KEY_FILE))?;
        write_new_key_file(&dir.path(KEY_FILE)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_database_copy_holds_no_secret_of_the_settings() -> anyhow::Result<()> {
        let dir = TestDir::new("copy")?;
        let config = settings(SECRETS)?;
        let storage = SqliteStorage::open(&dir.0).await?;
        storage.save_app_config(&config).await?;

        assert_no_secrets(&dir, SECRETS)?;
        assert!(dir.database_holds("panel.example.com")?);
        assert_eq!(storage.load_app_config().await, config);
        storage.pool().close().await;

        let restarted = SqliteStorage::open(&dir.0).await?;
        assert_eq!(restarted.load_app_config().await, config);
        Ok(())
    }

    /// Creates the state that release 3.10.2 leaves after it sealed its ACME entries: the settings
    /// row with the secrets as plain text, and `user_version` 1.
    async fn old_state(dir: &TestDir, config: &AppConfig) -> anyhow::Result<()> {
        write_new_key_file(&dir.path(KEY_FILE)).await?;
        let options = SqliteConnectOptions::new()
            .filename(dir.path(DATABASE_FILE))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        let pool = SqlitePool::connect_with(options).await?;
        sqlx::query(
            "CREATE TABLE server_config (
                id         INTEGER PRIMARY KEY CHECK (id = 1),
                data       TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO server_config (id, data, updated_at) VALUES (1, ?, 1)")
            .bind(serde_json::to_string(config)?)
            .execute(&pool)
            .await?;
        sqlx::query("PRAGMA user_version = 1")
            .execute(&pool)
            .await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn the_secrets_of_an_older_release_are_sealed_at_the_start() -> anyhow::Result<()> {
        let dir = TestDir::new("old")?;
        let config = settings(SECRETS)?;
        old_state(&dir, &config).await?;
        assert!(
            dir.database_holds(SECRETS[0])?,
            "the test needs a plain row"
        );

        let storage = SqliteStorage::open(&dir.0).await?;

        assert_no_secrets(&dir, SECRETS)?;
        assert_eq!(storage.load_app_config().await, config);
        Ok(())
    }

    /// Saves the settings, then replaces the key file. Returns the sealed secrets as stored.
    async fn save_and_lose_the_key(
        dir: &TestDir,
        config: &AppConfig,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let storage = SqliteStorage::open(&dir.0).await?;
        storage.save_app_config(config).await?;
        let sealed = sealed_rows(storage.pool()).await?;
        assert_eq!(sealed.len(), 3);
        storage.pool().close().await;
        lose_the_key(dir).await?;
        Ok(sealed)
    }

    /// A key file that opens no stored secret must not cost the other settings, and a save of
    /// the settings in that state must not delete the secrets that the lost key still opens.
    #[tokio::test]
    async fn a_secret_that_no_key_opens_stays_stored() -> anyhow::Result<()> {
        let dir = TestDir::new("lost")?;
        let config = settings(SECRETS)?;
        let sealed = save_and_lose_the_key(&dir, &config).await?;

        let storage = SqliteStorage::open(&dir.0).await?;
        let mut loaded = storage.load_app_config().await;
        assert_eq!(loaded.public_url, config.public_url);
        assert_eq!(loaded.geoip.license_key, None);
        assert_eq!(loaded.discovery.etcd.password, None);
        assert_eq!(loaded.notifications.webhook.as_ref().unwrap().token, None);

        loaded.public_url = Some("https://other.example.com".parse()?);
        storage.save_app_config(&loaded).await?;
        assert_eq!(sealed_rows(storage.pool()).await?, sealed);

        loaded.geoip.license_key = Some("maxmind-license-value-0002".into());
        storage.save_app_config(&loaded).await?;
        let stored = sealed_rows(storage.pool()).await?;
        assert_eq!(stored.len(), 3);
        let unchanged = stored.iter().filter(|row| sealed.contains(row)).count();
        assert_eq!(unchanged, 2);
        assert_eq!(storage.load_app_config().await, loaded);
        Ok(())
    }

    #[tokio::test]
    async fn a_removed_secret_leaves_the_database() -> anyhow::Result<()> {
        let dir = TestDir::new("removed")?;
        let mut config = settings(SECRETS)?;
        let storage = SqliteStorage::open(&dir.0).await?;
        storage.save_app_config(&config).await?;
        assert_eq!(sealed_rows(storage.pool()).await?.len(), 3);

        config.geoip.license_key = None;
        config.notifications.webhook = None;
        storage.save_app_config(&config).await?;

        let paths: Vec<String> = sealed_rows(storage.pool())
            .await?
            .into_iter()
            .map(|row| row.0)
            .collect();
        assert_eq!(paths, ["/discovery/etcd/password"]);
        assert_eq!(storage.load_app_config().await, config);
        Ok(())
    }
}
