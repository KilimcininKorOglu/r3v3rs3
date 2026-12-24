//! The accounts in the database. The server, a sign-in at a proxy and `add-user`, which is another
//! process, change them at the same time.
//!
//! The TOTP seed of an account is sealed with the key file of the config directory, so a copy of
//! the database alone gives nobody the second factor. Releases up to 3.10.2 stored the seed as
//! plain text.

use crate::keys::crypto::ClusterKeys;
use anyhow::Context as _;
use r3v3rs3_api::auth::Account;
use r3v3rs3_api::error::Error;
use sqlx::{SqliteConnection, SqliteExecutor, SqlitePool};
use std::collections::HashMap;
use tracing::{error, info};

/// Every account by its user name.
type Accounts = HashMap<String, Account>;

/// The JSON of every account by its user name.
type StoredRows = HashMap<String, String>;

/// Marks a sealed TOTP seed. Base32 has no colon, so an older release refuses the value at the
/// TOTP step and does not sign the account in without its second factor.
const SEALED: &str = "sealed:";

/// The associated data that binds a sealed seed to its account.
fn kv_key(username: &str) -> String {
    format!("account/{username}/totp")
}

/// The seed as the database holds it. A seed that did not open is still sealed and stays as it is.
fn sealed_seed(keys: Option<&ClusterKeys>, username: &str, seed: &str) -> anyhow::Result<String> {
    if seed.starts_with(SEALED) {
        return Ok(seed.to_string());
    }
    let keys = keys.context("the encryption key is not readable")?;
    let sealed = keys.seal_text(&kv_key(username), seed.as_bytes())?;
    Ok(format!("{SEALED}{sealed}"))
}

/// The seed that the sign-in checks. A seed of an older release is plain text.
fn opened_seed(keys: Option<&ClusterKeys>, username: &str, seed: &str) -> anyhow::Result<String> {
    let Some(sealed) = seed.strip_prefix(SEALED) else {
        return Ok(seed.to_string());
    };
    let keys = keys.context("the encryption key is not readable")?;
    let seed = keys.open_text(&kv_key(username), sealed)?;
    String::from_utf8(seed).context("the seed is not text")
}

/// Opens the TOTP seed of an account. A seed that does not open stays sealed: the account then
/// fails its TOTP step, and a save writes the stored value back.
fn open_seed(keys: Option<&ClusterKeys>, username: &str, account: &mut Account) {
    let Some(seed) = &account.totp else {
        return;
    };
    match opened_seed(keys, username, seed) {
        Ok(seed) => account.totp = Some(seed),
        Err(err) => error!(%username, "cannot open the TOTP seed of the account: {err:#}"),
    }
}

/// The JSON of an account as the database holds it, with its TOTP seed sealed.
fn stored_json(
    keys: Option<&ClusterKeys>,
    username: &str,
    account: &Account,
) -> anyhow::Result<String> {
    let mut account = account.clone();
    if let Some(seed) = &account.totp {
        account.totp = Some(sealed_seed(keys, username, seed)?);
    }
    Ok(serde_json::to_string(&account)?)
}

/// The message of the parser can quote a value of the account, so it stays out of the error.
fn parse_account(data: &str) -> anyhow::Result<Account> {
    serde_json::from_str(data).map_err(|err| {
        anyhow::anyhow!(
            "invalid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })
}

/// Seals the TOTP seed of a stored account with the primary key again. A seed of an older release
/// is sealed for the first time. `None` for an account without a seed.
pub fn reseal(keys: &ClusterKeys, username: &str, data: &str) -> anyhow::Result<Option<String>> {
    let mut account = parse_account(data)?;
    let Some(seed) = &account.totp else {
        return Ok(None);
    };
    let seed = opened_seed(Some(keys), username, seed)?;
    account.totp = Some(sealed_seed(Some(keys), username, &seed)?);
    Ok(Some(serde_json::to_string(&account)?))
}

async fn plain_seed_rows(executor: impl SqliteExecutor<'_>) -> sqlx::Result<Vec<(String, String)>> {
    sqlx::query_as(
        "SELECT username, data FROM accounts
         WHERE data LIKE '%\"totp\":\"%' AND data NOT LIKE '%\"totp\":\"sealed:%'",
    )
    .fetch_all(executor)
    .await
}

/// Seals the TOTP seeds that an older release stored as plain text. An account that does not
/// parse stays as it is, and the log names it.
pub(super) async fn seal_plain_seeds(pool: &SqlitePool, keys: &ClusterKeys) -> anyhow::Result<()> {
    if plain_seed_rows(pool).await?.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let rows = plain_seed_rows(&mut *tx).await?;
    for (username, data) in &rows {
        let sealed = match reseal(keys, username, data) {
            Ok(Some(sealed)) => sealed,
            Ok(None) => continue,
            Err(err) => {
                error!(%username, "cannot seal the TOTP seed of the account: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE accounts SET data = ? WHERE username = ?")
            .bind(sealed)
            .bind(username)
            .execute(&mut *tx)
            .await?;
    }
    // The file still holds the plain text in its free space until
    // `acme_rows::remove_plain_text` ran.
    sqlx::query("PRAGMA user_version = 0")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    info!(count = rows.len(), "sealed the TOTP seeds of the accounts");
    Ok(())
}

pub(super) async fn load(pool: &SqlitePool, keys: Option<&ClusterKeys>) -> Result<Accounts, Error> {
    parse(keys, &stored_rows(pool).await?)
}

/// Reads the accounts, runs `change` and saves the accounts that it changed, in one transaction.
/// The write lock is taken before the read, so no other change comes in between. `change` returns
/// its answer and whether it changed an account. An error saves nothing. `change` must be fast,
/// because every other write to the database waits for it.
pub(super) async fn edit<T: Send>(
    pool: &SqlitePool,
    keys: Option<&ClusterKeys>,
    change: impl FnOnce(&mut Accounts) -> Result<(T, bool), Error> + Send,
) -> Result<T, Error> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(save_error)?;
    let stored = stored_rows(&mut *tx).await?;
    let mut accounts = parse(keys, &stored)?;
    let before = plain_json(&accounts)?;
    let (answer, changed) = change(&mut accounts)?;
    if changed {
        delete_removed(&mut tx, &stored, &accounts).await?;
        save_changed(&mut tx, keys, &before, &accounts).await?;
        tx.commit().await.map_err(save_error)?;
    }
    Ok(answer)
}

/// The JSON of every account with its opened seed, to find the accounts that a change touched. A
/// sealed seed is different at each sealing, so the stored JSON cannot tell.
fn plain_json(accounts: &Accounts) -> Result<StoredRows, Error> {
    let json = |account| serde_json::to_string(account).map_err(|_| Error::FailedToSaveConfig);
    accounts
        .iter()
        .map(|(username, account)| Ok((username.clone(), json(account)?)))
        .collect()
}

fn save_error(err: sqlx::Error) -> Error {
    error!(%err, "failed to save the accounts");
    Error::FailedToSaveConfig
}

async fn stored_rows(executor: impl SqliteExecutor<'_>) -> Result<StoredRows, Error> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT username, data FROM accounts")
        .fetch_all(executor)
        .await
        .map_err(|err| {
            error!(%err, "failed to query accounts table");
            Error::FailedToLoadAccounts
        })?;
    Ok(rows.into_iter().collect())
}

fn parse(keys: Option<&ClusterKeys>, stored: &StoredRows) -> Result<Accounts, Error> {
    let mut accounts = HashMap::with_capacity(stored.len());
    for (username, data) in stored {
        let mut account = serde_json::from_str(data).map_err(|err| {
            error!(%username, %err, "corrupted account record in database");
            Error::FailedToLoadAccounts
        })?;
        open_seed(keys, username, &mut account);
        accounts.insert(username.clone(), account);
    }
    Ok(accounts)
}

async fn delete_removed(
    connection: &mut SqliteConnection,
    stored: &StoredRows,
    accounts: &Accounts,
) -> Result<(), Error> {
    for username in stored.keys().filter(|name| !accounts.contains_key(*name)) {
        sqlx::query("DELETE FROM accounts WHERE username = ?")
            .bind(username)
            .execute(&mut *connection)
            .await
            .map_err(save_error)?;
    }
    Ok(())
}

async fn save_changed(
    connection: &mut SqliteConnection,
    keys: Option<&ClusterKeys>,
    before: &StoredRows,
    accounts: &Accounts,
) -> Result<(), Error> {
    let now = crate::clock::unix_ms() as i64;
    for (username, account) in accounts {
        let plain = serde_json::to_string(account).map_err(|_| Error::FailedToSaveConfig)?;
        if before.get(username) == Some(&plain) {
            continue;
        }
        let data = stored_json(keys, username, account).map_err(|err| {
            error!(%username, "cannot seal the TOTP seed of the account: {err:#}");
            Error::FailedToSaveConfig
        })?;
        sqlx::query(
            "INSERT INTO accounts (username, data, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(username) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
        )
        .bind(username)
        .bind(data)
        .bind(now)
        .execute(&mut *connection)
        .await
        .map_err(save_error)?;
    }
    Ok(())
}

/// Whether a copy of the database file holds `text`, also in its WAL.
#[cfg(test)]
pub(super) fn file_holds(dir: &std::path::Path, text: &str) -> anyhow::Result<bool> {
    let mut bytes = std::fs::read(dir.join(crate::config::DATABASE_FILE))?;
    let wal = dir.join(format!("{}-wal", crate::config::DATABASE_FILE));
    if wal.exists() {
        bytes.extend(std::fs::read(wal)?);
    }
    Ok(bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::file_holds;
    use crate::config::account::{current_totp_code, new_account};
    use crate::config::sqlite::SqliteStorage;
    use crate::config::storage::Storage as _;
    use r3v3rs3_api::auth::{Account, LoginMethod, LoginRequest, LoginResponse, Role};
    use r3v3rs3_api::error::Error;
    use sqlx::SqliteConnection;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    /// A config directory with the storage of a running server and the one of another process.
    struct Database {
        dir: PathBuf,
        server: Arc<SqliteStorage>,
        other: Arc<SqliteStorage>,
    }

    impl Database {
        /// Creates the admin `alice`, who signs in with TOTP.
        async fn new(name: &str) -> anyhow::Result<Self> {
            let unique = hex::encode(rand::random::<[u8; 8]>());
            let dir = std::env::temp_dir().join(format!("r3v3rs3-accounts-{name}-{unique}"));
            let server = Arc::new(SqliteStorage::open(&dir).await?);
            server
                .add_account("alice", "old-password", true, Role::Admin)
                .await?;
            let other = Arc::new(SqliteStorage::open(&dir).await?);
            Ok(Self { dir, server, other })
        }

        async fn account(&self, name: &str) -> anyhow::Result<Option<Account>> {
            Ok(self.other.load_accounts().await?.remove(name))
        }

        async fn alice(&self) -> anyhow::Result<Account> {
            let account = self.account("alice").await?;
            account.ok_or_else(|| anyhow::anyhow!("the account alice is missing"))
        }

        /// Starts `action` while another process holds the write lock of the database. The other
        /// process then saves its changes and releases the lock. `None` deletes an account.
        async fn run_during<T: Send + 'static>(
            &self,
            action: impl Future<Output = T> + Send + 'static,
            changes: &[(&str, Option<Account>)],
        ) -> anyhow::Result<T> {
            let mut tx = self.other.pool().begin_with("BEGIN IMMEDIATE").await?;
            let mut action = tokio::spawn(action);
            let early = tokio::time::timeout(Duration::from_millis(500), &mut action).await;
            assert!(early.is_err(), "the action did not wait for the write lock");
            for (name, account) in changes {
                write(&mut tx, name, account.as_ref()).await?;
            }
            tx.commit().await?;
            Ok(action.await?)
        }
    }

    impl Drop for Database {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.dir) {
                eprintln!("failed to delete {}: {err}", self.dir.display());
            }
        }
    }

    async fn write(
        connection: &mut SqliteConnection,
        name: &str,
        account: Option<&Account>,
    ) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM accounts WHERE username = ?")
            .bind(name)
            .execute(&mut *connection)
            .await?;
        if let Some(account) = account {
            sqlx::query("INSERT INTO accounts (username, data, updated_at) VALUES (?, ?, 1)")
                .bind(name)
                .bind(serde_json::to_string(account)?)
                .execute(connection)
                .await?;
        }
        Ok(())
    }

    /// The sign-in of `alice` with the TOTP code that is valid now.
    async fn sign_in(
        storage: Arc<SqliteStorage>,
        account: Account,
    ) -> Result<LoginResponse, Error> {
        let request = LoginRequest {
            username: "alice".into(),
            method: LoginMethod::Totp {
                token: current_totp_code(&account).unwrap_or_default(),
            },
            insecure: false,
        };
        storage.verify_account(request, None).await
    }

    async fn stored_row(storage: &SqliteStorage, name: &str) -> anyhow::Result<String> {
        let row = sqlx::query_scalar("SELECT data FROM accounts WHERE username = ?").bind(name);
        Ok(row.fetch_one(storage.pool()).await?)
    }

    /// Source: a copy of the database alone must give nobody the second factor of an account.
    /// The owner still signs in with a code of the seed.
    #[tokio::test]
    async fn the_database_holds_no_plain_totp_seed() -> anyhow::Result<()> {
        let database = Database::new("sealed").await?;
        let alice = database.alice().await?;
        let seed = alice.totp.clone().unwrap_or_default();
        assert!(!seed.is_empty());

        let row = stored_row(&database.other, "alice").await?;
        assert!(!row.contains(&seed), "the row holds the seed");
        let answer = sign_in(database.other.clone(), alice).await;
        assert!(matches!(answer, Ok(LoginResponse::Success)));
        Ok(())
    }

    /// Source: releases up to 3.10.2 stored the seed as plain text, and the upgrade must close
    /// that for the accounts that exist. The attack: a person reads the seed from a copy of the
    /// database file, also from the free space that the old row left.
    #[tokio::test]
    async fn a_start_seals_the_seed_of_an_older_release() -> anyhow::Result<()> {
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let dir = std::env::temp_dir().join(format!("r3v3rs3-accounts-upgrade-{unique}"));
        let old = SqliteStorage::open(&dir).await?;
        let account = new_account("old-password", true)?;
        let seed = account.totp.clone().unwrap_or_default();
        let mut connection = old.pool().acquire().await?;
        write(&mut connection, "alice", Some(&account)).await?;
        drop(connection);
        old.pool().close().await;

        let storage = Arc::new(SqliteStorage::open(&dir).await?);
        let row = stored_row(&storage, "alice").await;
        let answer = sign_in(storage.clone(), account).await;
        storage.pool().close().await;
        let holds = file_holds(&dir, &seed);
        std::fs::remove_dir_all(&dir)?;

        assert!(!row?.contains(&seed), "the row holds the seed");
        assert!(matches!(answer, Ok(LoginResponse::Success)));
        assert!(!holds?, "the database file holds the seed");
        Ok(())
    }

    /// Two saves that write the accounts: a new account, and a change of every account.
    async fn add_bob_and_demote_all(storage: &SqliteStorage) -> anyhow::Result<()> {
        storage
            .add_account("bob", "bob-password", false, Role::Viewer)
            .await?;
        let demoted = storage.edit_accounts(Box::new(|accounts| {
            for account in accounts.values_mut() {
                account.role = Role::Viewer;
            }
            Ok(true)
        }));
        assert!(demoted.await?);
        Ok(())
    }

    /// Source: a key file that does not open the seed, for example the file of another server,
    /// must not turn the second factor off and must not destroy the seed. The TOTP step is
    /// refused, the accounts are still saved, and the seed opens again with its own key.
    #[tokio::test]
    async fn a_seed_that_does_not_open_stays_and_refuses_the_totp_step() -> anyhow::Result<()> {
        let database = Database::new("key").await?;
        let alice = database.alice().await?;
        let key_file = database.dir.join(crate::config::KEY_FILE);
        let key = std::fs::read_to_string(&key_file)?;
        std::fs::write(&key_file, crate::keys::key_file::new_key_file()?)?;

        let refused = sign_in(database.server.clone(), alice.clone()).await;
        assert!(matches!(refused, Err(Error::InvalidLoginCredentials)));
        add_bob_and_demote_all(&database.server).await?;

        std::fs::write(&key_file, key)?;
        let stored = database.alice().await?;
        assert_eq!(stored.totp, alice.totp);
        assert_eq!(stored.role, Role::Viewer);
        let answer = sign_in(database.other.clone(), stored).await;
        assert!(matches!(answer, Ok(LoginResponse::Success)));
        Ok(())
    }

    /// Source: a password reset and a lower role take effect at once and stay. The attack: a
    /// person who lost the account keeps signing in, and one of the sign-ins brings the old
    /// password and the old role back.
    #[tokio::test]
    async fn a_sign_in_keeps_a_password_reset_of_the_same_moment() -> anyhow::Result<()> {
        let database = Database::new("reset").await?;
        let mut reset = database.alice().await?;
        reset.password = new_account("new-password", false)?.password;
        reset.role = Role::Viewer;
        reset.credentials_changed_at += 1000;

        let action = sign_in(database.server.clone(), reset.clone());
        let answer = database
            .run_during(action, &[("alice", Some(reset.clone()))])
            .await?;
        assert!(matches!(answer, Ok(LoginResponse::Success)));

        let stored = database.alice().await?;
        assert_eq!(stored.password, reset.password);
        assert_eq!(stored.role, Role::Viewer);
        assert_eq!(stored.credentials_changed_at, reset.credentials_changed_at);
        Ok(())
    }

    /// Source: a deleted account has no access. The attack is the one of the password reset.
    #[tokio::test]
    async fn a_sign_in_does_not_bring_a_deleted_account_back() -> anyhow::Result<()> {
        let database = Database::new("delete").await?;
        let action = sign_in(database.server.clone(), database.alice().await?);
        let answer = database.run_during(action, &[("alice", None)]).await?;

        assert!(database.account("alice").await?.is_none());
        assert!(matches!(answer, Err(Error::InvalidLoginCredentials)));
        Ok(())
    }

    /// Source: RFC 6238 5.2 (the verifier accepts a code only once). The attack: a person who
    /// reads the code over the shoulder of the owner sends it at the same moment.
    #[tokio::test]
    async fn one_totp_code_signs_in_once() -> anyhow::Result<()> {
        let database = Database::new("replay").await?;
        let alice = database.alice().await?;
        let first = sign_in(database.server.clone(), alice.clone());
        let second = sign_in(database.other.clone(), alice);
        let action = async move { tokio::join!(first, second) };
        let (first, second) = database.run_during(action, &[]).await?;

        let accepted = [&first, &second]
            .iter()
            .filter(|answer| matches!(answer, Ok(LoginResponse::Success)))
            .count();
        assert_eq!(accepted, 1);
        let refused = [&first, &second]
            .iter()
            .filter(|answer| matches!(answer, Err(Error::InvalidLoginCredentials)))
            .count();
        assert_eq!(refused, 1);
        Ok(())
    }

    /// Source: the last admin stays an admin, so a refused change leaves every account as it was,
    /// also when the change edited an account before it was refused.
    #[tokio::test]
    async fn a_refused_change_saves_nothing() -> anyhow::Result<()> {
        let database = Database::new("refused").await?;
        let before = serde_json::to_string(&database.alice().await?)?;
        let refused = database.server.edit_accounts(Box::new(|accounts| {
            for account in accounts.values_mut() {
                account.role = Role::Viewer;
            }
            Err(Error::LastAdmin)
        }));
        assert!(matches!(refused.await, Err(Error::LastAdmin)));
        let after = serde_json::to_string(&database.alice().await?)?;
        assert_eq!(after, before);
        Ok(())
    }

    /// Source: `add-user` adds one account, so it changes no other one. The panel lowers the role
    /// of `alice` and creates `dave` while `add-user` runs.
    #[tokio::test]
    async fn add_user_keeps_the_changes_of_the_same_moment() -> anyhow::Result<()> {
        let database = Database::new("add").await?;
        let mut alice = database.alice().await?;
        alice.role = Role::Viewer;
        let dave = new_account("dave-password", false)?;

        let server = database.server.clone();
        let action = async move {
            server
                .add_account("carol", "carol-password", false, Role::Editor)
                .await
        };
        database
            .run_during(action, &[("alice", Some(alice)), ("dave", Some(dave))])
            .await??;

        assert_eq!(database.alice().await?.role, Role::Viewer);
        assert!(database.account("dave").await?.is_some());
        assert!(database.account("carol").await?.is_some());
        Ok(())
    }
}
