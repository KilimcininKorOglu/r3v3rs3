//! The ACME entries in the database. An entry holds the private key of its ACME account and can
//! hold the credentials of a DNS provider, so the whole entry is sealed with the key file of the
//! config directory. Releases up to 3.10.2 stored the entries as plain text.

use crate::certs::acme::AcmeEntry;
use crate::keys::crypto::ClusterKeys;
use anyhow::Context as _;
use sqlx::{SqliteExecutor, SqlitePool};
use std::path::Path;
use tokio::fs;
use tracing::{error, info};

/// The legacy file that the migration of an older release left behind, with the entries as plain
/// text.
pub(super) const MIGRATED_FILE: &str = "acme.toml.migrated";

/// The id and the stored value of an entry.
pub(super) type StoredRow = (String, String);

/// The associated data that binds a sealed entry to its id.
fn kv_key(id: &str) -> String {
    format!("acme-config/{id}")
}

/// Whether a stored value is the JSON of an older release. Base64 never holds a brace.
fn is_plain(data: &str) -> bool {
    data.starts_with('{')
}

fn open_entry(keys: &ClusterKeys, id: &str, data: &str) -> anyhow::Result<AcmeEntry> {
    let json = keys.open_text(&kv_key(id), data)?;
    // The message of the parser can quote a value of the entry, so it stays out of the error.
    serde_json::from_slice(&json).map_err(|err| {
        anyhow::anyhow!(
            "invalid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })
}

/// Seals a stored value with the primary key again. A value of an older release is sealed for the
/// first time.
pub fn reseal(keys: &ClusterKeys, id: &str, data: &str) -> anyhow::Result<String> {
    if is_plain(data) {
        return keys.seal_text(&kv_key(id), data.as_bytes());
    }
    let json = keys.open_text(&kv_key(id), data)?;
    keys.seal_text(&kv_key(id), &json)
}

pub(super) async fn save(
    pool: &SqlitePool,
    keys: &ClusterKeys,
    entry: &AcmeEntry,
) -> anyhow::Result<()> {
    let id = entry.id.to_string();
    let sealed = keys.seal_text(&kv_key(&id), &serde_json::to_vec(entry)?)?;
    let domain = entry.acme.identifiers.first().map(ToString::to_string);
    sqlx::query(
        "INSERT INTO acme_configs (id, domain, data, updated_at) VALUES (?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET domain = excluded.domain, data = excluded.data, updated_at = excluded.updated_at",
    )
    .bind(id)
    .bind(domain.unwrap_or_default())
    .bind(sealed)
    .bind(crate::clock::unix_ms() as i64)
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn sealed_rows(pool: &SqlitePool) -> sqlx::Result<Vec<StoredRow>> {
    sqlx::query_as("SELECT id, data FROM acme_configs ORDER BY rowid ASC")
        .fetch_all(pool)
        .await
}

/// The entries that open. The server serves its ports without an entry that does not open, and the
/// entry stays in the database.
pub(super) fn open_rows(keys: &ClusterKeys, rows: Vec<StoredRow>) -> Vec<AcmeEntry> {
    let mut entries = Vec::with_capacity(rows.len());
    for (id, data) in rows {
        match open_entry(keys, &id, &data) {
            Ok(entry) => entries.push(entry),
            Err(err) => error!(%id, "cannot open the ACME entry: {err:#}"),
        }
    }
    entries
}

async fn plain_rows(executor: impl SqliteExecutor<'_>) -> sqlx::Result<Vec<StoredRow>> {
    sqlx::query_as("SELECT id, data FROM acme_configs WHERE data LIKE '{%'")
        .fetch_all(executor)
        .await
}

/// Seals the entries that an older release stored as plain text.
pub(super) async fn seal_plain_rows(pool: &SqlitePool, keys: &ClusterKeys) -> anyhow::Result<()> {
    if plain_rows(pool).await?.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let rows = plain_rows(&mut *tx).await?;
    for (id, data) in &rows {
        sqlx::query("UPDATE acme_configs SET data = ? WHERE id = ?")
            .bind(reseal(keys, id, data)?)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    // The file still holds the plain text in its free space until `remove_plain_text` ran.
    sqlx::query("PRAGMA user_version = 0")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    info!(count = rows.len(), "sealed the ACME entries");
    Ok(())
}

/// Removes the plain text that an older release left in the free space of the database file, in
/// its WAL and in the migrated legacy file. `user_version` records the end, so an interrupted
/// removal runs again at the next start.
pub(super) async fn remove_plain_text(dir: &Path, pool: &SqlitePool) -> anyhow::Result<()> {
    let migrated = dir.join(MIGRATED_FILE);
    let has_file = fs::try_exists(&migrated).await?;
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await?;
    if version > 0 && !has_file {
        return Ok(());
    }
    rewrite_database(pool).await?;
    // The checkpoint wrote the sealed entries to the disk, so the file is no longer needed.
    if has_file {
        fs::remove_file(&migrated)
            .await
            .with_context(|| format!("failed to delete {}", migrated.display()))?;
    }
    sqlx::query("PRAGMA user_version = 1").execute(pool).await?;
    Ok(())
}

/// Writes the database file again without its free space, and empties the WAL.
async fn rewrite_database(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query("VACUUM").execute(pool).await?;
    let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(pool)
        .await?;
    anyhow::ensure!(busy == 0, "another connection uses the database");
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The requirement: a copy of the database file gives nobody the private key of an ACME
    //! account or the credentials of a DNS provider without the key file of the config directory.

    use crate::certs::acme::AcmeEntry;
    use crate::config::sqlite::SqliteStorage;
    use crate::config::storage::Storage as _;
    use crate::config::{DATABASE_FILE, KEY_FILE};
    use crate::keys::key_file::write_new_key_file;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use r3v3rs3_api::error::Error;
    use serde_json::{Value, json};
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool};
    use std::path::PathBuf;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> anyhow::Result<Self> {
            let unique = hex::encode(rand::random::<[u8; 8]>());
            let dir = std::env::temp_dir().join(format!("r3v3rs3-acme-{name}-{unique}"));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }

        /// The bytes that a copy of the database holds, with the changes in its WAL.
        fn database_bytes(&self) -> anyhow::Result<Vec<u8>> {
            let mut bytes = std::fs::read(self.path(DATABASE_FILE))?;
            let wal = self.path(&format!("{DATABASE_FILE}-wal"));
            if wal.exists() {
                bytes.extend(std::fs::read(wal)?);
            }
            Ok(bytes)
        }

        fn database_holds(&self, text: &str) -> anyhow::Result<bool> {
            let bytes = self.database_bytes()?;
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

    /// The JSON of an entry in the format that release 3.10.2 stored as plain text.
    fn entry_json(id: &str, token: &str) -> anyhow::Result<Value> {
        let key = rcgen::KeyPair::generate()?;
        Ok(json!({
            "id": id,
            "provider": "Let's Encrypt",
            "renewal_days": 60,
            "identifiers": ["*.example.com"],
            "challenge_type": "dns-01",
            "dns_provider": { "provider": "cloudflare", "api_token": token },
            "account": {
                "id": "https://acme.example/acct/1",
                "key_pkcs8": URL_SAFE_NO_PAD.encode(key.serialize_der()),
                "directory": "https://acme.example/directory",
            },
        }))
    }

    fn token_of(entry: &Value) -> &str {
        entry["dns_provider"]["api_token"].as_str().unwrap()
    }

    fn account_key_of(entry: &Value) -> &str {
        entry["account"]["key_pkcs8"].as_str().unwrap()
    }

    async fn save(storage: &SqliteStorage, entry: &Value) -> anyhow::Result<()> {
        let entry: AcmeEntry = serde_json::from_value(entry.clone())?;
        Ok(storage.save_acme(&entry).await?)
    }

    /// The token and the account key of every entry that the storage loads.
    async fn loaded_secrets(storage: &SqliteStorage) -> anyhow::Result<Vec<(String, String)>> {
        let mut secrets = Vec::new();
        for entry in storage.load_acmes().await {
            secrets.push(secrets_of(&serde_json::to_value(&entry)?));
        }
        Ok(secrets)
    }

    fn secrets_of(entry: &Value) -> (String, String) {
        (token_of(entry).into(), account_key_of(entry).into())
    }

    async fn stored_rows(pool: &SqlitePool) -> anyhow::Result<Vec<(String, String)>> {
        let query = "SELECT id, data FROM acme_configs ORDER BY rowid";
        Ok(sqlx::query_as(query).fetch_all(pool).await?)
    }

    async fn connect(dir: &TestDir) -> anyhow::Result<SqlitePool> {
        let options = SqliteConnectOptions::new()
            .filename(dir.path(DATABASE_FILE))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        Ok(SqlitePool::connect_with(options).await?)
    }

    async fn insert_plain(pool: &SqlitePool, entry: &Value) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO acme_configs (id, domain, data, updated_at) VALUES (?, ?, ?, 1)")
            .bind(entry["id"].as_str())
            .bind("*.example.com")
            .bind(entry.to_string())
            .execute(pool)
            .await?;
        Ok(())
    }

    /// Creates the state that release 3.10.2 leaves: the entries as plain text, the plain text of
    /// `deleted` in the free space of the file, and the legacy file of an older release.
    async fn old_state(dir: &TestDir, entries: &[&Value], deleted: &Value) -> anyhow::Result<()> {
        write_new_key_file(&dir.path(KEY_FILE)).await?;
        let pool = connect(dir).await?;
        sqlx::query(
            "CREATE TABLE acme_configs (
                id         TEXT PRIMARY KEY,
                domain     TEXT NOT NULL,
                data       TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        insert_plain(&pool, deleted).await?;
        for entry in entries {
            insert_plain(&pool, entry).await?;
        }
        sqlx::query("DELETE FROM acme_configs WHERE id = ?")
            .bind(deleted["id"].as_str())
            .execute(&pool)
            .await?;
        pool.close().await;
        std::fs::write(dir.path("acme.toml.migrated"), deleted.to_string())?;
        assert!(
            dir.database_holds(token_of(deleted))?,
            "the test needs a deleted token in the free space of the file"
        );
        Ok(())
    }

    fn assert_no_secrets(dir: &TestDir, entries: &[&Value]) -> anyhow::Result<()> {
        for entry in entries {
            let id = &entry["id"];
            assert!(!dir.database_holds(token_of(entry))?, "the token of {id}");
            assert!(
                !dir.database_holds(account_key_of(entry))?,
                "the account key of {id}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_database_copy_holds_no_acme_secret() -> anyhow::Result<()> {
        let dir = TestDir::new("copy")?;
        let entry = entry_json("acme1", "saved-dns-token-0001")?;
        let storage = SqliteStorage::open(&dir.0).await?;
        save(&storage, &entry).await?;

        assert_no_secrets(&dir, &[&entry])?;
        assert_eq!(loaded_secrets(&storage).await?, [secrets_of(&entry)]);
        storage.pool().close().await;
        Ok(())
    }

    #[tokio::test]
    async fn an_update_removes_the_plain_text_of_the_old_release() -> anyhow::Result<()> {
        let dir = TestDir::new("update")?;
        let first = entry_json("acme1", "first-dns-token-0001")?;
        let second = entry_json("acme2", "second-dns-token-0002")?;
        let deleted = entry_json("acme0", "deleted-dns-token-0000")?;
        old_state(&dir, &[&first, &second], &deleted).await?;

        let storage = SqliteStorage::open(&dir.0).await?;
        let expected = [secrets_of(&first), secrets_of(&second)];
        assert_eq!(loaded_secrets(&storage).await?, expected);
        assert_no_secrets(&dir, &[&first, &second, &deleted])?;
        assert!(!dir.path("acme.toml.migrated").exists());
        storage.pool().close().await;
        Ok(())
    }

    /// Opens the storage while a reader keeps the old pages of the database in use, so the start
    /// cannot remove the secret of `deleted` from them.
    async fn open_beside_a_reader(dir: &TestDir, deleted: &Value) -> anyhow::Result<SqliteStorage> {
        let reader = connect(dir).await?;
        let mut read = reader.begin().await?;
        sqlx::query("SELECT id FROM acme_configs")
            .fetch_all(&mut *read)
            .await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        assert!(
            dir.database_holds(token_of(deleted))?,
            "the test needs a removal that the reader interrupts"
        );
        read.rollback().await?;
        reader.close().await;
        Ok(storage)
    }

    #[tokio::test]
    async fn the_next_start_finishes_an_interrupted_removal() -> anyhow::Result<()> {
        let dir = TestDir::new("interrupted")?;
        let entry = entry_json("acme1", "stored-dns-token-0001")?;
        let deleted = entry_json("acme0", "deleted-dns-token-0000")?;
        old_state(&dir, &[&entry], &deleted).await?;

        let running = open_beside_a_reader(&dir, &deleted).await?;
        assert_eq!(loaded_secrets(&running).await?, [secrets_of(&entry)]);

        let next = SqliteStorage::open(&dir.0).await?;
        assert_no_secrets(&dir, &[&entry, &deleted])?;
        assert_eq!(loaded_secrets(&next).await?, [secrets_of(&entry)]);
        next.pool().close().await;
        running.pool().close().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_legacy_acme_file_leaves_no_plain_text() -> anyhow::Result<()> {
        let dir = TestDir::new("legacy")?;
        let entry = entry_json("acme1", "legacy-dns-token-0001")?;
        let text = format!(
            r#"version = "2.4.3"

[acme1]
provider = "Let's Encrypt"
renewal_days = 60
identifiers = ["*.example.com"]
challenge_type = "dns-01"

[acme1.dns_provider]
provider = "cloudflare"
api_token = "{}"

[acme1.account]
id = "https://acme.example/acct/1"
key_pkcs8 = "{}"
directory = "https://acme.example/directory"
"#,
            token_of(&entry),
            account_key_of(&entry)
        );
        std::fs::write(dir.path("acme.toml"), text)?;

        let storage = SqliteStorage::open(&dir.0).await?;
        assert_eq!(loaded_secrets(&storage).await?, [secrets_of(&entry)]);
        assert_no_secrets(&dir, &[&entry])?;
        assert!(!dir.path("acme.toml").exists());
        assert!(!dir.path("acme.toml.migrated").exists());
        storage.pool().close().await;
        Ok(())
    }

    /// Somebody who can write the database but has no key file must not move the account of one
    /// entry to another entry.
    #[tokio::test]
    async fn a_value_copied_to_another_entry_does_not_load() -> anyhow::Result<()> {
        let dir = TestDir::new("swap")?;
        let first = entry_json("acme1", "first-dns-token-0001")?;
        let second = entry_json("acme2", "second-dns-token-0002")?;
        let storage = SqliteStorage::open(&dir.0).await?;
        save(&storage, &first).await?;
        save(&storage, &second).await?;
        sqlx::query(
            "UPDATE acme_configs SET data = (SELECT data FROM acme_configs WHERE id = 'acme1')
             WHERE id = 'acme2'",
        )
        .execute(storage.pool())
        .await?;

        assert_eq!(loaded_secrets(&storage).await?, [secrets_of(&first)]);
        storage.pool().close().await;
        Ok(())
    }

    #[tokio::test]
    async fn nothing_is_stored_without_a_readable_key() -> anyhow::Result<()> {
        let dir = TestDir::new("bad-key")?;
        let entry = entry_json("acme1", "stored-dns-token-0001")?;
        let deleted = entry_json("acme0", "deleted-dns-token-0000")?;
        old_state(&dir, &[&entry], &deleted).await?;
        std::fs::write(dir.path(KEY_FILE), "damaged\n")?;

        let storage = SqliteStorage::open(&dir.0).await?;
        let before = stored_rows(storage.pool()).await?;
        let new: AcmeEntry = serde_json::from_value(entry_json("acme2", "new-dns-token-0002")?)?;
        let refused = storage.save_acme(&new).await;
        assert!(
            matches!(refused, Err(Error::FailedToSaveConfig)),
            "{refused:?}"
        );
        assert_eq!(stored_rows(storage.pool()).await?, before);
        assert_eq!(before, [("acme1".to_string(), entry.to_string())]);
        assert!(dir.path("acme.toml.migrated").exists());
        storage.pool().close().await;
        Ok(())
    }
}
