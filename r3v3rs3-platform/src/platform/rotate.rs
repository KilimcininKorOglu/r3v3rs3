//! The rotation of the encryption key: seals every stored secret with a new key.
//!
//! The rotation can stop at any moment, so the key files open every secret at each step:
//! 1. `r3v3rs3.key.new` gets the new key. It only opens until the last step.
//! 2. One transaction seals all secrets with the new key.
//! 3. `r3v3rs3.key.old` gets the current key, and `r3v3rs3.key.new` becomes `r3v3rs3.key`.
//!
//! The next rotation or the next start continues with the key in `r3v3rs3.key.new`.

use super::backup::{
    RSYNC_SECRET, RSYNC_SECRET_AAD, S3_SECRET, S3_SECRET_AAD, SFTP_SECRET, SFTP_SECRET_AAD,
};
use super::connections::connection_aad;
use super::store::StoredEnv;
use super::{KEY_FILE, KEY_FILE_NEW, KEY_FILE_OLD, env_aad};
use crate::config::file::{sync_dir, write_private};
use crate::config::oidc_rows;
use crate::keys::crypto::{ClusterKeys, KeyId};
use crate::keys::key_file::{load_keys, new_key_file, parse_key_file};
use anyhow::Context;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::KeyRotationReport;
use sqlx::{Connection as _, Row, SqliteConnection, SqlitePool};
use std::path::Path;
use std::sync::{PoisonError, RwLock};
use tokio::fs;
use tokio::sync::Mutex;
use tracing::{error, info};

/// Lets one rotation of the process run at a time. A restarted platform and the platform before it
/// use the same key files.
static ROTATION: Mutex<()> = Mutex::const_new(());

struct ResealedCounts {
    app_env: u32,
    git_connections: u32,
    github_apps: u32,
    settings: u32,
    app_secrets: u32,
    registries: u32,
    env_groups: u32,
    webhooks: u32,
    dns_credentials: u32,
    acme_configs: u32,
    config_secrets: u32,
    deployment_env: u32,
    account_totp: u32,
    oidc_secrets: u32,
}

/// The counts of the tables that the server keeps, also without the platform.
struct ServerCounts {
    dns_credentials: u32,
    acme_configs: u32,
    config_secrets: u32,
    account_totp: u32,
    oidc_secrets: u32,
}

async fn reseal_server_tables(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<ServerCounts> {
    Ok(ServerCounts {
        dns_credentials: reseal_dns_credentials(conn, keys)
            .await
            .context("dns_credentials")?,
        acme_configs: reseal_acme_configs(conn, keys)
            .await
            .context("acme_configs")?,
        config_secrets: reseal_config_secrets(conn, keys)
            .await
            .context("server_config_secrets")?,
        account_totp: reseal_account_totp(conn, keys).await.context("accounts")?,
        oidc_secrets: reseal_oidc_secrets(conn, keys).await?,
    })
}

struct AppAndGitCounts {
    app_env: u32,
    app_secrets: u32,
    git_connections: u32,
    github_apps: u32,
    deployment_env: u32,
}

async fn reseal_app_and_git(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<AppAndGitCounts> {
    Ok(AppAndGitCounts {
        app_env: reseal_app_env(conn, keys).await.context("app_env")?,
        app_secrets: reseal_app_secrets(conn, keys)
            .await
            .context("app_secrets")?,
        git_connections: reseal_git_connections(conn, keys)
            .await
            .context("git_connections")?,
        github_apps: reseal_github_apps(conn, keys)
            .await
            .context("github_apps")?,
        deployment_env: reseal_deployment_env(conn, keys)
            .await
            .context("deployments")?,
    })
}

async fn reseal_env_tables(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let groups = reseal_env_groups(conn, keys)
        .await
        .context("env_group_vars")?;
    let projects = reseal_project_env_vars(conn, keys)
        .await
        .context("project_env_vars")?;
    Ok(groups + projects)
}

async fn reseal_all_tables(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<ResealedCounts> {
    let app_git = reseal_app_and_git(conn, keys).await?;
    let server = reseal_server_tables(conn, keys).await?;
    Ok(ResealedCounts {
        app_env: app_git.app_env,
        app_secrets: app_git.app_secrets,
        git_connections: app_git.git_connections,
        github_apps: app_git.github_apps,
        deployment_env: app_git.deployment_env,
        settings: reseal_settings(conn, keys)
            .await
            .context("platform_settings")?,
        registries: reseal_registries(conn, keys).await.context("registries")?,
        env_groups: reseal_env_tables(conn, keys).await?,
        webhooks: reseal_webhooks(conn, keys)
            .await
            .context("outbound_webhooks")?,
        dns_credentials: server.dns_credentials,
        acme_configs: server.acme_configs,
        config_secrets: server.config_secrets,
        account_totp: server.account_totp,
        oidc_secrets: server.oidc_secrets,
    })
}

/// Seals all secrets or none. The transaction is on the disk when this returns, because the
/// rotation then overwrites the oldest key.
async fn reseal_in_transaction(
    pool: &SqlitePool,
    keys: &ClusterKeys,
) -> anyhow::Result<ResealedCounts> {
    let mut conn = pool.acquire().await?;
    // The setting below stays with the connection, so the pool does not get it back.
    conn.close_on_drop();
    sqlx::query("PRAGMA synchronous = FULL")
        .execute(&mut *conn)
        .await?;
    // A value that is saved in the meantime waits, so the rotation cannot overwrite it.
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let counts = reseal_all_tables(&mut tx, keys).await?;
    tx.commit().await?;
    Ok(counts)
}

fn replace_keys(keys: &RwLock<ClusterKeys>, loaded: ClusterKeys) {
    *keys.write().unwrap_or_else(PoisonError::into_inner) = loaded;
}

/// Rotates the encryption key, or finishes the rotation that stopped before.
pub(super) async fn run_key_rotation(
    pool: &SqlitePool,
    config_dir: &Path,
    keys: &RwLock<ClusterKeys>,
) -> anyhow::Result<KeyRotationReport> {
    let _turn = ROTATION.lock().await;
    let report = rotate(pool, config_dir, keys).await;
    // The files tell which key seals now, also after an error.
    let reloaded = load_keys(config_dir)
        .await
        .map(|loaded| replace_keys(keys, loaded));
    if let Err(err) = &reloaded {
        error!("cannot read the encryption keys after the rotation: {err:#}");
    }
    let report = report?;
    reloaded?;
    Ok(report)
}

/// Finishes a rotation that a crash or an error stopped. The platform also works without it,
/// because the key files open every secret.
pub(super) async fn finish_interrupted(
    pool: &SqlitePool,
    config_dir: &Path,
    keys: &RwLock<ClusterKeys>,
) {
    let result = match fs::try_exists(config_dir.join(KEY_FILE_NEW)).await {
        Ok(false) => return,
        Ok(true) => run_key_rotation(pool, config_dir, keys).await,
        Err(err) => Err(err.into()),
    };
    match result {
        Ok(report) => info!(
            new_key_id = report.new_key_id,
            "finished the interrupted rotation of the encryption key"
        ),
        Err(err) => error!(
            "cannot finish the interrupted rotation of the encryption key, the next start tries again: {err:#}"
        ),
    }
}

/// The key of the rotation that stopped before, or a new one.
async fn pending_key(config_dir: &Path) -> anyhow::Result<String> {
    let path = config_dir.join(KEY_FILE_NEW);
    if fs::try_exists(&path).await? {
        return Ok(fs::read_to_string(&path).await?);
    }
    let text = new_key_file()?;
    write_private(&path, &text).await?;
    Ok(text)
}

/// Makes the new key the current one, and the current key the previous one.
async fn replace_key_files(config_dir: &Path, new_id: KeyId) -> anyhow::Result<()> {
    let current = config_dir.join(KEY_FILE);
    let current_text = fs::read_to_string(&current).await?;
    // A restored backup can hold the new key in both files. `r3v3rs3.key.old` has the previous key
    // then and keeps it.
    if parse_key_file(&current_text)?.id() != new_id {
        write_private(&config_dir.join(KEY_FILE_OLD), &current_text).await?;
    }
    fs::rename(config_dir.join(KEY_FILE_NEW), &current).await?;
    sync_dir(config_dir).await?;
    Ok(())
}

async fn rotate(
    pool: &SqlitePool,
    config_dir: &Path,
    keys: &RwLock<ClusterKeys>,
) -> anyhow::Result<KeyRotationReport> {
    let new_text = pending_key(config_dir)
        .await
        .context("cannot prepare the new key file")?;
    let new_key = parse_key_file(&new_text)?;
    let new_id = new_key.id();
    // The running server must open the secrets as soon as the transaction ends.
    replace_keys(keys, load_keys(config_dir).await?);
    let mut new_keys = load_keys(config_dir).await?;
    new_keys.rotate(new_key);

    let counts = reseal_in_transaction(pool, &new_keys).await?;
    replace_key_files(config_dir, new_id)
        .await
        .context("cannot replace the key files")?;
    Ok(rotation_report(hex::encode(new_id), &counts))
}

fn rotation_report(new_key_id: String, counts: &ResealedCounts) -> KeyRotationReport {
    KeyRotationReport {
        new_key_id,
        resealed_app_env: counts.app_env,
        resealed_git_connections: counts.git_connections,
        resealed_github_apps: counts.github_apps,
        resealed_settings: counts.settings,
        resealed_app_secrets: counts.app_secrets,
        resealed_registries: counts.registries,
        resealed_env_groups: counts.env_groups,
        resealed_webhooks: counts.webhooks,
        resealed_dns_credentials: counts.dns_credentials,
        resealed_acme_configs: counts.acme_configs,
        resealed_config_secrets: counts.config_secrets,
        resealed_deployment_env: counts.deployment_env,
        resealed_account_totp: counts.account_totp,
        resealed_oidc_secrets: counts.oidc_secrets,
    }
}

fn reseal_value(keys: &ClusterKeys, aad: &str, sealed: &[u8]) -> anyhow::Result<Vec<u8>> {
    keys.seal(aad, &keys.open(aad, sealed)?)
}

async fn reseal_app_env(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT app_id, key, value FROM app_env")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let app_id_str: String = row.try_get("app_id")?;
        let app_id: ShortId = app_id_str.parse()?;
        let key: String = row.try_get("key")?;
        let value: Vec<u8> = row.try_get("value")?;
        let aad = env_aad(app_id, &key);
        let resealed = reseal_value(keys, &aad, &value)?;
        sqlx::query("UPDATE app_env SET value = ? WHERE app_id = ? AND key = ?")
            .bind(resealed)
            .bind(app_id_str)
            .bind(key)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// The copy of the environment of one deployment, sealed again. `None` for an empty copy.
fn reseal_env_copy(keys: &ClusterKeys, app: &str, env: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
    let app: ShortId = app.parse()?;
    let mut vars: Vec<StoredEnv> = serde_json::from_slice(env)?;
    if vars.is_empty() {
        return Ok(None);
    }
    for var in &mut vars {
        var.sealed = reseal_value(keys, &env_aad(app, &var.key), &var.sealed)?;
    }
    Ok(Some(serde_json::to_vec(&vars)?))
}

/// Seals the copy of the environment of every deployment again. A rollback, a redeploy and an
/// approval read this copy, so a copy that a rotation leaves out is lost after the next one. A
/// copy that no key opens keeps its value and stops neither the rotation nor the other copies.
async fn reseal_deployment_env(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT id, app_id, env FROM deployments")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let id: String = row.try_get("id")?;
        let app: String = row.try_get("app_id")?;
        let env: Vec<u8> = row.try_get("env")?;
        let resealed = match reseal_env_copy(keys, &app, &env) {
            Ok(Some(resealed)) => resealed,
            Ok(None) => continue,
            Err(err) => {
                error!(%id, "cannot seal the environment of the deployment with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE deployments SET env = ? WHERE id = ?")
            .bind(resealed)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_app_secrets(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT app_id, name, value FROM app_secrets")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let app_id_str: String = row.try_get("app_id")?;
        let app_id: ShortId = app_id_str.parse()?;
        let name: String = row.try_get("name")?;
        let value: Vec<u8> = row.try_get("value")?;
        // Every secret of an app (its Git token, its webhook secret, the passwords of the
        // tenants of a shared database) binds the same way: its app and its name.
        let aad = super::secret_aad(app_id, &name);
        let resealed = reseal_value(keys, &aad, &value)?;
        sqlx::query("UPDATE app_secrets SET value = ? WHERE app_id = ? AND name = ?")
            .bind(resealed)
            .bind(app_id_str)
            .bind(name)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_one_git_connection(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
    row: &sqlx::sqlite::SqliteRow,
) -> anyhow::Result<()> {
    let id_str: String = row.try_get("id")?;
    let id: ShortId = id_str.parse()?;
    let client_secret: Vec<u8> = row.try_get("client_secret")?;
    let client_secret_aad = connection_aad(id, "client_secret");
    let resealed_client_secret = reseal_value(keys, &client_secret_aad, &client_secret)?;

    let resealed_access_token =
        reseal_opt_token(keys, id, "access_token", row.try_get("access_token")?)?;
    let resealed_refresh_token =
        reseal_opt_token(keys, id, "refresh_token", row.try_get("refresh_token")?)?;

    sqlx::query(
        "UPDATE git_connections SET client_secret = ?, access_token = ?, refresh_token = ? WHERE id = ?",
    )
    .bind(resealed_client_secret)
    .bind(resealed_access_token)
    .bind(resealed_refresh_token)
    .bind(id_str)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn reseal_git_connections(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let rows =
        sqlx::query("SELECT id, client_secret, access_token, refresh_token FROM git_connections")
            .fetch_all(&mut *conn)
            .await?;
    let mut count = 0;
    for row in &rows {
        reseal_one_git_connection(conn, keys, row).await?;
        count += 1;
    }
    Ok(count)
}

fn reseal_opt_token(
    keys: &ClusterKeys,
    id: ShortId,
    field: &str,
    val: Option<Vec<u8>>,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(sealed) = val else { return Ok(None) };
    let aad = connection_aad(id, field);
    Ok(Some(reseal_value(keys, &aad, &sealed)?))
}

async fn reseal_github_apps(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT connection_id, private_key FROM github_apps")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let id_str: String = row.try_get("connection_id")?;
        let id: ShortId = id_str.parse()?;
        let private_key: Vec<u8> = row.try_get("private_key")?;
        let aad = connection_aad(id, "private_key");
        let resealed = reseal_value(keys, &aad, &private_key)?;
        sqlx::query("UPDATE github_apps SET private_key = ? WHERE connection_id = ?")
            .bind(resealed)
            .bind(id_str)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_settings(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let targets = [
        (S3_SECRET, S3_SECRET_AAD),
        (SFTP_SECRET, SFTP_SECRET_AAD),
        (RSYNC_SECRET, RSYNC_SECRET_AAD),
    ];
    let mut count = 0;
    for (setting_key, aad) in targets {
        let row = sqlx::query("SELECT value FROM platform_settings WHERE key = ?")
            .bind(setting_key)
            .fetch_optional(&mut *conn)
            .await?;
        if let Some(row) = row {
            let hex_val: String = row.try_get("value")?;
            let sealed = hex::decode(&hex_val)?;
            let resealed = reseal_value(keys, aad, &sealed)?;
            sqlx::query("UPDATE platform_settings SET value = ? WHERE key = ?")
                .bind(hex::encode(resealed))
                .bind(setting_key)
                .execute(&mut *conn)
                .await?;
            count += 1;
        }
    }
    Ok(count)
}

async fn reseal_registries(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT id, secret FROM registries")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let id_str: String = row.try_get("id")?;
        let id: ShortId = id_str.parse()?;
        let secret: Vec<u8> = row.try_get("secret")?;
        let aad = super::registries::registry_aad(id);
        let resealed = reseal_value(keys, &aad, &secret)?;
        sqlx::query("UPDATE registries SET secret = ? WHERE id = ?")
            .bind(resealed)
            .bind(id_str)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_env_groups(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT group_id, key, value FROM env_group_vars")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let group_id_str: String = row.try_get("group_id")?;
        let group_id: ShortId = group_id_str.parse()?;
        let key: String = row.try_get("key")?;
        let value: Vec<u8> = row.try_get("value")?;
        let aad = env_aad(group_id, &key);
        let resealed = reseal_value(keys, &aad, &value)?;
        sqlx::query("UPDATE env_group_vars SET value = ? WHERE group_id = ? AND key = ?")
            .bind(resealed)
            .bind(group_id_str)
            .bind(key)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_project_env_vars(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT environment_id, key, value FROM project_env_vars")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let env_id_str: String = row.try_get("environment_id")?;
        let env_id: ShortId = env_id_str.parse()?;
        let key: String = row.try_get("key")?;
        let value: Vec<u8> = row.try_get("value")?;
        let aad = env_aad(env_id, &key);
        let resealed = reseal_value(keys, &aad, &value)?;
        sqlx::query("UPDATE project_env_vars SET value = ? WHERE environment_id = ? AND key = ?")
            .bind(resealed)
            .bind(env_id_str)
            .bind(key)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_webhooks(conn: &mut SqliteConnection, keys: &ClusterKeys) -> anyhow::Result<u32> {
    let rows = sqlx::query("SELECT id, secret FROM outbound_webhooks WHERE secret IS NOT NULL")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let id_str: String = row.try_get("id")?;
        let id: ShortId = id_str.parse()?;
        let secret: Vec<u8> = row.try_get("secret")?;
        let aad = super::webhook::webhook_aad(id);
        let resealed = reseal_value(keys, &aad, &secret)?;
        sqlx::query("UPDATE outbound_webhooks SET secret = ? WHERE id = ?")
            .bind(resealed)
            .bind(id_str)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn table_exists(conn: &mut SqliteConnection, name: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name = ?)",
    )
    .bind(name)
    .fetch_one(conn)
    .await?;
    Ok(exists)
}

fn reseal_dns_credential(keys: &ClusterKeys, id: ShortId, sealed: &str) -> anyhow::Result<String> {
    let aad = crate::dns_credential::kv_key(id);
    keys.seal_text(&aad, &keys.open_text(&aad, sealed)?)
}

/// Seals the DNS credentials again. A credential that no key opens keeps its value, because the
/// server also runs without it.
async fn reseal_dns_credentials(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    if !table_exists(conn, "dns_credentials").await? {
        return Ok(0);
    }
    let rows = sqlx::query("SELECT id, sealed FROM dns_credentials")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for row in rows {
        let id_str: String = row.try_get("id")?;
        let id: ShortId = id_str.parse()?;
        let sealed: String = row.try_get("sealed")?;
        let resealed = match reseal_dns_credential(keys, id, &sealed) {
            Ok(resealed) => resealed,
            Err(err) => {
                error!(%id, "cannot seal the DNS credential with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE dns_credentials SET sealed = ? WHERE id = ?")
            .bind(resealed)
            .bind(id_str)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// Seals the ACME entries again. An entry that no key opens keeps its value, because the server
/// also runs without it.
async fn reseal_acme_configs(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    if !table_exists(conn, "acme_configs").await? {
        return Ok(0);
    }
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, data FROM acme_configs")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for (id, data) in rows {
        let resealed = match crate::config::acme_rows::reseal(keys, &id, &data) {
            Ok(resealed) => resealed,
            Err(err) => {
                error!(%id, "cannot seal the ACME entry with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE acme_configs SET data = ? WHERE id = ?")
            .bind(resealed)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// Seals the secrets of the server settings again. A secret that no key opens keeps its value,
/// because the server also runs without it.
async fn reseal_config_secrets(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    if !table_exists(conn, "server_config_secrets").await? {
        return Ok(0);
    }
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT path, sealed FROM server_config_secrets")
            .fetch_all(&mut *conn)
            .await?;
    let mut count = 0;
    for (path, sealed) in rows {
        let resealed = match crate::config::config_secrets::reseal(keys, &path, &sealed) {
            Ok(resealed) => resealed,
            Err(err) => {
                error!(%path, "cannot seal the secret of the server settings with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE server_config_secrets SET sealed = ? WHERE path = ?")
            .bind(resealed)
            .bind(path)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// Seals the TOTP seeds of the accounts again. A seed that no key opens keeps its value, because
/// the other accounts still sign in.
async fn reseal_account_totp(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    if !table_exists(conn, "accounts").await? {
        return Ok(0);
    }
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT username, data FROM accounts")
        .fetch_all(&mut *conn)
        .await?;
    let mut count = 0;
    for (username, data) in rows {
        let resealed = match crate::config::account_rows::reseal(keys, &username, &data) {
            Ok(Some(resealed)) => resealed,
            Ok(None) => continue,
            Err(err) => {
                error!(%username, "cannot seal the TOTP seed of the account with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query("UPDATE accounts SET data = ? WHERE username = ?")
            .bind(resealed)
            .bind(username)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

/// Seals the OIDC client secrets of one table again. A row whose secrets no key opens keeps its
/// value, because the other proxies still work.
async fn reseal_oidc_table(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
    table: &oidc_rows::Table,
) -> anyhow::Result<u32> {
    if !table_exists(conn, table.name).await? {
        return Ok(0);
    }
    let rows: Vec<(String, String)> = sqlx::query_as(table.select).fetch_all(&mut *conn).await?;
    let mut count = 0;
    for (id, data) in rows {
        let resealed = match oidc_rows::reseal(keys, table, &id, &data) {
            Ok(Some(resealed)) => resealed,
            Ok(None) => continue,
            Err(err) => {
                let table = table.name;
                error!(table, %id, "cannot seal the OIDC client secret with the new key: {err:#}");
                continue;
            }
        };
        sqlx::query(table.update)
            .bind(resealed)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        count += 1;
    }
    Ok(count)
}

async fn reseal_oidc_secrets(
    conn: &mut SqliteConnection,
    keys: &ClusterKeys,
) -> anyhow::Result<u32> {
    let mut count = 0;
    for table in oidc_rows::TABLES {
        count += reseal_oidc_table(conn, keys, table)
            .await
            .context(table.name)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sqlite::SqliteStorage;
    use crate::config::storage::Storage as _;
    use crate::platform::Platform;
    use crate::platform::tests::{TempDir, platform};
    use base64::{Engine as _, engine::general_purpose};
    use r3v3rs3_api::platform::{
        AppRequest, AppSource, AppSpec, BackupConfig, EnvEntry, LOCAL_TARGET,
    };
    use std::sync::Arc;
    use std::task::Poll;

    fn test_spec(image: &str, port: u16) -> anyhow::Result<AppSpec> {
        Ok(AppSpec {
            source: AppSource::Image {
                image: image.parse()?,
            },
            port,
            domains: Vec::new(),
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
        })
    }

    async fn populate_test_app_secrets(
        platform: &Platform,
        app_id: ShortId,
    ) -> anyhow::Result<String> {
        platform
            .set_env(
                app_id,
                vec![EnvEntry {
                    key: "DB_PASSWORD".parse()?,
                    value: Some("super_secret_123".into()),
                    secret: true,
                }],
            )
            .await?;

        platform.set_git_token(app_id, "ghp_test_token_xyz").await?;
        platform.ensure_webhook_secret(app_id).await
    }

    async fn populate_test_app_and_settings(
        platform: &Platform,
    ) -> anyhow::Result<(ShortId, String)> {
        let app = platform
            .add_app(
                AppRequest {
                    name: "test-app".parse()?,
                    target: LOCAL_TARGET.parse()?,
                    spec: test_spec("nginx:alpine", 80)?,
                },
                1,
            )
            .await?;

        let webhook_sec = populate_test_app_secrets(platform, app.id).await?;

        let s3 = Some(r3v3rs3_api::platform::S3Config {
            endpoint: "https://s3.example.com/b".into(),
            region: "us-east-1".into(),
            prefix: "db".into(),
            access_key: "AKIA".into(),
            secret_key: "secret_s3_key".into(),
        });
        platform
            .set_backup_config(BackupConfig {
                s3,
                ..Default::default()
            })
            .await?;

        platform
            .add_registry(r3v3rs3_api::platform::RegistryRequest {
                server: "ghcr.io".into(),
                username: "octocat".into(),
                password: Some("ghp_secret".into()),
            })
            .await?;

        Ok((app.id, webhook_sec))
    }

    async fn verify_rotated_secrets(
        platform: &Platform,
        app_id: ShortId,
        expected_webhook: &str,
    ) -> anyhow::Result<()> {
        let stored_env = platform.store.env(app_id).await?;
        assert_eq!(stored_env.len(), 1);
        assert_eq!(stored_env[0].key, "DB_PASSWORD");
        assert_eq!(
            platform.open_value(app_id, &stored_env[0])?,
            "super_secret_123"
        );

        let git_tok = platform.git_token(app_id).await?;
        assert_eq!(git_tok.as_deref(), Some("ghp_test_token_xyz"));

        let opened_sec = platform.ensure_webhook_secret(app_id).await?;
        assert_eq!(opened_sec, expected_webhook);

        let opened_s3 = platform.s3_secret().await?;
        assert_eq!(opened_s3.as_deref(), Some("secret_s3_key"));

        let auth = platform
            .registry_auth_for_image("ghcr.io/octocat/app:v1")
            .await?;
        assert_eq!(auth.map(|a| a.password), Some("ghp_secret".to_string()));
        Ok(())
    }

    /// The platform of a server that starts on the files in `dir`.
    async fn restarted(dir: &Path) -> anyhow::Result<Arc<Platform>> {
        let (command, _) = tokio::sync::mpsc::channel(1);
        let config = r3v3rs3_api::app::AppConfig {
            platform: r3v3rs3_api::platform::PlatformConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let platform = Platform::open(&config, dir, command, None, None).await?;
        Ok(Arc::new(platform))
    }

    fn rotation(
        platform: &Arc<Platform>,
    ) -> impl Future<Output = anyhow::Result<KeyRotationReport>> {
        run_key_rotation(platform.store.pool(), &platform.config_dir, &platform.keys)
    }

    /// Runs the future until its poll number `polls` and drops it then, as a crash stops it.
    async fn stop_after<T>(polls: usize, future: impl Future<Output = T>) -> Option<T> {
        let mut future = std::pin::pin!(future);
        let mut left = polls;
        std::future::poll_fn(|cx| {
            if left == 0 {
                return Poll::Ready(None);
            }
            left -= 1;
            future.as_mut().poll(cx).map(Some)
        })
        .await
    }

    async fn loaded_acme_entries(dir: &Path) -> anyhow::Result<serde_json::Value> {
        let storage = SqliteStorage::open(dir).await?;
        let entries = storage.load_acmes().await;
        storage.pool().close().await;
        Ok(serde_json::to_value(entries)?)
    }

    /// Saves an ACME entry and returns the entries that the server must load.
    async fn saved_acme_entries(dir: &Path) -> anyhow::Result<serde_json::Value> {
        let storage = SqliteStorage::open(dir).await?;
        let entry = acme_entry()?;
        storage.save_acme(&entry).await?;
        storage.pool().close().await;
        Ok(serde_json::json!([entry]))
    }

    /// Starts the server again after a rotation that stopped, and checks that it opens every
    /// secret and finished the rotation.
    async fn restarted_with_secrets(
        dir: &Path,
        (app_id, webhook): (ShortId, &str),
        entries: &serde_json::Value,
    ) -> anyhow::Result<Arc<Platform>> {
        let platform = restarted(dir).await?;
        verify_rotated_secrets(&platform, app_id, webhook).await?;
        assert_eq!(&loaded_acme_entries(dir).await?, entries);
        assert!(!dir.join("r3v3rs3.key.new").try_exists()?);
        Ok(platform)
    }

    /// Requirement: a rotation that stops at any moment, for example at a crash, loses no secret,
    /// and the next start finishes it.
    #[tokio::test]
    async fn a_rotation_that_stops_anywhere_keeps_every_secret() -> anyhow::Result<()> {
        let (mut platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        let entries = saved_acme_entries(&dir.0).await?;

        for polls in 1..2000 {
            let finished = stop_after(polls, rotation(&platform)).await;
            platform.close().await;
            platform = restarted_with_secrets(&dir.0, (app_id, &webhook), &entries)
                .await
                .context(format!("the rotation stopped after {polls} polls"))?;
            if let Some(report) = finished {
                report?;
                assert!(polls > 1, "the test needs a rotation that it can stop");
                return Ok(());
            }
        }
        anyhow::bail!("the rotation did not finish")
    }

    async fn sealed_values(platform: &Platform) -> anyhow::Result<Vec<Vec<u8>>> {
        let query = "SELECT value FROM app_env UNION ALL SELECT value FROM app_secrets
             UNION ALL SELECT secret FROM registries";
        let pool = platform.store.pool();
        Ok(sqlx::query_scalar(query).fetch_all(pool).await?)
    }

    /// Adds a registry whose password is sealed with a key that the server does not have.
    async fn add_unknown_registry(platform: &Platform) -> anyhow::Result<ShortId> {
        let registry = platform
            .add_registry(r3v3rs3_api::platform::RegistryRequest {
                server: "registry.example.com".into(),
                username: "octocat".into(),
                password: Some("other".into()),
            })
            .await?;
        let key = parse_key_file(&new_key_file()?)?;
        let aad = crate::platform::registries::registry_aad(registry.id);
        sqlx::query("UPDATE registries SET secret = ? WHERE id = ?")
            .bind(ClusterKeys::new(vec![key])?.seal(&aad, b"other")?)
            .bind(registry.id.to_string())
            .execute(platform.store.pool())
            .await?;
        Ok(registry.id)
    }

    /// Checks that a rotation fails at an unknown registry and changes neither a stored value nor
    /// the key. Returns the registry and the key.
    async fn check_refused_rotation(
        platform: &Arc<Platform>,
        key_file: &Path,
    ) -> anyhow::Result<(ShortId, String)> {
        let unknown = add_unknown_registry(platform).await?;
        let values = sealed_values(platform).await?;
        let key = std::fs::read_to_string(key_file)?;
        let refused = platform.rotate_platform_key().await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(sealed_values(platform).await? == values, "a value changed");
        assert_eq!(std::fs::read_to_string(key_file)?, key);
        Ok((unknown, key))
    }

    /// Requirement: a rotation that cannot finish changes nothing, and the secrets that are saved
    /// before and after it open after a restart. It finishes once its obstacle is gone.
    #[tokio::test]
    async fn a_secret_that_does_not_open_stops_the_rotation_without_a_change() -> anyhow::Result<()>
    {
        let (platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        let key_file = dir.0.join(KEY_FILE);
        let (unknown, key) = check_refused_rotation(&platform, &key_file).await?;
        populate_test_app_secrets(&platform, app_id).await?;
        platform.close().await;

        let platform = restarted(&dir.0).await?;
        verify_rotated_secrets(&platform, app_id, &webhook).await?;
        platform.delete_registry(unknown).await?;
        platform.rotate_platform_key().await?;
        assert_ne!(std::fs::read_to_string(&key_file)?, key);
        verify_rotated_secrets(&platform, app_id, &webhook).await
    }

    /// Requirement: two administrators who rotate the key at the same time lose no secret.
    #[tokio::test]
    async fn two_rotations_at_once_keep_every_secret() -> anyhow::Result<()> {
        let (mut platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        for _ in 0..10 {
            let (first, second) = tokio::join!(
                platform.rotate_platform_key(),
                platform.rotate_platform_key()
            );
            assert_ne!(first?.new_key_id, second?.new_key_id);
            platform.close().await;
            platform = restarted(&dir.0).await?;
            verify_rotated_secrets(&platform, app_id, &webhook).await?;
        }
        Ok(())
    }

    fn numbered_env(round: usize) -> anyhow::Result<Vec<EnvEntry>> {
        (0..40)
            .map(|index| {
                Ok(EnvEntry {
                    key: format!("KEY_{index}").parse()?,
                    value: Some(format!("value-{round}")),
                    secret: true,
                })
            })
            .collect()
    }

    /// Requirement: a value that the user saves while a rotation runs stays the saved value.
    #[tokio::test]
    async fn a_value_saved_during_a_rotation_stays() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (app_id, _) = populate_test_app_and_settings(&platform).await?;
        for round in 0..20 {
            let (rotated, saved) = tokio::join!(
                platform.rotate_platform_key(),
                platform.set_env(app_id, numbered_env(round)?)
            );
            rotated?;
            saved?;
            let stored = platform.store.env(app_id).await?;
            assert_eq!(stored.len(), 40);
            for var in &stored {
                assert_eq!(
                    platform.open_value(app_id, var)?,
                    format!("value-{round}"),
                    "{}",
                    var.key
                );
            }
        }
        Ok(())
    }

    async fn backup(dir: &Path) -> anyhow::Result<Vec<u8>> {
        let path = dir.join("backup.r3bundle");
        crate::platform::disaster_recovery::write_bundle(dir, &path, "restore-passphrase", false)
            .await?;
        Ok(std::fs::read(path)?)
    }

    async fn restore(dir: &Path, bundle: &[u8]) -> anyhow::Result<()> {
        use crate::platform::dr_restore::{apply_pending_restore, stage_restore};
        std::fs::create_dir_all(dir)?;
        let path = dir.join("restore.r3bundle");
        std::fs::write(&path, bundle)?;
        stage_restore(dir, &path, Some("restore-passphrase"))
            .await?
            .commit()?;
        apply_pending_restore(dir).await
    }

    /// Requirement: a disaster recovery backup from before a rotation restores the secrets also on
    /// the server that rotated its key. Its key is then also the key before the last rotation.
    #[tokio::test]
    async fn a_backup_from_before_the_rotation_restores_the_secrets() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        let bundle = backup(&dir.0).await?;
        platform.rotate_platform_key().await?;
        platform.close().await;

        restore(&dir.0, &bundle).await?;
        let platform = restarted(&dir.0).await?;
        verify_rotated_secrets(&platform, app_id, &webhook).await
    }

    /// Restores the backup on a new server and checks that it opens every secret.
    async fn check_on_a_new_server(
        bundle: &[u8],
        (app_id, webhook): (ShortId, &str),
    ) -> anyhow::Result<()> {
        let name = format!("r3v3rs3-new-server-{:x}", rand::random::<u64>());
        let dir = TempDir(std::env::temp_dir().join(name));
        restore(&dir.0, bundle).await?;
        let platform = restarted(&dir.0).await?;
        verify_rotated_secrets(&platform, app_id, webhook).await?;
        platform.close().await;
        Ok(())
    }

    /// Requirement: a disaster recovery backup opens its own secrets on a new server. The files of
    /// this server are those of a crash between the transaction and the rename of the new key.
    #[tokio::test]
    async fn a_backup_of_an_unfinished_rotation_restores_the_secrets() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        platform.rotate_platform_key().await?;
        platform.close().await;
        let key = dir.0.join(KEY_FILE);
        std::fs::rename(&key, dir.0.join("r3v3rs3.key.new"))?;
        std::fs::rename(dir.0.join("r3v3rs3.key.old"), &key)?;

        let bundle = backup(&dir.0).await?;
        check_on_a_new_server(&bundle, (app_id, &webhook)).await
    }

    /// Requirement: a backup opens its own secrets, also when a whole rotation runs between two of
    /// its steps.
    #[tokio::test]
    async fn a_backup_during_a_rotation_restores_the_secrets() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let (app_id, webhook) = populate_test_app_and_settings(&platform).await?;
        for polls in 1..200 {
            let mut running = std::pin::pin!(backup(&dir.0));
            let finished = stop_after(polls, running.as_mut()).await;
            rotation(&platform).await?;
            let Some(bundle) = finished else {
                check_on_a_new_server(&running.await?, (app_id, &webhook))
                    .await
                    .context(format!("the rotation ran after {polls} polls"))?;
                continue;
            };
            bundle?;
            assert!(polls > 1, "the test needs a backup that it can stop");
            return Ok(());
        }
        anyhow::bail!("the backup did not finish")
    }

    #[tokio::test]
    async fn key_rotation_reseals_all_secrets_and_persists_old_key() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let (app_id, webhook_sec) = populate_test_app_and_settings(&platform).await?;

        let report = platform.rotate_platform_key().await?;
        assert_eq!(report.resealed_app_env, 1);
        assert_eq!(report.resealed_app_secrets, 2);
        assert_eq!(report.resealed_settings, 1);
        assert_eq!(report.resealed_registries, 1);
        assert_eq!(report.resealed_env_groups, 0);
        assert_eq!(report.resealed_webhooks, 0);
        assert_eq!(report.resealed_dns_credentials, 0);

        verify_rotated_secrets(&platform, app_id, &webhook_sec).await?;

        assert!(tokio::fs::try_exists(dir.0.join(KEY_FILE)).await?);
        assert!(tokio::fs::try_exists(dir.0.join("r3v3rs3.key.old")).await?);

        platform.close().await;
        let platform = restarted(&dir.0).await?;
        verify_rotated_secrets(&platform, app_id, &webhook_sec).await
    }

    async fn saved_dns_credential(
        storage: &SqliteStorage,
    ) -> anyhow::Result<(ShortId, r3v3rs3_api::acme::DnsProvider)> {
        let id: ShortId = "dns1".parse()?;
        let provider = r3v3rs3_api::acme::DnsProvider::Token(r3v3rs3_api::acme::TokenProvider {
            provider: r3v3rs3_api::acme::TokenApi::Cloudflare,
            api_token: "mock-cf-token-12345".into(),
            api_url: None,
        });
        storage
            .save_dns_credential(id, "Cloudflare DNS", &provider)
            .await?;
        Ok((id, provider))
    }

    /// Requirement: the running server reads its DNS credentials and ACME entries at any time, also
    /// right after a rotation.
    #[tokio::test]
    async fn the_running_server_opens_its_credentials_after_a_rotation() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        let entry = acme_entry()?;
        storage.save_acme(&entry).await?;
        let (cred_id, provider) = saved_dns_credential(&storage).await?;

        let report = platform.rotate_platform_key().await?;
        assert_eq!(report.resealed_dns_credentials, 1);

        let entries = serde_json::to_value(storage.load_acmes().await)?;
        assert_eq!(entries, serde_json::json!([entry]));
        let loaded = storage
            .dns_provider_of(cred_id)
            .await?
            .context("missing credential")?;
        assert_eq!(loaded, provider);

        Ok(())
    }

    fn acme_entry() -> anyhow::Result<crate::certs::acme::AcmeEntry> {
        let key = rcgen::KeyPair::generate()?;
        let key = general_purpose::URL_SAFE_NO_PAD.encode(key.serialize_der());
        Ok(serde_json::from_value(serde_json::json!({
            "id": "acme1",
            "provider": "Let's Encrypt",
            "renewal_days": 60,
            "identifiers": ["example.com"],
            "challenge_type": "http-01",
            "account": {
                "id": "https://acme.example/acct/1",
                "key_pkcs8": key,
                "directory": "https://acme.example/directory",
            },
        }))?)
    }

    /// Stores an entry that is sealed with a key the server does not have.
    async fn insert_unknown_entry(pool: &SqlitePool) -> anyhow::Result<String> {
        let key = parse_key_file(&new_key_file()?)?;
        let sealed = ClusterKeys::new(vec![key])?.seal_text("acme-config/acme2", b"{}")?;
        sqlx::query("INSERT INTO acme_configs (id, domain, data, updated_at) VALUES (?, ?, ?, 1)")
            .bind("acme2")
            .bind("example.com")
            .bind(&sealed)
            .execute(pool)
            .await?;
        Ok(sealed)
    }

    /// The ACME entries that a restarted server loads, and the stored value of `acme2`.
    async fn restarted_acme_entries(
        dir: &Path,
    ) -> anyhow::Result<(Vec<crate::certs::acme::AcmeEntry>, String)> {
        let storage = SqliteStorage::open(dir).await?;
        let stored = sqlx::query_scalar("SELECT data FROM acme_configs WHERE id = 'acme2'")
            .fetch_one(storage.pool())
            .await?;
        Ok((storage.load_acmes().await, stored))
    }

    /// The key directory keeps the current key and the one before it, so an entry that a rotation
    /// leaves out is lost after the second one. An entry that does not open must stop neither the
    /// rotation nor the other entries, and its value must stay for the key that opens it.
    #[tokio::test]
    async fn acme_entries_open_after_two_key_rotations() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        let entry = acme_entry()?;
        storage.save_acme(&entry).await?;
        let unknown = insert_unknown_entry(storage.pool()).await?;

        platform.rotate_platform_key().await?;
        let report = platform.rotate_platform_key().await?;

        let (loaded, stored) = restarted_acme_entries(&dir.0).await?;
        assert_eq!(serde_json::to_value(loaded)?, serde_json::json!([entry]));
        assert_eq!(report.resealed_acme_configs, 1);
        assert_eq!(stored, unknown);
        Ok(())
    }

    /// Source: the second factor of an account must work after any number of rotations, and the
    /// key directory keeps only the current key and the one before it. So a seed that a rotation
    /// leaves out is lost after the second one. An account without a seed has nothing to seal.
    #[tokio::test]
    async fn the_totp_seed_of_an_account_opens_after_two_key_rotations() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        let admin = r3v3rs3_api::auth::Role::Admin;
        let alice = storage
            .add_account("alice", "password-1", true, admin)
            .await?;
        storage
            .add_account("bob", "password-2", false, admin)
            .await?;
        assert!(alice.totp.is_some(), "alice has no seed");

        let report = rotate_twice(&platform).await?;

        let restarted = SqliteStorage::open(&dir.0).await?;
        let mut accounts = restarted.load_accounts().await?;
        let stored = accounts.remove("alice").and_then(|account| account.totp);
        assert_eq!(stored, alice.totp);
        assert_eq!(report.resealed_account_totp, 1);
        Ok(())
    }

    fn oidc(client_id: &str, client_secret: &str) -> r3v3rs3_api::policy::AuthPolicy {
        let oidc = r3v3rs3_api::policy::OidcAuth {
            issuer_url: "https://idp.example.com".into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scopes: vec!["openid".into()],
            ..Default::default()
        };
        r3v3rs3_api::policy::AuthPolicy::Oidc(Box::new(oidc))
    }

    /// Source: an OIDC sign-in must work after any number of rotations, and the key directory
    /// keeps only the current key and the one before it. So a client secret that a rotation
    /// leaves out is lost after the second one. It covers the three places that hold one, and
    /// the proxy settings of an app must not hold their secret as plain text either.
    #[tokio::test]
    async fn the_oidc_client_secrets_open_after_two_key_rotations() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let (app, _) = populate_test_app_and_settings(&platform).await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        let (proxies, lists, settings) = oidc_entries()?;
        storage.save_proxies(&proxies).await?;
        let row = saved_app_proxy_settings(&storage, &lists, app, &settings).await?;
        assert!(!row.contains("app-client-secret"), "{row}");

        let report = rotate_twice(&platform).await?;

        let restarted = SqliteStorage::open(&dir.0).await?;
        assert_eq!(restarted.load_proxies().await, proxies);
        assert_eq!(restarted.load_access_lists().await, lists);
        let stored = restarted.load_app_proxy_settings().await?;
        assert_eq!(stored.get(&app), Some(&settings));
        assert_eq!(report.resealed_oidc_secrets, 3);
        Ok(())
    }

    /// Saves the access lists and the proxy settings of the app, and gives the JSON that the
    /// database holds for the settings.
    async fn saved_app_proxy_settings(
        storage: &SqliteStorage,
        lists: &[r3v3rs3_api::access_list::AccessListEntry],
        app: ShortId,
        settings: &r3v3rs3_api::app_proxy::AppProxySettings,
    ) -> anyhow::Result<String> {
        storage.save_access_lists(lists).await?;
        storage.save_app_proxy_settings(app, settings).await?;
        let row = sqlx::query_scalar("SELECT data FROM app_proxy_settings")
            .fetch_one(storage.pool())
            .await?;
        Ok(row)
    }

    /// A proxy, an access list and the proxy settings of an app, each with its own OIDC client.
    fn oidc_entries() -> anyhow::Result<(
        Vec<r3v3rs3_api::proxy::ProxyEntry>,
        Vec<r3v3rs3_api::access_list::AccessListEntry>,
        r3v3rs3_api::app_proxy::AppProxySettings,
    )> {
        use r3v3rs3_api::access_list::{AccessList, AccessListEntry};
        use r3v3rs3_api::app_proxy::AppProxySettings;
        use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind};

        let http = HttpProxy {
            auth: oidc("proxy-client", "proxy-client-secret"),
            ..Default::default()
        };
        let proxy = Proxy {
            active: true,
            name: "site".into(),
            ports: vec![],
            kind: ProxyKind::Http(Box::new(http)),
        };
        let proxies = vec![ProxyEntry::from(("px1".parse()?, proxy))];
        let lists = vec![AccessListEntry {
            id: "al1".parse()?,
            list: AccessList {
                name: "Office".into(),
                ip_filter: Default::default(),
                auth: oidc("list-client", "list-client-secret"),
            },
        }];
        let settings = AppProxySettings {
            auth: Some(oidc("app-client", "app-client-secret")),
            ..Default::default()
        };
        Ok((proxies, lists, settings))
    }

    /// Stores a deployment of the app with `env` as its copy of the environment.
    async fn deployment_with_env(
        platform: &Platform,
        app: ShortId,
        env: &[StoredEnv],
    ) -> anyhow::Result<ShortId> {
        let app = platform.store.app(app).await?.context("missing app")?;
        let trigger = r3v3rs3_api::platform::DeploymentTrigger::Manual;
        let deployment =
            crate::platform::store::NewDeployment::new(&app, trigger, "alice", &app.spec, env)?;
        platform.store.insert_deployment(&deployment).await?;
        Ok(deployment.id)
    }

    async fn env_copy(platform: &Platform, deployment: ShortId) -> anyhow::Result<Vec<StoredEnv>> {
        let snapshot = platform.store.deployment_snapshot(deployment).await?;
        Ok(snapshot.context("missing deployment")?.1)
    }

    /// A copy of the environment that a key outside the key directory sealed.
    fn env_of_an_unknown_key(app: ShortId) -> anyhow::Result<Vec<StoredEnv>> {
        let other_key = ClusterKeys::new(vec![parse_key_file(&new_key_file()?)?])?;
        Ok(vec![StoredEnv {
            key: "DB_PASSWORD".into(),
            sealed: other_key.seal(&env_aad(app, "DB_PASSWORD"), b"other")?,
            secret: true,
        }])
    }

    /// The values of the copy of the environment of a deployment.
    async fn opened_env_copy(
        platform: &Platform,
        app: ShortId,
        deployment: ShortId,
    ) -> anyhow::Result<Vec<String>> {
        let copy = env_copy(platform, deployment).await?;
        copy.iter()
            .map(|var| platform.open_value(app, var))
            .collect()
    }

    /// The report of the second of two rotations. After it no key file holds the first key.
    async fn rotate_twice(platform: &Arc<Platform>) -> anyhow::Result<KeyRotationReport> {
        platform.rotate_platform_key().await?;
        platform.rotate_platform_key().await
    }

    /// Source: a rollback and a redeploy run the copy of the environment of an older deployment,
    /// and the key directory keeps only the current key and the one before it. So a copy that a
    /// rotation leaves out is lost after the second one. A copy that no key opens must stop
    /// neither the rotation nor the other copies, and its value must stay for the key that opens
    /// it.
    #[tokio::test]
    async fn the_environment_of_a_deployment_opens_after_two_key_rotations() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (app, _) = populate_test_app_and_settings(&platform).await?;
        let env = platform.store.env(app).await?;
        let deployed = deployment_with_env(&platform, app, &env).await?;
        let unknown = env_of_an_unknown_key(app)?;
        let lost = deployment_with_env(&platform, app, &unknown).await?;

        let report = rotate_twice(&platform).await?;

        let values = opened_env_copy(&platform, app, deployed).await?;
        assert_eq!(values, ["super_secret_123"]);
        assert_eq!(report.resealed_deployment_env, 1);
        assert_eq!(env_copy(&platform, lost).await?, unknown);
        Ok(())
    }

    /// The key directory keeps the current key and the one before it, so a secret of the server
    /// settings that a rotation leaves out is lost after the second one.
    #[tokio::test]
    async fn the_secrets_of_the_settings_open_after_two_key_rotations() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let storage = SqliteStorage::open(&dir.0).await?;
        let mut config = r3v3rs3_api::app::AppConfig::default();
        config.geoip.license_key = Some("maxmind-license-value-0001".into());
        config.discovery.etcd.password = Some("etcd-password-value-0001".into());
        storage.save_app_config(&config).await?;

        platform.rotate_platform_key().await?;
        let report = platform.rotate_platform_key().await?;

        let restarted = SqliteStorage::open(&dir.0).await?;
        assert_eq!(restarted.load_app_config().await, config);
        assert_eq!(report.resealed_config_secrets, 2);
        Ok(())
    }
}
