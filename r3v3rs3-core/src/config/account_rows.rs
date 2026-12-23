//! The accounts in the database. The server, a sign-in at a proxy and `add-user`, which is another
//! process, change them at the same time.

use r3v3rs3_api::auth::Account;
use r3v3rs3_api::error::Error;
use sqlx::{SqliteConnection, SqliteExecutor, SqlitePool};
use std::collections::HashMap;
use tracing::error;

/// Every account by its user name.
type Accounts = HashMap<String, Account>;

/// The stored JSON of every account by its user name.
type StoredRows = HashMap<String, String>;

pub(super) async fn load(pool: &SqlitePool) -> Result<Accounts, Error> {
    parse(&stored_rows(pool).await?)
}

/// Reads the accounts, runs `change` and saves the accounts that it changed, in one transaction.
/// The write lock is taken before the read, so no other change comes in between. `change` returns
/// its answer and whether it changed an account. An error saves nothing. `change` must be fast,
/// because every other write to the database waits for it.
pub(super) async fn edit<T: Send>(
    pool: &SqlitePool,
    change: impl FnOnce(&mut Accounts) -> Result<(T, bool), Error> + Send,
) -> Result<T, Error> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(save_error)?;
    let stored = stored_rows(&mut *tx).await?;
    let mut accounts = parse(&stored)?;
    let (answer, changed) = change(&mut accounts)?;
    if changed {
        delete_removed(&mut tx, &stored, &accounts).await?;
        save_changed(&mut tx, &stored, &accounts).await?;
        tx.commit().await.map_err(save_error)?;
    }
    Ok(answer)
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

fn parse(stored: &StoredRows) -> Result<Accounts, Error> {
    let mut accounts = HashMap::with_capacity(stored.len());
    for (username, data) in stored {
        let account = serde_json::from_str(data).map_err(|err| {
            error!(%username, %err, "corrupted account record in database");
            Error::FailedToLoadAccounts
        })?;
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
    stored: &StoredRows,
    accounts: &Accounts,
) -> Result<(), Error> {
    let now = crate::clock::unix_ms() as i64;
    for (username, account) in accounts {
        let data = serde_json::to_string(account).map_err(|_| Error::FailedToSaveConfig)?;
        if stored.get(username) == Some(&data) {
            continue;
        }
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

#[cfg(test)]
mod tests {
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
