//! The OIDC client secrets in the stored proxies, access lists and proxy settings of apps. A row
//! is JSON, and only the client secret of each OIDC policy in it is sealed with the key file of
//! the config directory, so the server reads the other settings without the key. Releases up to
//! 3.10.2 stored the client secret as plain text.

use crate::keys::crypto::ClusterKeys;
use anyhow::Context as _;
use serde_json::{Map, Value};
use sqlx::SqlitePool;
use tracing::{error, info};

/// Marks a sealed client secret.
const SEALED: &str = "sealed:";

/// A table whose rows hold authentication policies.
pub struct Table {
    pub name: &'static str,
    /// The id and the JSON of every row that can hold a client secret.
    pub select: &'static str,
    /// Sets the JSON of the row with an id.
    pub update: &'static str,
}

pub const PROXIES: Table = Table {
    name: "proxies",
    select: "SELECT id, data FROM proxies WHERE data LIKE '%\"client_secret\":\"%'",
    update: "UPDATE proxies SET data = ? WHERE id = ?",
};

pub const ACCESS_LISTS: Table = Table {
    name: "access_lists",
    select: "SELECT id, data FROM access_lists WHERE data LIKE '%\"client_secret\":\"%'",
    update: "UPDATE access_lists SET data = ? WHERE id = ?",
};

pub const APP_PROXY_SETTINGS: Table = Table {
    name: "app_proxy_settings",
    select: "SELECT app_id, data FROM app_proxy_settings WHERE data LIKE '%\"client_secret\":\"%'",
    update: "UPDATE app_proxy_settings SET data = ? WHERE app_id = ?",
};

pub const TABLES: [&Table; 3] = [&PROXIES, &ACCESS_LISTS, &APP_PROXY_SETTINGS];

/// One row of a table.
#[derive(Clone, Copy)]
pub(super) struct Row<'a> {
    pub table: &'static str,
    pub id: &'a str,
}

impl Row<'_> {
    /// The associated data that binds a sealed secret to its row and its OIDC client.
    fn kv_key(&self, client_id: &str) -> String {
        format!("{}/{}/oidc/{client_id}", self.table, self.id)
    }

    fn seal(&self, keys: &ClusterKeys, client_id: &str, secret: &str) -> anyhow::Result<String> {
        let sealed = keys.seal_text(&self.kv_key(client_id), secret.as_bytes())?;
        Ok(format!("{SEALED}{sealed}"))
    }

    fn open(&self, keys: &ClusterKeys, client_id: &str, sealed: &str) -> anyhow::Result<String> {
        let secret = keys.open_text(&self.kv_key(client_id), sealed)?;
        String::from_utf8(secret).context("the client secret is not text")
    }
}

/// Whether the JSON of a row can hold a client secret. The other rows keep their text.
fn holds_secret(json: &str) -> bool {
    json.contains("\"client_secret\":\"")
}

/// The client id and the client secret of an OIDC policy.
fn oidc_secret(map: &mut Map<String, Value>) -> Option<(String, &mut String)> {
    if map.get("type").and_then(Value::as_str) != Some("oidc") {
        return None;
    }
    let client_id = map.get("client_id").and_then(Value::as_str)?.to_string();
    match map.get_mut("client_secret") {
        Some(Value::String(secret)) if !secret.is_empty() => Some((client_id, secret)),
        _ => None,
    }
}

/// Calls `change` with the client id and the client secret of every OIDC policy in `value`.
fn each_secret(
    value: &mut Value,
    change: &mut dyn FnMut(&str, &mut String) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .try_for_each(|item| each_secret(item, change)),
        Value::Object(map) => {
            if let Some((client_id, secret)) = oidc_secret(map) {
                change(&client_id, secret)?;
            }
            map.values_mut()
                .try_for_each(|item| each_secret(item, change))
        }
        _ => Ok(()),
    }
}

/// The message of the parser can quote a secret of the row, so it stays out of the error.
fn parse(json: &str) -> anyhow::Result<Value> {
    serde_json::from_str(json).map_err(|err| {
        anyhow::anyhow!(
            "invalid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })
}

/// Seals the plain client secrets in the JSON of a row. A secret that did not open is still
/// sealed and stays as it is. `None` when the row holds no plain secret.
fn seal_plain(
    keys: Option<&ClusterKeys>,
    row: Row<'_>,
    json: &str,
) -> anyhow::Result<Option<String>> {
    if !holds_secret(json) {
        return Ok(None);
    }
    let mut value = parse(json)?;
    let mut changed = false;
    each_secret(&mut value, &mut |client_id, secret| {
        if secret.starts_with(SEALED) {
            return Ok(());
        }
        let keys = keys.context("the encryption key is not readable")?;
        *secret = row.seal(keys, client_id, secret)?;
        changed = true;
        Ok(())
    })?;
    Ok(changed.then(|| value.to_string()))
}

/// The JSON of a row as the database holds it, with its client secrets sealed.
pub(super) fn sealed(
    keys: Option<&ClusterKeys>,
    row: Row<'_>,
    json: &str,
) -> anyhow::Result<String> {
    Ok(seal_plain(keys, row, json)?.unwrap_or_else(|| json.to_string()))
}

/// Opens the sealed client secrets in `value`. A secret that does not open stays sealed: the
/// provider then refuses the sign-in, and a save writes the stored value back.
fn open_secrets(keys: Option<&ClusterKeys>, row: Row<'_>, value: &mut Value) -> anyhow::Result<()> {
    each_secret(value, &mut |client_id, secret| {
        let Some(sealed) = secret.strip_prefix(SEALED) else {
            return Ok(());
        };
        let keys = keys.context("the encryption key is not readable");
        match keys.and_then(|keys| row.open(keys, client_id, sealed)) {
            Ok(opened) => *secret = opened,
            Err(err) => error!(
                table = row.table,
                id = row.id,
                "cannot open the OIDC client secret: {err:#}"
            ),
        }
        Ok(())
    })
}

/// The JSON of a stored row with its client secrets opened. A row that is no JSON stays as it
/// is, so its reader reports it.
pub(super) fn opened(keys: Option<&ClusterKeys>, row: Row<'_>, stored: String) -> String {
    if !holds_secret(&stored) {
        return stored;
    }
    let opened = parse(&stored).and_then(|mut value| {
        open_secrets(keys, row, &mut value)?;
        Ok(value.to_string())
    });
    opened.unwrap_or(stored)
}

/// Whether a stored row holds the settings of `json`. A sealed secret is different at each
/// sealing, so the texts alone cannot tell.
pub(super) fn is_unchanged(
    keys: Option<&ClusterKeys>,
    row: Row<'_>,
    stored: Option<&String>,
    json: &str,
) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    if stored == json {
        return true;
    }
    if !holds_secret(stored) {
        return false;
    }
    let opened = parse(&opened(keys, row, stored.clone()));
    matches!((opened, parse(json)), (Ok(opened), Ok(new)) if opened == new)
}

/// Seals the client secrets of a stored row with the primary key again. A secret of an older
/// release is sealed for the first time, and a secret that no key opens keeps its value. `None`
/// when the row holds no secret that opens.
pub fn reseal(
    keys: &ClusterKeys,
    table: &Table,
    id: &str,
    data: &str,
) -> anyhow::Result<Option<String>> {
    let row = Row {
        table: table.name,
        id,
    };
    let mut value = parse(data)?;
    open_secrets(Some(keys), row, &mut value)?;
    let opened = value.to_string();
    seal_plain(Some(keys), row, &opened)
}

/// Whether a row holds a client secret that is not sealed, so a start without one takes no
/// write lock.
async fn holds_plain_rows(pool: &SqlitePool) -> anyhow::Result<bool> {
    let sealed = format!("\"client_secret\":\"{SEALED}");
    for table in TABLES {
        let rows: Vec<(String, String)> = sqlx::query_as(table.select).fetch_all(pool).await?;
        let plain = |data: &String| {
            data.matches("\"client_secret\":\"").count() > data.matches(&sealed).count()
        };
        if rows.iter().any(|(_, data)| plain(data)) {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn seal_plain_table(
    tx: &mut sqlx::SqliteConnection,
    keys: &ClusterKeys,
    table: &Table,
) -> anyhow::Result<usize> {
    let rows: Vec<(String, String)> = sqlx::query_as(table.select).fetch_all(&mut *tx).await?;
    let mut count = 0;
    for (id, data) in rows {
        let row = Row {
            table: table.name,
            id: &id,
        };
        let sealed = match seal_plain(Some(keys), row, &data) {
            Ok(Some(sealed)) => sealed,
            Ok(None) => continue,
            Err(err) => {
                error!(table = table.name, %id, "cannot seal the OIDC client secret: {err:#}");
                continue;
            }
        };
        sqlx::query(table.update)
            .bind(sealed)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// Seals the client secrets that an older release stored as plain text. A row that does not
/// parse stays as it is, and the log names it.
pub(super) async fn seal_plain_rows(pool: &SqlitePool, keys: &ClusterKeys) -> anyhow::Result<()> {
    if !holds_plain_rows(pool).await? {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let mut count = 0;
    for table in TABLES {
        count += seal_plain_table(&mut tx, keys, table).await?;
    }
    // The file still holds the plain text in its free space until
    // `acme_rows::remove_plain_text` ran.
    sqlx::query("PRAGMA user_version = 0")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    info!(count, "sealed the OIDC client secrets");
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::config::account_rows::file_holds;
    use crate::config::sqlite::SqliteStorage;
    use crate::config::storage::Storage as _;
    use r3v3rs3_api::access_list::{AccessList, AccessListEntry};
    use r3v3rs3_api::policy::{AuthPolicy, OidcAuth};
    use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Route};
    use std::path::PathBuf;

    const PROXY_SECRET: &str = "proxy-client-secret-7c1e";
    const ROUTE_SECRET: &str = "route-client-secret-52ab";
    const LIST_SECRET: &str = "list-client-secret-9d40";
    const SECRETS: [&str; 3] = [PROXY_SECRET, ROUTE_SECRET, LIST_SECRET];

    /// A config directory that the test deletes at its end.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let unique = hex::encode(rand::random::<[u8; 8]>());
            Self(std::env::temp_dir().join(format!("r3v3rs3-oidc-{name}-{unique}")))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("failed to delete {}: {err}", self.0.display());
            }
        }
    }

    fn oidc(client_id: &str, client_secret: &str) -> AuthPolicy {
        AuthPolicy::Oidc(Box::new(OidcAuth {
            issuer_url: "https://idp.example.com".into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scopes: vec!["openid".into()],
            ..Default::default()
        }))
    }

    /// A proxy with one OIDC client for the proxy and another one for a route.
    fn proxy() -> anyhow::Result<ProxyEntry> {
        let route = Route {
            auth: Some(oidc("route-client", ROUTE_SECRET)),
            ..Default::default()
        };
        let http = HttpProxy {
            routes: vec![route],
            auth: oidc("proxy-client", PROXY_SECRET),
            ..Default::default()
        };
        let proxy = Proxy {
            active: true,
            name: "site".into(),
            ports: vec![],
            kind: ProxyKind::Http(Box::new(http)),
        };
        Ok(ProxyEntry::from(("px1".parse()?, proxy)))
    }

    fn access_list() -> anyhow::Result<AccessListEntry> {
        Ok(AccessListEntry {
            id: "al1".parse()?,
            list: AccessList {
                name: "Office".into(),
                ip_filter: Default::default(),
                auth: oidc("list-client", LIST_SECRET),
            },
        })
    }

    type Entries = (Vec<ProxyEntry>, Vec<AccessListEntry>);

    fn entries() -> anyhow::Result<Entries> {
        Ok((vec![proxy()?], vec![access_list()?]))
    }

    async fn save(storage: &SqliteStorage, entries: &Entries) -> anyhow::Result<()> {
        storage.save_proxies(&entries.0).await?;
        storage.save_access_lists(&entries.1).await?;
        Ok(())
    }

    async fn load(storage: &SqliteStorage) -> Entries {
        (
            storage.load_proxies().await,
            storage.load_access_lists().await,
        )
    }

    /// Writes the entries as a release up to 3.10.2 stored them.
    async fn insert_plain(storage: &SqliteStorage) -> anyhow::Result<()> {
        let proxy = serde_json::to_string(&proxy()?)?;
        let list = serde_json::to_string(&access_list()?)?;
        sqlx::query(
            "INSERT INTO proxies (id, name, data, updated_at) VALUES ('px1', 'site', ?, 0)",
        )
        .bind(proxy)
        .execute(storage.pool())
        .await?;
        sqlx::query(
            "INSERT INTO access_lists (id, name, data, updated_at) VALUES ('al1', 'Office', ?, 0)",
        )
        .bind(list)
        .execute(storage.pool())
        .await?;
        Ok(())
    }

    /// Puts a new key into the key file and gives the text that the file held.
    fn replace_key(key_file: &std::path::Path) -> anyhow::Result<String> {
        let key = std::fs::read_to_string(key_file)?;
        std::fs::write(key_file, crate::keys::key_file::new_key_file()?)?;
        Ok(key)
    }

    /// The JSON of every stored proxy and access list.
    async fn stored_rows(storage: &SqliteStorage) -> anyhow::Result<String> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT data FROM proxies UNION ALL SELECT data FROM access_lists")
                .fetch_all(storage.pool())
                .await?;
        assert_eq!(rows.len(), 2);
        Ok(rows.join("\n"))
    }

    fn assert_no_secret(rows: &str) {
        for secret in SECRETS {
            assert!(!rows.contains(secret), "a row holds {secret}");
        }
    }

    /// Source: a copy of the database alone must not give the client secret, with which a person
    /// acts as the proxy at the identity provider. The proxy still gets the secret for the
    /// sign-in, also after a restart.
    #[tokio::test]
    async fn the_database_holds_no_plain_oidc_client_secret() -> anyhow::Result<()> {
        let dir = Dir::new("sealed");
        let storage = SqliteStorage::open(&dir.0).await?;
        save(&storage, &entries()?).await?;

        assert_no_secret(&stored_rows(&storage).await?);
        let restarted = SqliteStorage::open(&dir.0).await?;
        assert_eq!(load(&restarted).await, entries()?);
        Ok(())
    }

    /// Source: releases up to 3.10.2 stored the client secret as plain text, and the upgrade must
    /// close that for the proxies that exist. The attack: a person reads the secret from a copy
    /// of the database file, also from the free space that the old row left.
    #[tokio::test]
    async fn a_start_seals_the_client_secret_of_an_older_release() -> anyhow::Result<()> {
        let dir = Dir::new("upgrade");
        let old = SqliteStorage::open(&dir.0).await?;
        insert_plain(&old).await?;
        old.pool().close().await;

        let storage = SqliteStorage::open(&dir.0).await?;
        assert_no_secret(&stored_rows(&storage).await?);
        assert_eq!(load(&storage).await, entries()?);
        storage.pool().close().await;
        for secret in SECRETS {
            assert!(!file_holds(&dir.0, secret)?, "the file holds {secret}");
        }
        Ok(())
    }

    /// Source: a key file that does not open the secret, for example the file of another server,
    /// must not destroy it and must not hand it out. The proxy still loads without the secret, a
    /// save keeps the sealed value, and the secret opens again with its own key.
    #[tokio::test]
    async fn a_client_secret_that_does_not_open_stays_for_its_key() -> anyhow::Result<()> {
        let dir = Dir::new("key");
        let storage = SqliteStorage::open(&dir.0).await?;
        save(&storage, &entries()?).await?;
        let sealed = stored_rows(&storage).await?;
        let key_file = dir.0.join(crate::config::KEY_FILE);
        let key = replace_key(&key_file)?;

        let loaded = load(&storage).await;
        let text = format!("{loaded:?}");
        assert_no_secret(&text);
        assert!(text.contains("route-client"), "the settings are missing");
        save(&storage, &loaded).await?;
        assert_eq!(stored_rows(&storage).await?, sealed);

        std::fs::write(&key_file, key)?;
        assert_eq!(load(&storage).await, entries()?);
        Ok(())
    }
}
