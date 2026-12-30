//! The OAuth 2.1 authorization server that protects the MCP endpoint of the admin API.
//!
//! A pre-registered client starts the authorization code flow with PKCE. The account signs in
//! through the WebUI session, approves the client on a plain form, and the client trades the
//! code for an opaque access token with a refresh token at the token endpoint. The tokens and
//! dynamically registered clients are persisted in SQLite (`platform.db`), so restarts and updates
//! preserve authorized sessions. A client that is not in the configured list registers itself
//! through RFC 7591.

use super::openapi::ErrorResponses;
use super::{AppError, AppState};
use crate::accounts::Caller;
use crate::audit::AuditRecord;
use crate::proxy::http::client_ip::ProxiedClient;
use crate::proxy::http::page::PagePreferences;
use crate::security::ban::ban_wait;
use crate::security::login_attempts::retry_after_seconds;
use crate::server::rpc::auth::GetPlatform;
use axum::{
    Extension, Json,
    extract::{
        ConnectInfo, Form, Query, RawQuery, State,
        rejection::{FormRejection, JsonRejection},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};
use axum_extra::extract::CookieJar;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use r3v3rs3_api::app::{McpClientConfig, McpConfig, McpSession, is_loopback_host};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::percent;
use rand::distr::{Alphanumeric, SampleString};
use sailfish::TemplateOnce;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{Row as _, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tracing::info;

/// The lifetime of an authorization code. RFC 6749 recommends 10 minutes.
const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// The lifetime of an access token. The client refreshes it afterwards.
const ACCESS_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);
/// The lifetime of a refresh token.
const REFRESH_TOKEN_LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long a rotated refresh token still returns the pair that its first use issued. A client
/// that lost the response (a dropped connection, a crash before it stored the pair) retries with
/// the old token; without this window the retry would look like a stolen token and end the
/// session.
const REFRESH_RETRY_WINDOW_SECS: u64 = 30;
/// The scopes of an access token. `read` sees the state, `edit` also changes it.
pub const SCOPES: [&str; 2] = ["read", "edit"];

const TOKEN_LENGTH: usize = 48;
const MAX_GRANTS: usize = 1024;

use crate::platform::store::{SCHEMA_CLIENTS, SCHEMA_TOKENS};

/// The authorization code that a consent approved, before the client trades it.
#[derive(Debug, Clone)]
struct AuthorizationCode {
    expires_at: u64,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    username: String,
    /// When the account approved the consent, in Unix milliseconds. The tokens of the code keep
    /// it, so a change of the account after the consent also ends them.
    authorized_at: u64,
}

/// One signed-in MCP client. The access token is the key of the map.
#[derive(Debug, Clone)]
pub struct AccessToken {
    pub id: String,
    expires_at: u64,
    refresh_expires_at: u64,
    client_id: String,
    username: String,
    pub scope: String,
    refresh_token: String,
    /// When the account approved the consent of the token family, in Unix milliseconds (rows of
    /// earlier releases hold seconds). A refresh keeps it.
    created_at: u64,
    /// A revoked grant gives no access. It stays only while the database keeps its row.
    revoked: bool,
}

impl AccessToken {
    /// The username of the account that approved the grant.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// When the account approved the consent of the token family, in Unix milliseconds, or in
    /// seconds for a grant that an earlier release stored.
    pub fn created_at(&self) -> u64 {
        self.created_at
    }
}

async fn db_save_client(pool: &SqlitePool, client: &McpClientConfig) -> anyhow::Result<()> {
    let uris = serde_json::to_string(&client.redirect_uris)?;
    let now = unix_now() as i64;
    sqlx::query(
        "INSERT INTO mcp_clients (id, name, redirect_uris, created_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, redirect_uris = excluded.redirect_uris",
    )
    .bind(&client.id)
    .bind(&client.name)
    .bind(uris)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn db_save_token(
    pool: &SqlitePool,
    grant: &AccessToken,
    access_token: &str,
) -> anyhow::Result<()> {
    let now = unix_now() as i64;
    sqlx::query(
        "INSERT INTO mcp_tokens (id, access_token, refresh_token, client_id, username, scope, expires_at, refresh_expires_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&grant.id)
    .bind(access_token)
    .bind(&grant.refresh_token)
    .bind(&grant.client_id)
    .bind(&grant.username)
    .bind(&grant.scope)
    .bind(grant.expires_at as i64)
    .bind(grant.refresh_expires_at as i64)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn db_delete_token(pool: &SqlitePool, access_or_refresh: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mcp_tokens WHERE access_token = ? OR refresh_token = ?")
        .bind(access_or_refresh)
        .bind(access_or_refresh)
        .execute(pool)
        .await?;
    Ok(())
}

async fn db_delete_session(pool: &SqlitePool, id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mcp_tokens WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn db_delete_client(pool: &SqlitePool, id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mcp_clients WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn db_purge_expired(pool: &SqlitePool, now: i64) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mcp_tokens WHERE refresh_expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(())
}

/// The longest stored form of the redirect URIs of a client within the limits: a JSON string
/// writes a byte as at most six characters.
const MAX_STORED_REDIRECT_URIS: i64 =
    (MAX_REDIRECT_URIS * (6 * MAX_REDIRECT_URI_LENGTH + 3)) as i64;

/// Deletes the clients that an older release stored far above the limits, so a start does not
/// read them into memory.
async fn db_delete_oversized_clients(pool: &SqlitePool) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM mcp_clients WHERE length(name) > ? OR length(redirect_uris) > ?")
        .bind(MAX_CLIENT_NAME_LENGTH as i64)
        .bind(MAX_STORED_REDIRECT_URIS)
        .execute(pool)
        .await?;
    Ok(())
}

async fn db_load_clients(pool: &SqlitePool) -> anyhow::Result<HashMap<String, DynamicClientEntry>> {
    db_delete_oversized_clients(pool).await?;
    let rows = sqlx::query("SELECT id, name, redirect_uris, created_at FROM mcp_clients")
        .fetch_all(pool)
        .await?;
    let mut clients = HashMap::new();
    for row in rows {
        let id: String = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        let uris_raw: String = row.try_get("redirect_uris")?;
        let created_at: i64 = row.try_get("created_at")?;
        let redirect_uris: Vec<String> = serde_json::from_str(&uris_raw).unwrap_or_default();
        // A client that an older release stored without the limits is deleted.
        if !within_registration_limits(&name, &redirect_uris) {
            tracing::warn!(client = %id, "a registered MCP client exceeds the limits and is deleted");
            db_delete_client(pool, &id).await?;
            continue;
        }
        let created = created_at as u64;
        clients.insert(
            id.clone(),
            DynamicClientEntry {
                config: McpClientConfig {
                    id,
                    name,
                    redirect_uris,
                },
                created_at: created,
                seq: 0,
            },
        );
    }
    Ok(clients)
}

type LoadedTokens = (
    HashMap<String, AccessToken>,
    HashMap<String, String>,
    HashMap<String, String>,
);

fn hash_token(token: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(token.as_bytes())))
}

fn ensure_token_hash(token: &str) -> String {
    if token.starts_with("sha256:") {
        token.to_string()
    } else {
        hash_token(token)
    }
}

fn row_to_token(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<(String, String, AccessToken), sqlx::Error> {
    let id: String = row.try_get("id")?;
    let access_token: String = row.try_get("access_token")?;
    let refresh_token: String = row.try_get("refresh_token")?;
    let expires_at: i64 = row.try_get("expires_at")?;
    let refresh_expires_at: i64 = row.try_get("refresh_expires_at")?;
    let created_at: i64 = row.try_get("created_at")?;
    let access_hash = ensure_token_hash(&access_token);
    let refresh_hash = ensure_token_hash(&refresh_token);
    let grant = AccessToken {
        id,
        expires_at: expires_at as u64,
        refresh_expires_at: refresh_expires_at as u64,
        client_id: row.try_get("client_id")?,
        username: row.try_get("username")?,
        scope: row.try_get("scope")?,
        refresh_token: refresh_hash.clone(),
        created_at: created_at as u64,
        revoked: false,
    };
    Ok((access_hash, refresh_hash, grant))
}

async fn db_load_tokens(pool: &SqlitePool, now: i64) -> anyhow::Result<LoadedTokens> {
    let rows = sqlx::query(
        "SELECT id, access_token, refresh_token, client_id, username, scope, expires_at, refresh_expires_at, created_at \
         FROM mcp_tokens WHERE refresh_expires_at > ?",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut tokens = HashMap::new();
    let mut refresh = HashMap::new();
    let mut by_id = HashMap::new();
    for row in rows {
        if let Ok((access, ref_tok, grant)) = row_to_token(&row) {
            by_id.insert(grant.id.clone(), access.clone());
            refresh.insert(ref_tok, access.clone());
            tokens.insert(access, grant);
        }
    }
    Ok((tokens, refresh, by_id))
}

/// The value of a database call. A failure goes to the log and gives the empty value.
fn or_warn<T: Default>(result: anyhow::Result<T>, action: &str) -> T {
    result.unwrap_or_else(|err| {
        tracing::warn!(%err, action, "a database call of the MCP authorizations failed");
        T::default()
    })
}

const CONSENT_CSRF_LIFETIME: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct DynamicClientEntry {
    pub config: McpClientConfig,
    pub created_at: u64,
    pub seq: u64,
}

#[derive(Debug, Clone)]
struct ConsentCsrf {
    username: String,
    session_token_hash: String,
    expires_at: u64,
}

/// The outcome of attempting to rotate an OAuth 2.1 refresh token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    Invalid,
    Reused,
}

/// The codes and tokens of the signed-in MCP clients, in memory and backed by SQLite.
#[derive(Default)]
pub struct McpAuthorizations {
    pool: Option<SqlitePool>,
    codes: HashMap<String, AuthorizationCode>,
    tokens: HashMap<String, AccessToken>,
    refresh: HashMap<String, String>,
    by_id: HashMap<String, String>,
    rotated_refresh: HashMap<String, (String, u64)>,
    /// The pair that the first use of a rotated refresh token issued, for the retry window. Kept
    /// in memory only: it holds plaintext tokens, so it is never persisted or logged.
    recent_rotations: HashMap<String, RecentRotation>,
    /// The clients that registered themselves through RFC 7591.
    clients: HashMap<String, DynamicClientEntry>,
    csrf_tokens: HashMap<String, ConsentCsrf>,
    client_seq: u64,
}

/// The response of a refresh, kept for `REFRESH_RETRY_WINDOW_SECS`.
struct RecentRotation {
    issued: IssuedTokens,
    /// The hash of the refresh token in `issued`, to check that the pair is still live.
    refresh_hash: String,
    rotated_at: u64,
}

/// The limit of the dynamically registered clients, like `MAX_GRANTS` for the tokens.
const MAX_CLIENTS: usize = 256;

impl McpAuthorizations {
    /// Whether authorizations are backed by a persistent database.
    pub fn is_persistent(&self) -> bool {
        self.pool.is_some()
    }

    /// Creates an instance using an existing, shared SQLite connection pool.
    pub async fn from_pool(pool: SqlitePool) -> anyhow::Result<Self> {
        sqlx::query(SCHEMA_CLIENTS).execute(&pool).await?;
        sqlx::query(SCHEMA_TOKENS).execute(&pool).await?;
        let now = unix_now() as i64;
        or_warn(db_purge_expired(&pool, now).await, "purge expired tokens");
        let clients = or_warn(db_load_clients(&pool).await, "load the clients");
        let client_seq = clients.len() as u64;
        let (tokens, refresh, by_id) = or_warn(db_load_tokens(&pool, now).await, "load the tokens");
        Ok(Self {
            pool: Some(pool),
            codes: HashMap::new(),
            tokens,
            refresh,
            by_id,
            rotated_refresh: HashMap::new(),
            recent_rotations: HashMap::new(),
            clients,
            csrf_tokens: HashMap::new(),
            client_seq,
        })
    }

    /// Opens the SQLite database at `path`, ensures tables exist, loads saved clients and tokens,
    /// and purges expired records.
    pub async fn open(path: &std::path::Path) -> anyhow::Result<Self> {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePool::connect_with(options).await?;
        Self::from_pool(pool).await
    }

    /// Lists active authorized MCP client sessions for the admin WebUI.
    pub fn list_sessions(&self, config_clients: &[McpClientConfig]) -> Vec<McpSession> {
        let now = unix_now();
        let mut sessions = Vec::new();
        for grant in self.tokens.values() {
            if grant.refresh_expires_at > now {
                let client_name = McpClientConfig::find(config_clients, &grant.client_id)
                    .map(|c| c.name.clone())
                    .or_else(|| {
                        self.clients
                            .get(&grant.client_id)
                            .map(|c| c.config.name.clone())
                    })
                    .unwrap_or_else(|| grant.client_id.clone());
                sessions.push(McpSession {
                    id: grant.id.clone(),
                    client_id: grant.client_id.clone(),
                    client_name,
                    username: grant.username.clone(),
                    scope: grant.scope.clone(),
                    created_at: unix_secs_of(grant.created_at),
                    expires_at: grant.expires_at,
                    refresh_expires_at: grant.refresh_expires_at,
                });
            }
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        sessions
    }

    /// Revokes an active authorized MCP client session by id. Its access ends before the database
    /// call. When the database keeps the session, the caller gets the error and the session stays in
    /// the list for another try, because the next start would load it again.
    pub async fn revoke_session(&mut self, session_id: &str) -> anyhow::Result<bool> {
        let Some(access_token) = self.by_id.get(session_id).cloned() else {
            return Ok(false);
        };
        if let Some(grant) = self.tokens.get_mut(&access_token) {
            grant.revoked = true;
            self.refresh.remove(&grant.refresh_token);
        }
        if let Some(pool) = &self.pool {
            db_delete_session(pool, session_id).await?;
        }
        self.tokens.remove(&access_token);
        self.by_id.remove(session_id);
        Ok(true)
    }

    /// Registers a client of the dynamic registration and returns its `client_id`.
    /// Evicts the oldest idle client if the client table has reached MAX_CLIENTS.
    ///
    /// A registration never expires by age: an MCP client such as Claude Code stores its
    /// `client_id` and reuses it for every later sign-in, and RFC 7591 gives a public client no
    /// way to learn that the server dropped it.
    pub async fn register_client(&mut self, mut client: McpClientConfig) -> Option<String> {
        if self.clients.len() >= MAX_CLIENTS {
            let evict_id = self.find_eviction_candidate()?;
            self.evict_client(&evict_id).await;
        }
        let id = format!("mcp-{}", new_token().to_lowercase());
        client.id = id.clone();
        let now = unix_now();
        let seq = self.client_seq;
        self.client_seq = self.client_seq.wrapping_add(1);
        if let Some(pool) = &self.pool
            && let Err(err) = db_save_client(pool, &client).await
        {
            tracing::warn!(err = %err, "failed to persist registered MCP client");
        }
        self.clients.insert(
            id.clone(),
            DynamicClientEntry {
                config: client,
                created_at: now,
                seq,
            },
        );
        Some(id)
    }

    fn active_clients(&self, now: u64) -> HashSet<String> {
        self.codes
            .values()
            .filter(|c| c.expires_at > now)
            .map(|c| c.client_id.clone())
            .chain(
                self.tokens
                    .values()
                    .filter(|t| t.refresh_expires_at > now)
                    .map(|t| t.client_id.clone()),
            )
            .collect()
    }

    fn find_eviction_candidate(&self) -> Option<String> {
        let now = unix_now();
        let active = self.active_clients(now);
        let mut idle = self
            .clients
            .iter()
            .filter(|(id, _)| !active.contains(*id))
            .min_by_key(|(_, entry)| (entry.created_at, entry.seq))
            .map(|(id, _)| id.clone());
        if idle.is_none() {
            idle = self
                .clients
                .iter()
                .min_by_key(|(_, entry)| (entry.created_at, entry.seq))
                .map(|(id, _)| id.clone());
        }
        idle
    }

    pub async fn evict_client(&mut self, id: &str) {
        self.clients.remove(id);
        self.revoke_client_grants(id).await;
        if let Some(pool) = &self.pool {
            or_warn(db_delete_client(pool, id).await, "delete a client");
        }
    }

    async fn revoke_client_grants(&mut self, client_id: &str) {
        self.codes.retain(|_, code| code.client_id != client_id);
        let token_hashes: Vec<String> = self
            .tokens
            .iter()
            .filter(|(_, grant)| grant.client_id == client_id)
            .map(|(hash, _)| hash.clone())
            .collect();
        for hash in token_hashes {
            if let Some(grant) = self.tokens.remove(&hash) {
                self.refresh.remove(&grant.refresh_token);
                self.by_id.remove(&grant.id);
                if let Some(pool) = &self.pool {
                    or_warn(db_delete_token(pool, &hash).await, "delete a token");
                }
            }
        }
    }

    /// The dynamically registered client with this id, if one exists.
    pub fn dynamic_client(&self, id: &str) -> Option<McpClientConfig> {
        self.clients.get(id).map(|e| e.config.clone())
    }

    /// Stores an approved authorization code.
    fn issue_code(&mut self, grant: AuthorizationCode) -> String {
        self.cleanup();
        let code = new_token();
        self.codes.insert(code.clone(), grant);
        code
    }

    /// Trades an authorization code for tokens after the PKCE check.
    async fn exchange_code(
        &mut self,
        code: &str,
        client_id: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> Result<(String, IssuedTokens), StatusCode> {
        let grant = self.codes.remove(code).filter(|grant| {
            grant.expires_at > unix_now()
                && grant.client_id == client_id
                && grant.redirect_uri == redirect_uri
        });
        let Some(grant) = grant else {
            return Err(StatusCode::BAD_REQUEST);
        };
        let actual = challenge_of(code_verifier);
        if !bool::from(actual.as_bytes().ct_eq(grant.code_challenge.as_bytes())) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let username = grant.username.clone();
        let issued = self
            .issue_tokens_with_session(
                None,
                &grant.client_id,
                &grant.scope,
                &grant.username,
                grant.authorized_at,
            )
            .await;
        Ok((username, issued))
    }

    /// Issues a fresh pair of tokens for the account and persists them.
    #[cfg(test)]
    async fn issue_tokens(&mut self, client_id: &str, scope: &str, username: &str) -> IssuedTokens {
        self.issue_tokens_with_session(None, client_id, scope, username, crate::clock::unix_ms())
            .await
    }

    /// Issues tokens for the consent that the account approved at `authorized_at` (Unix ms).
    async fn issue_tokens_with_session(
        &mut self,
        session_id: Option<&str>,
        client_id: &str,
        scope: &str,
        username: &str,
        authorized_at: u64,
    ) -> IssuedTokens {
        let access_token = new_token();
        let refresh_token = new_token();
        let access_hash = hash_token(&access_token);
        let refresh_hash = hash_token(&refresh_token);
        let now = unix_now();
        let id = match session_id {
            Some(sid) => sid.to_string(),
            None => format!(
                "mcp-{}",
                &hex::encode(Sha256::digest(access_token.as_bytes()))[..16]
            ),
        };
        let grant = AccessToken {
            id: id.clone(),
            expires_at: now + ACCESS_TOKEN_LIFETIME.as_secs(),
            refresh_expires_at: now + REFRESH_TOKEN_LIFETIME.as_secs(),
            client_id: client_id.to_string(),
            username: username.to_string(),
            scope: scope.to_string(),
            refresh_token: refresh_hash.clone(),
            created_at: authorized_at,
            revoked: false,
        };
        if let Some(pool) = &self.pool
            && let Err(err) = db_save_token(pool, &grant, &access_hash).await
        {
            tracing::warn!(err = %err, "failed to persist issued MCP token");
        }
        self.tokens.insert(access_hash.clone(), grant);
        self.refresh.insert(refresh_hash, access_hash.clone());
        self.by_id.insert(id, access_hash);
        IssuedTokens {
            access_token,
            token_type: "Bearer",
            refresh_token,
            expires_in: ACCESS_TOKEN_LIFETIME.as_secs(),
            scope: scope.to_string(),
        }
    }

    async fn check_token_reuse(&mut self, ref_hash: &str, now: u64) -> Result<(), RefreshError> {
        if let Some((session_id, exp)) = self.rotated_refresh.get(ref_hash)
            && *exp > now
        {
            tracing::warn!(
                session_id = %session_id,
                "refresh token reuse detected; revoking compromised token family"
            );
            let sid = session_id.clone();
            or_warn(self.revoke_session(&sid).await, "delete a reused session");
            return Err(RefreshError::Reused);
        }
        Ok(())
    }

    /// The pair that an earlier use of `ref_hash` issued, while a client may still be retrying
    /// that use. It answers only when all three hold: the retry is inside the window, the pair is
    /// still the live pair of its session (no later refresh, revoke or eviction replaced it),
    /// and `allowed` still accepts the account. It mints and persists nothing.
    fn replay_recent_rotation(
        &mut self,
        ref_hash: &str,
        now: u64,
        allowed: &impl Fn(&str, u64) -> bool,
    ) -> Option<IssuedTokens> {
        self.recent_rotations
            .retain(|_, r| now.saturating_sub(r.rotated_at) <= REFRESH_RETRY_WINDOW_SECS);
        let recent = self.recent_rotations.get(ref_hash)?;
        let access = self.refresh.get(&recent.refresh_hash)?;
        let grant = self.tokens.get(access)?;
        if grant.refresh_expires_at <= now || !allowed(&grant.username, grant.created_at) {
            return None;
        }
        Some(recent.issued.clone())
    }

    /// Keeps the response of a refresh for the retry window and drops the answers that expired.
    fn remember_rotation(&mut self, ref_hash: String, issued: &IssuedTokens, now: u64) {
        self.recent_rotations
            .retain(|_, r| now.saturating_sub(r.rotated_at) <= REFRESH_RETRY_WINDOW_SECS);
        self.recent_rotations.insert(
            ref_hash,
            RecentRotation {
                issued: issued.clone(),
                refresh_hash: hash_token(&issued.refresh_token),
                rotated_at: now,
            },
        );
    }

    /// The client that a refresh token belongs to, also for a token that was rotated.
    fn refresh_client(&self, refresh_token: &str) -> Option<&str> {
        let hash = hash_token(refresh_token);
        let access = match self.refresh.get(&hash) {
            Some(access) => access,
            None => {
                let (session, _) = self.rotated_refresh.get(&hash)?;
                self.by_id.get(session)?
            }
        };
        self.tokens
            .get(access)
            .map(|grant| grant.client_id.as_str())
    }

    /// Rotates the tokens of a refresh token: both tokens get fresh values and keep the consent
    /// time. A retry of the same token inside `REFRESH_RETRY_WINDOW_SECS` gets the pair that the
    /// first use issued. Later, it revokes the entire token family as a reused token, as does an
    /// `allowed(username, consent time)` that says the account changed after the consent.
    async fn refresh_tokens(
        &mut self,
        refresh_token: &str,
        allowed: impl Fn(&str, u64) -> bool,
    ) -> Result<IssuedTokens, RefreshError> {
        let ref_hash = hash_token(refresh_token);
        let now = unix_now();
        if let Some(issued) = self.replay_recent_rotation(&ref_hash, now, &allowed) {
            return Ok(issued);
        }
        self.check_token_reuse(&ref_hash, now).await?;
        let access = self
            .refresh
            .remove(&ref_hash)
            .ok_or(RefreshError::Invalid)?;
        let grant = self.tokens.remove(&access).ok_or(RefreshError::Invalid)?;
        self.by_id.remove(&grant.id);
        if let Some(pool) = &self.pool
            && let Err(err) = db_delete_token(pool, &ref_hash).await
        {
            tracing::warn!(err = %err, "failed to delete rotated MCP refresh token");
        }
        if grant.refresh_expires_at <= now || !allowed(&grant.username, grant.created_at) {
            return Err(RefreshError::Invalid);
        }
        let session_id = grant.id.clone();
        self.rotated_refresh.insert(
            ref_hash.clone(),
            (session_id.clone(), grant.refresh_expires_at),
        );
        if self.rotated_refresh.len() > 1000 {
            self.rotated_refresh.retain(|_, (_, exp)| *exp > now);
        }
        let issued = self
            .issue_tokens_with_session(
                Some(&session_id),
                &grant.client_id,
                &grant.scope,
                &grant.username,
                grant.created_at,
            )
            .await;
        self.remember_rotation(ref_hash, &issued, now);
        Ok(issued)
    }

    /// Validates an access token and returns the client that it belongs to.
    pub fn verify(&self, token: &str) -> Option<&AccessToken> {
        let hash = hash_token(token);
        self.tokens
            .get(&hash)
            .filter(|grant| !grant.revoked && grant.expires_at > unix_now())
    }

    /// Issues an anti-CSRF token for the OAuth consent page, bound to the user session.
    pub fn issue_consent_csrf(&mut self, username: &str, session_token: &str) -> String {
        self.cleanup();
        let token = new_token();
        self.csrf_tokens.insert(
            token.clone(),
            ConsentCsrf {
                username: username.to_string(),
                session_token_hash: hash_token(session_token),
                expires_at: unix_now() + CONSENT_CSRF_LIFETIME.as_secs(),
            },
        );
        token
    }

    /// Verifies and consumes a single-use anti-CSRF token.
    pub fn verify_and_consume_csrf(
        &mut self,
        csrf_token: &str,
        username: &str,
        session_token: Option<&str>,
    ) -> bool {
        let Some(csrf) = self.csrf_tokens.remove(csrf_token) else {
            return false;
        };
        if csrf.expires_at <= unix_now() || csrf.username != username {
            return false;
        }
        if let Some(session) = session_token
            && !session.is_empty()
            && csrf.session_token_hash != hash_token(session)
        {
            return false;
        }
        true
    }

    /// Drops the expired codes and tokens.
    fn cleanup(&mut self) {
        let now = unix_now();
        self.csrf_tokens.retain(|_, csrf| csrf.expires_at > now);
        self.rotated_refresh.retain(|_, (_, exp)| *exp > now);
        self.recent_rotations
            .retain(|_, r| now.saturating_sub(r.rotated_at) <= REFRESH_RETRY_WINDOW_SECS);
        if self.codes.len() + self.tokens.len() < MAX_GRANTS {
            return;
        }
        self.codes.retain(|_, grant| grant.expires_at > now);
        let expired: Vec<String> = self
            .tokens
            .iter()
            .filter(|(_, grant)| grant.refresh_expires_at <= now)
            .map(|(token, _)| token.clone())
            .collect();
        for token in expired {
            if let Some(grant) = self.tokens.remove(&token) {
                self.refresh.remove(&grant.refresh_token);
                self.by_id.remove(&grant.id);
            }
        }
        if let Some(pool) = &self.pool {
            let pool = pool.clone();
            tokio::spawn(async move {
                or_warn(
                    db_purge_expired(&pool, now as i64).await,
                    "purge expired tokens",
                );
            });
        }
    }
}

/// The body of a successful token response.
#[derive(Debug, Clone, Serialize)]
struct IssuedTokens {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    refresh_token: String,
    scope: String,
}

/// The query of the authorization request.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AuthorizeQuery {
    pub client_id: String,
    pub redirect_uri: String,
    /// Required: `code`. A request without it goes back to the client with an error.
    pub response_type: Option<String>,
    /// The opaque value that the response echoes back.
    pub state: Option<String>,
    /// The PKCE challenge of the client. Required: a request without it goes back to the client
    /// with an error.
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    /// The scopes of the token, separated by spaces. The default is `read`.
    pub scope: Option<String>,
}

/// The submitted consent form.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ConsentForm {
    pub client_id: String,
    pub redirect_uri: String,
    /// The `state` of the authorization request, empty when it had none.
    #[serde(default)]
    pub state: String,
    pub code_challenge: String,
    pub scope: String,
    /// The name of the submit button. A refusal also submits the form.
    pub decision: String,
    /// The anti-CSRF token generated on consent page render.
    #[serde(default)]
    pub csrf_token: String,
    /// Set by the consent page: the `grant_*` checkboxes then pick the granted scopes out of
    /// `scope`. A form without it grants `scope` as it is.
    #[serde(default)]
    pub scope_choice: Option<String>,
    /// The checkbox of the `read` scope.
    #[serde(default)]
    pub grant_read: Option<String>,
    /// The checkbox of the `edit` scope.
    #[serde(default)]
    pub grant_edit: Option<String>,
}

impl ConsentForm {
    /// The scopes that the account granted: the requested scopes, narrowed to the checked boxes
    /// when the consent page offered the choice.
    fn granted_scope(&self) -> String {
        let requested = scopes_of(&Some(self.scope.clone()));
        if self.scope_choice.is_none() {
            return requested.join(" ");
        }
        requested
            .into_iter()
            .filter(|scope| match scope.as_str() {
                "read" => self.grant_read.is_some(),
                "edit" => self.grant_edit.is_some(),
                _ => false,
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// The form of the token request.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TokenForm {
    pub grant_type: String,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub client_id: Option<String>,
    pub code_verifier: Option<String>,
    pub refresh_token: Option<String>,
}

fn unix_now() -> u64 {
    crate::clock::unix_ms() / 1000
}

/// Unix seconds of a grant time, which is in milliseconds, or in seconds for a grant that an
/// earlier release stored.
fn unix_secs_of(timestamp: u64) -> u64 {
    if timestamp >= 10_000_000_000 {
        timestamp / 1000
    } else {
        timestamp
    }
}

fn new_token() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), TOKEN_LENGTH)
}

/// The S256 challenge of a PKCE verifier.
fn challenge_of(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The public origin that OAuth clients see: the public URL of the server, or the forwarded
/// headers when it is not set. The headers are a weak fallback, because the proxy of the
/// server rewrites the `Host` header of the upstream request to the upstream address.
async fn origin_of(state: &AppState, headers: &HeaderMap) -> String {
    match public_url(state).await {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => base_origin(headers),
    }
}

/// The origin of the admin API, from the forwarded headers or from the host of the request.
fn base_origin(headers: &HeaderMap) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .filter(|s| matches!(*s, "http" | "https"))
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|h| is_valid_host_header(h))
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn is_valid_host_header(host: &str) -> bool {
    if host.is_empty() || host.len() > 255 {
        return false;
    }
    if host.contains(|c: char| {
        c.is_ascii_whitespace()
            || c.is_ascii_control()
            || matches!(c, '"' | '\\' | '\'' | '<' | '>' | '/' | '?' | '#')
    }) {
        return false;
    }
    url::Url::parse(&format!("http://{host}")).is_ok()
}

/// The registered client of an authorization request, when it may use the redirect URI. A client
/// lives in the `config` list or registered itself dynamically.
fn authorizing_client(
    config: &McpConfig,
    dynamic: Option<&McpClientConfig>,
    id: &str,
    redirect_uri: &str,
) -> Result<McpClientConfig, Error> {
    let client = find_client(config, dynamic, id)?;
    if !client.allows_redirect(redirect_uri) {
        return Err(Error::McpRedirectInvalid);
    }
    Ok(client)
}

/// Checks that the response type, the PKCE parameters and the scopes are the ones that the server
/// supports. The error is a code of RFC 6749 section 4.1.2.1.
fn validate_authorize_shape(query: &AuthorizeQuery) -> Result<(), &'static str> {
    match query.response_type.as_deref().unwrap_or_default() {
        "code" => {}
        "" => return Err("invalid_request"),
        _ => return Err("unsupported_response_type"),
    }
    let challenge = query.code_challenge.as_deref().unwrap_or_default();
    if query.code_challenge_method.as_deref() != Some("S256")
        || !(43..=128).contains(&challenge.len())
    {
        return Err("invalid_request");
    }
    validate_scope(&query.scope)
}

fn validate_scope(scope: &Option<String>) -> Result<(), &'static str> {
    if scopes_of(scope)
        .iter()
        .any(|scope| !SCOPES.contains(&scope.as_str()))
    {
        return Err("invalid_scope");
    }
    Ok(())
}

/// Sends the browser back to the client with the error of an invalid request. Anybody can register
/// a client, so a remote address gets the redirect only when it belongs to a client of the
/// settings; otherwise the address of the panel would lead to any site (RFC 9700 section 4.11.2).
fn refuse_authorization(
    config: &McpConfig,
    query: &AuthorizeQuery,
    code: &str,
) -> Result<Response, AppError> {
    let configured = McpClientConfig::find(&config.clients, &query.client_id).is_some();
    if !configured && !is_loopback_uri(&query.redirect_uri) {
        return Err(Error::McpGrantInvalid.into());
    }
    let state = query.state.as_deref().unwrap_or_default();
    let target = consent_redirect_uri(&query.redirect_uri, state, "error", code);
    Ok(Redirect::to(&target).into_response())
}

fn is_loopback_uri(uri: &str) -> bool {
    url::Url::parse(uri).is_ok_and(|url| url.host_str().is_some_and(is_loopback_host))
}

/// The client with this id from the configured list or from the dynamic registrations.
fn find_client(
    config: &McpConfig,
    dynamic: Option<&McpClientConfig>,
    id: &str,
) -> Result<McpClientConfig, Error> {
    if !config.enabled {
        return Err(Error::McpDisabled);
    }
    match McpClientConfig::find(&config.clients, id) {
        Some(client) => Ok(client.clone()),
        None => dynamic
            .filter(|client| client.id == id)
            .cloned()
            .ok_or_else(|| Error::McpClientUnknown { id: id.to_string() }),
    }
}

/// The normalized scope list of a request. A request without scopes asks for every scope; the
/// consent page lets the account uncheck the ones it does not grant, and the role of the account
/// still limits what the token can do.
fn scopes_of(scope: &Option<String>) -> Vec<String> {
    let scopes: Vec<String> = scope
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if scopes.is_empty() {
        SCOPES.iter().map(|scope| scope.to_string()).collect()
    } else {
        scopes
    }
}

/// The metadata of the authorization server, per RFC 8414.
#[utoipa::path(
    get,
    path = "/.well-known/oauth-authorization-server",
    tag = "mcp",
    operation_id = "get_oauth_authorization_server_metadata",
    security(()),
    responses((status = 200, description = "The authorization server metadata."))
)]
pub async fn authorization_server_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let origin = origin_of(&state, &headers).await;
    Json(json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "registration_endpoint": format!("{origin}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": SCOPES,
    }))
    .into_response()
}

/// The metadata of the MCP endpoint at the address that RFC 9728 section 3.1 derives from its URL.
#[utoipa::path(
    get,
    path = "/.well-known/oauth-protected-resource/api/mcp",
    tag = "mcp",
    operation_id = "get_mcp_protected_resource_metadata",
    security(()),
    responses((status = 200, description = "The protected resource metadata."))
)]
pub async fn mcp_resource_metadata(state: State<AppState>, headers: HeaderMap) -> Response {
    protected_resource_metadata(state, headers).await
}

/// The metadata of the protected MCP resource, per RFC 9728, for a client that asks at the root.
#[utoipa::path(
    get,
    path = "/.well-known/oauth-protected-resource",
    tag = "mcp",
    operation_id = "get_oauth_protected_resource_metadata",
    security(()),
    responses((status = 200, description = "The protected resource metadata."))
)]
pub async fn protected_resource_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let origin = origin_of(&state, &headers).await;
    Json(json!({
        "resource": format!("{origin}/api/mcp"),
        "authorization_servers": [origin],
        "scopes_supported": SCOPES,
        "bearer_methods_supported": ["header"],
    }))
    .into_response()
}

/// The consent form of the authorization request. The account approves a registered client.
#[utoipa::path(
    get,
    path = "/authorize",
    tag = "mcp",
    operation_id = "authorize_mcp_client",
    security(()),
    params(AuthorizeQuery),
    responses(
        (status = 200, description = "The consent form.", content_type = "text/html"),
        (status = 303, description = "The redirect to the sign-in page, when the browser has no session, or to the client with the error of an invalid request."),
        ErrorResponses
    )
)]
pub async fn authorize(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<AuthorizeQuery>,
) -> Result<Response, AppError> {
    let session_cookie = jar.get(super::auth::ADMIN_SESSION_COOKIE);
    let caller = match session_cookie {
        Some(cookie) => super::auth::session_caller(&state, cookie.value())
            .await
            .ok(),
        None => None,
    };
    let Some(caller) = caller else {
        return Ok(login_redirect(raw_query.as_deref()));
    };
    let session_token = session_cookie.map(|c| c.value()).unwrap_or_default();
    let mut data = state.data.lock().await;
    let config = data.config.mcp.clone();
    let dynamic = data.mcp.dynamic_client(&query.client_id);
    let client = authorizing_client(
        &config,
        dynamic.as_ref(),
        &query.client_id,
        &query.redirect_uri,
    )?;
    if let Err(code) = validate_authorize_shape(&query) {
        return refuse_authorization(&config, &query, code);
    }
    let csrf_token = data.mcp.issue_consent_csrf(&caller.username, session_token);
    drop(data);
    let scopes = scopes_of(&query.scope);
    let preferences = PagePreferences::from_headers(&headers);
    let body = render_consent_page(&client, &caller, &query, &scopes, &csrf_token, preferences)
        .map_err(|err| anyhow::anyhow!("failed to render the consent page: {err}"))?;
    let mut response = Html(body).into_response();
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    Ok(response)
}

fn login_redirect(raw_query: Option<&str>) -> Response {
    let target = match raw_query {
        Some(q) => format!("/oauth/authorize?{q}"),
        None => "/oauth/authorize".to_string(),
    };
    let redirect = format!(
        "/login?redirect={}",
        utf8_percent_encode(&target, NON_ALPHANUMERIC)
    );
    Redirect::to(&redirect).into_response()
}

/// One scope of the consent form.
struct ConsentScope {
    name: String,
    label: String,
    description: &'static str,
}

/// The labels and descriptions of the requested scopes in the selected language.
fn consent_scopes(locale: Locale, scopes: &[String]) -> Vec<ConsentScope> {
    scopes
        .iter()
        .map(|scope| {
            let (label, description) = match scope.as_str() {
                "read" => (
                    locale.t("consent.scope_read_label").to_string(),
                    locale.t("consent.scope_read_desc"),
                ),
                "edit" => (
                    locale.t("consent.scope_edit_label").to_string(),
                    locale.t("consent.scope_edit_desc"),
                ),
                other => (other.to_string(), locale.t("consent.scope_other_desc")),
            };
            ConsentScope {
                name: scope.clone(),
                label,
                description,
            }
        })
        .collect()
}

/// The consent page in the language and theme of the WebUI cookies.
#[derive(TemplateOnce)]
#[template(path = "consent.stpl")]
struct ConsentTemplate<'a> {
    client_name: &'a str,
    client_id: &'a str,
    redirect_uri: &'a str,
    username: &'a str,
    scopes: Vec<ConsentScope>,
    scope: String,
    csrf_token: &'a str,
    state: &'a str,
    code_challenge: &'a str,
    preferences: PagePreferences,
}

fn render_consent_page(
    client: &McpClientConfig,
    caller: &Caller,
    query: &AuthorizeQuery,
    scopes: &[String],
    csrf_token: &str,
    preferences: PagePreferences,
) -> Result<String, sailfish::RenderError> {
    ConsentTemplate {
        client_name: &client.name,
        client_id: &query.client_id,
        redirect_uri: &query.redirect_uri,
        username: &caller.username,
        scopes: consent_scopes(preferences.locale, scopes),
        scope: scopes.join(" "),
        csrf_token,
        state: query.state.as_deref().unwrap_or_default(),
        code_challenge: query.code_challenge.as_deref().unwrap_or_default(),
        preferences,
    }
    .render_once()
}

/// The public URL of the server: the `public_url` setting, or the legacy value that the platform
/// store still holds on an install that has not saved the setting yet. It works with the
/// platform off, like the `Origin` check of the session middleware.
async fn public_url(state: &AppState) -> Option<String> {
    if let Some(url) = state.data.lock().await.config.public_url.as_ref() {
        return Some(url.to_string());
    }
    if let Ok(platform) = state.call_system(GetPlatform).await
        && let Ok(platform) = platform.get()
    {
        platform.public_url().map(|u| u.to_string())
    } else {
        None
    }
}

/// The redirect URI with the answer of the authorization: `code` or `error` as the `name`, and the
/// `state` when the request had one.
fn consent_redirect_uri(redirect_uri: &str, state: &str, name: &str, value: &str) -> String {
    let separator = if redirect_uri.contains('?') { '&' } else { '?' };
    let mut target = format!("{redirect_uri}{separator}{name}={}", percent::encode(value));
    if !state.is_empty() {
        target.push_str(&format!("&state={}", percent::encode(state)));
    }
    target
}

/// Issues the authorization code and sends the browser to the redirect URI.
#[utoipa::path(
    post,
    path = "/authorize",
    tag = "mcp",
    operation_id = "approve_mcp_client",
    request_body = ConsentForm,
    responses(
        (status = 303, description = "The redirect to the client with the code or an error."),
        ErrorResponses
    )
)]
pub async fn consent(
    State(state): State<AppState>,
    jar: CookieJar,
    headers: HeaderMap,
    axum::Extension(caller): axum::Extension<Caller>,
    Form(form): Form<ConsentForm>,
) -> Result<Response, AppError> {
    let public_url = public_url(&state).await;
    super::auth::verify_origin(&headers, public_url.as_deref())?;

    let session_token = jar
        .get(super::auth::ADMIN_SESSION_COOKIE)
        .map(|c| c.value());
    let mut data = state.data.lock().await;
    if !data
        .mcp
        .verify_and_consume_csrf(&form.csrf_token, &caller.username, session_token)
    {
        return Err(Error::Unauthorized.into());
    }

    let config = data.config.mcp.clone();
    let dynamic = data.mcp.dynamic_client(&form.client_id);
    let client = authorizing_client(
        &config,
        dynamic.as_ref(),
        &form.client_id,
        &form.redirect_uri,
    )?;
    drop(data);
    if !(43..=128).contains(&form.code_challenge.len())
        || validate_scope(&Some(form.scope.clone())).is_err()
    {
        return Err(Error::McpGrantInvalid.into());
    }
    let scope = form.granted_scope();
    if form.decision != "approve" || scope.is_empty() {
        return Ok(Redirect::to(&consent_redirect_uri(
            &form.redirect_uri,
            &form.state,
            "error",
            "access_denied",
        ))
        .into_response());
    }
    let code = state.data.lock().await.mcp.issue_code(AuthorizationCode {
        expires_at: unix_now() + CODE_LIFETIME.as_secs(),
        client_id: client.id.clone(),
        redirect_uri: form.redirect_uri.clone(),
        code_challenge: form.code_challenge.clone(),
        scope: scope.clone(),
        username: caller.username.clone(),
        authorized_at: crate::clock::unix_ms(),
    });
    state
        .record_audit(
            &caller.username,
            caller.client,
            AuditRecord::new(AuditAction::ApproveMcpClient)
                .id(client.id.clone())
                .summary(format!("{} ({scope})", client.name)),
        )
        .await;
    info!(client = %client.id, "an MCP client was approved");
    Ok(Redirect::to(&consent_redirect_uri(
        &form.redirect_uri,
        &form.state,
        "code",
        &code,
    ))
    .into_response())
}

/// The body of an OAuth error response.
fn oauth_error(code: &'static str, description: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": code, "error_description": description })),
    )
        .into_response()
}

/// The RFC 7591 registration request.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegistrationBody {
    /// The name that the consent form shows.
    pub client_name: Option<String>,
    /// The redirect URIs of the client. `http` stays allowed on the loopback addresses only,
    /// enforced at the authorization request like for the configured clients.
    #[serde(default)]
    #[schema(required = true)]
    pub redirect_uris: Vec<String>,
    pub grant_types: Option<Vec<String>>,
    pub response_types: Option<Vec<String>>,
    pub token_endpoint_auth_method: Option<String>,
}

/// Validates a registration request and returns the client to store. Per RFC 7591 the
/// response errors carry `invalid_redirect_uri` and `invalid_client_metadata`.
fn validate_registration(
    body: &RegistrationBody,
) -> Result<McpClientConfig, (&'static str, String)> {
    let redirect_uris = validate_redirect_uris(&body.redirect_uris)?;
    validate_client_metadata(body)?;
    Ok(McpClientConfig {
        id: String::new(),
        name: body
            .client_name
            .clone()
            .unwrap_or_else(|| "MCP client".into()),
        redirect_uris,
    })
}

/// The limits of a registration. Nobody signs in to register, and the server keeps every client
/// in memory and in the database, so a client must stay small.
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 2048;
const MAX_CLIENT_NAME_LENGTH: usize = 256;
/// The largest body of a registration request.
pub const MAX_REGISTRATION_BODY: usize = 32 * 1024;

/// Whether the name and the redirect URIs of a client are within the limits of a registration.
fn within_registration_limits(name: &str, uris: &[String]) -> bool {
    name.len() <= MAX_CLIENT_NAME_LENGTH
        && uris.len() <= MAX_REDIRECT_URIS
        && uris.iter().all(|uri| uri.len() <= MAX_REDIRECT_URI_LENGTH)
}

/// Every redirect URI of a registration must be https or loopback http without fragment.
fn validate_redirect_uris(uris: &[String]) -> Result<Vec<String>, (&'static str, String)> {
    if uris.is_empty() {
        return Err((
            "invalid_redirect_uri",
            "the request lists no redirect URI".into(),
        ));
    }
    if !within_registration_limits("", uris) {
        return Err((
            "invalid_redirect_uri",
            format!(
                "at most {MAX_REDIRECT_URIS} redirect URIs of at most {MAX_REDIRECT_URI_LENGTH} bytes each are accepted"
            ),
        ));
    }
    for uri in uris {
        validate_one_redirect_uri(uri)?;
    }
    Ok(uris.to_vec())
}

fn validate_one_redirect_uri(uri: &str) -> Result<(), (&'static str, String)> {
    let Ok(parsed) = url::Url::parse(uri) else {
        return Err((
            "invalid_redirect_uri",
            format!("{uri} is not an absolute URI"),
        ));
    };
    if parsed.fragment().is_some() {
        return Err((
            "invalid_redirect_uri",
            format!("{uri} must not contain a URI fragment"),
        ));
    }
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if parsed.host_str().is_some_and(is_loopback_host) => Ok(()),
        "http" => Err((
            "invalid_redirect_uri",
            format!("{uri} uses plaintext http on a non-loopback address"),
        )),
        _ => Err((
            "invalid_redirect_uri",
            format!("{uri} must use https, or http on loopback"),
        )),
    }
}

/// The grant types, the response types and the auth method of a registration stay inside
/// what the server supports.
fn validate_client_metadata(body: &RegistrationBody) -> Result<(), (&'static str, String)> {
    let name = body.client_name.as_deref().unwrap_or_default();
    if !within_registration_limits(name, &[]) {
        return Err((
            "invalid_client_metadata",
            format!("the client name holds more than {MAX_CLIENT_NAME_LENGTH} bytes"),
        ));
    }
    let grants = body.grant_types.clone().unwrap_or_else(|| {
        vec![
            "authorization_code".to_string(),
            "refresh_token".to_string(),
        ]
    });
    if grants
        .iter()
        .any(|grant| grant != "authorization_code" && grant != "refresh_token")
    {
        return Err((
            "invalid_client_metadata",
            "only authorization_code and refresh_token are supported".into(),
        ));
    }
    if let Some(types) = &body.response_types
        && types.iter().any(|kind| kind != "code")
    {
        return Err((
            "invalid_client_metadata",
            "only the code response type is supported".into(),
        ));
    }
    if let Some(method) = &body.token_endpoint_auth_method
        && method != "none"
    {
        return Err((
            "invalid_client_metadata",
            "only the none auth method is supported".into(),
        ));
    }
    Ok(())
}

/// Registers an MCP client dynamically, per RFC 7591. The registration is stored in SQLite and
/// survives restarts; only the `MAX_CLIENTS` limit evicts it.
#[utoipa::path(
    post,
    path = "/register",
    tag = "mcp",
    operation_id = "register_oauth_client",
    security(()),
    request_body = RegistrationBody,
    responses((status = 201, description = "The registered client."), ErrorResponses)
)]
pub async fn register(
    State(state): State<AppState>,
    body: Result<Json<RegistrationBody>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        // The body is over the limit or did not arrive.
        Err(err @ JsonRejection::BytesRejection(_)) => return err.into_response(),
        Err(_) => {
            return oauth_error(
                "invalid_client_metadata",
                "the request is no JSON object with valid client metadata",
            );
        }
    };
    let config = state.data.lock().await.config.mcp.clone();
    if !config.enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "access_denied" })),
        )
            .into_response();
    }
    let client = match validate_registration(&body) {
        Ok(client) => client,
        Err((code, description)) => return oauth_error(code, &description),
    };
    let issued_at = unix_now();
    let mut data = state.data.lock().await;
    let Some(id) = data.mcp.register_client(client.clone()).await else {
        return oauth_error("invalid_client_metadata", "the registration list is full");
    };
    drop(data);
    info!(client = %id, "an MCP client registered itself");
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": id,
            "client_id_issued_at": issued_at,
            "client_name": client.name,
            "redirect_uris": client.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        })),
    )
        .into_response()
}

/// Trades an authorization code or a refresh token for tokens.
#[utoipa::path(
    post,
    path = "/token",
    tag = "mcp",
    operation_id = "issue_oauth_token",
    security(()),
    request_body = TokenForm,
    responses((status = 200, description = "The access and refresh tokens."), ErrorResponses)
)]
pub async fn token(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    proxied: Option<Extension<ProxiedClient>>,
    headers: HeaderMap,
    form: Result<Form<TokenForm>, FormRejection>,
) -> Response {
    let form = match form {
        Ok(Form(form)) => form,
        // The body is over the limit or did not arrive.
        Err(err @ FormRejection::BytesRejection(_)) => return err.into_response(),
        // A missing `grant_type`, a repeated parameter or another content type.
        Err(_) => return oauth_error("invalid_request", "the request is no valid token form"),
    };
    let ip = r3v3rs3_api::client_ip::canonical_client_ip(
        super::auth::resolve_client_ip(&state, &peer, &headers, proxied.as_deref()).await,
    );
    let config = {
        let data = state.data.lock().await;
        if let Err(err) = data.ip_bans.check_banned(&ip, Instant::now()) {
            let seconds = retry_after_seconds(ban_wait(&err));
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from(seconds))],
                Json(json!({ "error": "slow_down", "error_description": err.to_string() })),
            )
                .into_response();
        }
        data.config.mcp.clone()
    };
    if !config.enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "access_denied" })),
        )
            .into_response();
    }
    match form.grant_type.as_str() {
        "" => oauth_error("invalid_request", "the request misses grant_type"),
        "authorization_code" => trade_code(&state, &config, &form, ip).await,
        "refresh_token" => trade_refresh_token(&state, &form, ip).await,
        _ => oauth_error(
            "unsupported_grant_type",
            "only authorization_code and refresh_token",
        ),
    }
}

/// A parameter of the token request. One without a value counts as omitted (RFC 6749 section 3.2).
fn sent(parameter: &Option<String>) -> Option<&str> {
    parameter.as_deref().filter(|value| !value.is_empty())
}

/// The answer with the issued tokens. The middleware of the API adds `Cache-Control: no-store`;
/// RFC 6749 section 5.1 also requires `Pragma`.
fn issued_answer(issued: IssuedTokens) -> Response {
    (
        [(header::PRAGMA, HeaderValue::from_static("no-cache"))],
        Json(issued),
    )
        .into_response()
}

async fn trade_code(
    state: &AppState,
    config: &McpConfig,
    form: &TokenForm,
    ip: IpAddr,
) -> Response {
    let (Some(code), Some(redirect_uri), Some(client_id), Some(verifier)) = (
        sent(&form.code),
        sent(&form.redirect_uri),
        sent(&form.client_id),
        sent(&form.code_verifier),
    ) else {
        return oauth_error("invalid_request", "the code request misses a parameter");
    };
    let mut data = state.data.lock().await;
    let known = McpClientConfig::find(&config.clients, client_id).is_some()
        || data.mcp.dynamic_client(client_id).is_some();
    if !known {
        return oauth_error("invalid_client", "unknown client");
    }
    let traded = data
        .mcp
        .exchange_code(code, client_id, redirect_uri, verifier)
        .await;
    drop(data);
    match traded {
        Ok((_username, issued)) => issued_answer(issued),
        Err(_) => {
            record_token_failure(state, ip).await;
            oauth_error("invalid_grant", "the code is unknown, expired or used")
        }
    }
}

async fn trade_refresh_token(state: &AppState, form: &TokenForm, ip: IpAddr) -> Response {
    let Some(refresh_token) = sent(&form.refresh_token) else {
        return oauth_error("invalid_request", "the refresh request misses the token");
    };
    let accounts = state.accounts.clone();
    let allowed = |username: &str, authorized_at: u64| {
        let mut record = crate::sessions::SessionRecord::new(username);
        record.started_at = authorized_at;
        accounts.borrow().caller(&record).is_some()
    };
    let mut data = state.data.lock().await;
    // The token stays bound to its client (RFC 6749 section 10.4). The refusal leaves the grant.
    let foreign = match (
        sent(&form.client_id),
        data.mcp.refresh_client(refresh_token),
    ) {
        (Some(client), Some(owner)) => client != owner,
        _ => false,
    };
    let refreshed = if foreign {
        Err(RefreshError::Invalid)
    } else {
        data.mcp.refresh_tokens(refresh_token, allowed).await
    };
    drop(data);
    let description = match refreshed {
        Ok(issued) => return issued_answer(issued),
        Err(RefreshError::Reused) => "token reuse detected: the token family has been revoked",
        Err(RefreshError::Invalid) => "the refresh token is unknown, expired or of another client",
    };
    record_token_failure(state, ip).await;
    oauth_error("invalid_grant", description)
}

async fn record_token_failure(state: &AppState, ip: IpAddr) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    let data = state.data.lock().await;
    data.ip_bans
        .record_failure(ip, &data.config.admin, Instant::now());
}

/// Lists active authorized MCP client sessions.
#[utoipa::path(
    get,
    path = "/sessions",
    tag = "mcp",
    operation_id = "list_mcp_sessions",
    responses(
        (status = 200, description = "The active MCP sessions.", body = Vec<McpSession>),
        super::openapi::ErrorResponses
    )
)]
pub async fn list_mcp_sessions(
    State(state): State<AppState>,
    axum::Extension(caller): axum::Extension<Caller>,
) -> Result<Json<Vec<r3v3rs3_api::app::McpSession>>, AppError> {
    caller.authorize(crate::accounts::Permission::Admin)?;
    let data = state.data.lock().await;
    let sessions = data.mcp.list_sessions(&data.config.mcp.clients);
    Ok(Json(sessions))
}

/// Revokes an active authorized MCP client session by id.
#[utoipa::path(
    delete,
    path = "/sessions/{id}",
    tag = "mcp",
    operation_id = "revoke_mcp_session",
    params(("id" = String, Path, description = "The session id to revoke")),
    responses(
        (status = 200, description = "Session revoked successfully."),
        super::openapi::ErrorResponses
    )
)]
pub async fn revoke_mcp_session(
    State(state): State<AppState>,
    axum::Extension(caller): axum::Extension<Caller>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode, AppError> {
    caller.authorize(crate::accounts::Permission::Admin)?;
    let mut data = state.data.lock().await;
    match data.mcp.revoke_session(&id).await {
        Ok(true) => Ok(StatusCode::OK),
        Ok(false) => Err(AppError::NotFound),
        Err(err) => {
            tracing::error!(%err, session = %id, "failed to delete a revoked MCP session");
            Err(Error::FailedToDeleteMcpSession.into())
        }
    }
}

/// The 401 response that points the client at the resource metadata, per RFC 9728. Only a request
/// whose token was `refused` gets an error code (RFC 6750 section 3.1).
fn unauthorized(origin: &str, refused: bool) -> Response {
    let error = if refused {
        "error=\"invalid_token\", "
    } else {
        ""
    };
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response();
    let escaped_origin = escape_header_param(origin);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&format!(
            "Bearer {error}resource_metadata=\"{escaped_origin}/.well-known/oauth-protected-resource/api/mcp\", scope=\"{}\"",
            SCOPES.join(" ")
        ))
        .unwrap_or(HeaderValue::from_static("Bearer")),
    );
    response
}

fn escape_header_param(param: &str) -> String {
    param.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The caller of an MCP bearer token and its scopes: an OAuth access token with a live grant, or
/// an API token of an account, for a client that can only send a fixed header. A read API token
/// acts as a viewer, so it gets only the `read` scope.
async fn mcp_caller(state: &AppState, token: &str) -> Option<(Caller, String)> {
    let grant = {
        let data = state.data.lock().await;
        data.mcp.verify(token).map(|grant| {
            (
                grant.username.clone(),
                grant.scope.clone(),
                grant.created_at,
            )
        })
    };
    if let Some((username, scope, created_at)) = grant {
        let mut record = crate::sessions::SessionRecord::new(&username);
        record.started_at = created_at;
        let caller = state.accounts.borrow().caller(&record)?;
        // The read tools check only the role of the caller, so the scope must lower it here.
        let caller = super::auth::apply_scope_to_caller(caller, &scope);
        return Some((caller, scope));
    }
    let caller = super::auth::api_token_caller(state, token)?;
    let scope = match caller.role {
        r3v3rs3_api::auth::Role::Viewer => "read",
        _ => "read edit",
    };
    Some((caller, scope.to_string()))
}

/// The middleware of the MCP endpoint: the request needs an access token with a live grant of a
/// signed-in account, or an API token. The token scopes travel with the caller in the request
/// extensions.
pub async fn verify_bearer(
    State(state): State<AppState>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let config = state.data.lock().await.config.mcp.clone();
    if !config.enabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "access_denied" })),
        )
            .into_response();
    }
    let origin = origin_of(&state, &headers).await;
    let Some(token) = super::auth::bearer_token(&headers) else {
        return unauthorized(&origin, false);
    };
    let Some((mut caller, scope)) = mcp_caller(&state, token).await else {
        return unauthorized(&origin, true);
    };
    let proxied = request.extensions().get::<ProxiedClient>();
    caller.client = Some(super::auth::resolve_client_ip(&state, &addr, &headers, proxied).await);
    request.extensions_mut().insert(caller);
    request.extensions_mut().insert(super::McpScope(scope));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:46492"));
        headers
    }

    #[test]
    fn the_origin_falls_back_to_the_forwarded_headers() {
        assert_eq!(base_origin(&headers()), "https://127.0.0.1:46492");

        let mut bad_host = HeaderMap::new();
        bad_host.insert(
            header::HOST,
            HeaderValue::from_static("evil.com\", test=\"1"),
        );
        assert_eq!(base_origin(&bad_host), "http://localhost");

        let mut space_host = HeaderMap::new();
        space_host.insert(header::HOST, HeaderValue::from_static("evil.com foo"));
        assert_eq!(base_origin(&space_host), "http://localhost");
    }

    #[test]
    fn unauthorized_escapes_origin_quotes() {
        let resp = unauthorized("http://evil.com\"inj", false);
        let header = resp.headers().get(header::WWW_AUTHENTICATE).unwrap();
        let val = header.to_str().unwrap();
        assert!(val.contains(
            r#"resource_metadata="http://evil.com\"inj/.well-known/oauth-protected-resource/api/mcp""#
        ));
    }

    #[test]
    fn a_registration_needs_a_redirect_uri() {
        let body = RegistrationBody {
            client_name: None,
            redirect_uris: Vec::new(),
            grant_types: None,
            response_types: None,
            token_endpoint_auth_method: None,
        };
        assert_eq!(
            validate_registration(&body).unwrap_err().0,
            "invalid_redirect_uri"
        );
    }

    #[test]
    fn a_registration_rejects_an_unknown_grant_type() {
        let body = RegistrationBody {
            client_name: None,
            redirect_uris: vec!["http://127.0.0.1:8765/callback".to_string()],
            grant_types: Some(vec!["client_credentials".to_string()]),
            response_types: None,
            token_endpoint_auth_method: None,
        };
        assert_eq!(
            validate_registration(&body).unwrap_err().0,
            "invalid_client_metadata"
        );
    }

    #[test]
    fn a_registration_accepts_a_public_client() {
        let body = RegistrationBody {
            client_name: Some("Claude Code".to_string()),
            redirect_uris: vec!["http://127.0.0.1:8765/callback".to_string()],
            grant_types: None,
            response_types: Some(vec!["code".to_string()]),
            token_endpoint_auth_method: Some("none".to_string()),
        };
        let client = validate_registration(&body).unwrap();
        assert_eq!(client.name, "Claude Code");
        assert_eq!(client.redirect_uris.len(), 1);
    }

    #[test]
    fn a_registration_rejects_non_loopback_http_and_fragments() {
        let remote_http = RegistrationBody {
            client_name: None,
            redirect_uris: vec!["http://example.com/callback".to_string()],
            grant_types: None,
            response_types: None,
            token_endpoint_auth_method: None,
        };
        assert_eq!(
            validate_registration(&remote_http).unwrap_err().0,
            "invalid_redirect_uri"
        );

        let fragment = RegistrationBody {
            client_name: None,
            redirect_uris: vec!["https://example.com/callback#fragment".to_string()],
            grant_types: None,
            response_types: None,
            token_endpoint_auth_method: None,
        };
        assert_eq!(
            validate_registration(&fragment).unwrap_err().0,
            "invalid_redirect_uri"
        );
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn tokens_are_stored_as_hashes_in_database() -> anyhow::Result<()> {
        let dir = TempDir(std::env::temp_dir().join(format!("mcp-tok-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let db_path = dir.0.join("tokens.db");
        let mut auth = McpAuthorizations::open(&db_path).await?;
        let issued = auth.issue_tokens("test-client", "read", "admin").await;

        assert!(auth.verify(&issued.access_token).is_some());

        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display())).await?;
        let row = sqlx::query("SELECT access_token, refresh_token FROM mcp_tokens")
            .fetch_one(&pool)
            .await?;
        let db_access: String = row.try_get("access_token")?;
        let db_refresh: String = row.try_get("refresh_token")?;

        assert!(db_access.starts_with("sha256:"));
        assert!(db_refresh.starts_with("sha256:"));
        assert_ne!(db_access, issued.access_token);
        assert_ne!(db_refresh, issued.refresh_token);
        Ok(())
    }

    #[tokio::test]
    async fn dynamic_client_eviction_when_registry_full() {
        let mut auth = McpAuthorizations::default();
        let mut first_id = String::new();
        for i in 0..MAX_CLIENTS {
            let client = McpClientConfig {
                id: String::new(),
                name: format!("Client {i}"),
                redirect_uris: vec!["http://localhost/cb".to_string()],
            };
            let id = auth
                .register_client(client)
                .await
                .expect("registration succeeds");
            if i == 0 {
                first_id = id;
            }
        }
        assert_eq!(auth.clients.len(), MAX_CLIENTS);
        assert!(auth.dynamic_client(&first_id).is_some());

        let client_new = McpClientConfig {
            id: String::new(),
            name: "Client 257".to_string(),
            redirect_uris: vec!["http://localhost/cb".to_string()],
        };
        let new_id = auth
            .register_client(client_new)
            .await
            .expect("257th registration succeeds");
        assert_eq!(auth.clients.len(), MAX_CLIENTS);
        assert!(auth.dynamic_client(&new_id).is_some());
        assert!(auth.dynamic_client(&first_id).is_none());
    }

    #[tokio::test]
    async fn dynamic_client_with_active_token_protected_from_eviction() {
        let mut auth = McpAuthorizations::default();
        let c0 = McpClientConfig {
            id: String::new(),
            name: "Protected Client".to_string(),
            redirect_uris: vec!["http://localhost/cb".to_string()],
        };
        let c0_id = auth.register_client(c0).await.expect("c0 succeeds");
        let _tokens = auth.issue_tokens(&c0_id, "read", "user").await;

        let mut c1_id = String::new();
        for i in 1..MAX_CLIENTS {
            let client = McpClientConfig {
                id: String::new(),
                name: format!("Client {i}"),
                redirect_uris: vec!["http://localhost/cb".to_string()],
            };
            let id = auth
                .register_client(client)
                .await
                .expect("registration succeeds");
            if i == 1 {
                c1_id = id;
            }
        }
        assert_eq!(auth.clients.len(), MAX_CLIENTS);

        let c_extra = McpClientConfig {
            id: String::new(),
            name: "Extra Client".to_string(),
            redirect_uris: vec!["http://localhost/cb".to_string()],
        };
        let extra_id = auth.register_client(c_extra).await.expect("extra succeeds");
        assert_eq!(auth.clients.len(), MAX_CLIENTS);
        assert!(auth.dynamic_client(&extra_id).is_some());
        assert!(auth.dynamic_client(&c0_id).is_some());
        assert!(auth.dynamic_client(&c1_id).is_none());
    }

    /// The attack: before the limits, anyone could store a client with thousands of redirect
    /// URIs, and every start loaded it into memory again. Such a row stays in the database only.
    #[tokio::test]
    async fn a_stored_client_above_the_limits_is_not_loaded() -> anyhow::Result<()> {
        let dir = TempDir(std::env::temp_dir().join(format!("mcp-big-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let db_path = dir.0.join("clients.db");
        let auth = McpAuthorizations::open(&db_path).await?;
        let pool = auth.pool.clone().expect("a database");
        let uri = "https://client.example.com/callback".to_string();
        let huge = vec![format!("{uri}?{}", "a".repeat(200_000))];
        let stored = [
            ("mcp-small", vec![uri.clone(); MAX_REDIRECT_URIS]),
            ("mcp-big", vec![uri.clone(); 11]),
            ("mcp-huge", huge),
        ];
        for (id, redirect_uris) in stored {
            let client = McpClientConfig {
                id: id.to_string(),
                name: "client".to_string(),
                redirect_uris,
            };
            db_save_client(&pool, &client).await?;
        }
        drop(auth);

        let reopened = McpAuthorizations::open(&db_path).await?;
        assert!(reopened.dynamic_client("mcp-small").is_some());
        assert!(reopened.dynamic_client("mcp-big").is_none());
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM mcp_clients ORDER BY id")
            .fetch_all(&pool)
            .await?;
        assert_eq!(
            ids,
            ["mcp-small"],
            "the oversized rows stay in the database"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_old_registration_survives_a_restart_and_cleanup() -> anyhow::Result<()> {
        let dir = TempDir(std::env::temp_dir().join(format!("mcp-old-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let db_path = dir.0.join("clients.db");
        let mut auth = McpAuthorizations::open(&db_path).await?;
        let client = McpClientConfig {
            id: String::new(),
            name: "Claude Code".to_string(),
            redirect_uris: vec!["http://localhost:62647/callback".to_string()],
        };
        let id = auth.register_client(client).await.expect("registration");
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display())).await?;
        sqlx::query("UPDATE mcp_clients SET created_at = created_at - ?")
            .bind(30 * 86400_i64)
            .execute(&pool)
            .await?;
        drop(auth);

        // A client that registered a month ago and was never used since still signs in.
        let mut auth = McpAuthorizations::open(&db_path).await?;
        assert!(auth.dynamic_client(&id).is_some());
        auth.issue_consent_csrf("admin", "session");
        let other = McpClientConfig {
            id: String::new(),
            name: "Other".to_string(),
            redirect_uris: vec!["http://localhost:1/cb".to_string()],
        };
        auth.register_client(other).await.expect("registration");
        assert!(auth.dynamic_client(&id).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn refresh_token_reuse_detection_revokes_token_family() -> anyhow::Result<()> {
        let dir =
            TempDir(std::env::temp_dir().join(format!("mcp-reuse-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let db_path = dir.0.join("tokens.db");
        let mut auth = McpAuthorizations::open(&db_path).await?;

        // 1. Issue initial grant (A1, R1)
        let t1 = auth.issue_tokens("client-1", "read", "alice").await;
        assert!(auth.verify(&t1.access_token).is_some());

        // 2. Rotate R1 -> (A2, R2)
        let t2 = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .expect("rotation succeeds");
        assert_ne!(t1.access_token, t2.access_token);
        assert_ne!(t1.refresh_token, t2.refresh_token);
        assert!(auth.verify(&t2.access_token).is_some());
        assert!(auth.verify(&t1.access_token).is_none());

        // 3. Attacker attempts to reuse rotated R1 after the retry window has passed
        age_recent_rotation(&mut auth, &t1.refresh_token);
        let reuse_err = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .unwrap_err();
        assert_eq!(reuse_err, RefreshError::Reused);

        // 4. Verify the active token family (A2, R2) was completely revoked
        assert!(auth.verify(&t2.access_token).is_none());
        let r2_err = auth
            .refresh_tokens(&t2.refresh_token, |_, _| true)
            .await
            .unwrap_err();
        assert_eq!(r2_err, RefreshError::Invalid);

        // 5. Verify database records for this session were purged
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display())).await?;
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mcp_tokens")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count.0, 0);

        Ok(())
    }

    /// Moves the recorded response of a refresh out of its retry window.
    fn age_recent_rotation(auth: &mut McpAuthorizations, refresh_token: &str) {
        let recent = auth
            .recent_rotations
            .get_mut(&hash_token(refresh_token))
            .expect("the refresh was recorded");
        recent.rotated_at -= REFRESH_RETRY_WINDOW_SECS + 1;
    }

    async fn count_tokens(dir: &TempDir) -> anyhow::Result<i64> {
        let db_path = dir.0.join("tokens.db");
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display())).await?;
        let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mcp_tokens")
            .fetch_one(&pool)
            .await?;
        Ok(count.0)
    }

    /// A store where the first pair (t1) was rotated once into the second pair (t2).
    async fn rotated_once(
        name: &str,
    ) -> anyhow::Result<(TempDir, McpAuthorizations, IssuedTokens, IssuedTokens)> {
        let dir = TempDir(std::env::temp_dir().join(format!("{name}-{}", rand::random::<u64>())));
        std::fs::create_dir_all(&dir.0)?;
        let mut auth = McpAuthorizations::open(&dir.0.join("tokens.db")).await?;
        let t1 = auth.issue_tokens("client-1", "read", "alice").await;
        let t2 = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .expect("rotation succeeds");
        Ok((dir, auth, t1, t2))
    }

    // Requirement: a client that lost the response of a refresh retries with the old token. The
    // retry inside the window must get the pair of the first response and mint nothing new.
    #[tokio::test]
    async fn refresh_retry_inside_the_window_returns_the_first_pair() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-retry").await?;

        let retry = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .expect("the retry succeeds");

        assert_eq!(retry.access_token, t2.access_token);
        assert_eq!(retry.refresh_token, t2.refresh_token);
        assert!(auth.verify(&t2.access_token).is_some());
        assert_eq!(count_tokens(&dir).await?, 1);
        Ok(())
    }

    // Hostile input: a refresh token that never existed gets no pair, and the stored session
    // stays as it was.
    #[tokio::test]
    async fn refresh_retry_refuses_a_forged_token() -> anyhow::Result<()> {
        let (dir, mut auth, _t1, t2) = rotated_once("mcp-retry-forged").await?;

        let err = auth
            .refresh_tokens("forged-refresh-token", |_, _| true)
            .await
            .unwrap_err();

        assert_eq!(err, RefreshError::Invalid);
        assert!(auth.verify(&t2.access_token).is_some());
        assert_eq!(count_tokens(&dir).await?, 1);
        Ok(())
    }

    // Requirement: the window is short. A retry after it is a reused token (OAuth 2.0 Security
    // BCP, refresh token rotation): the session ends.
    #[tokio::test]
    async fn refresh_retry_after_the_window_ends_the_session() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-retry-late").await?;
        age_recent_rotation(&mut auth, &t1.refresh_token);

        let err = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .unwrap_err();

        assert_eq!(err, RefreshError::Reused);
        assert!(auth.verify(&t2.access_token).is_none());
        assert_eq!(count_tokens(&dir).await?, 0);
        Ok(())
    }

    // Requirement: an account that changed after the consent gets no pair, not even from a
    // retry inside the window.
    #[tokio::test]
    async fn refresh_retry_refuses_an_account_that_changed() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-retry-changed").await?;

        let err = auth
            .refresh_tokens(&t1.refresh_token, |_, _| false)
            .await
            .unwrap_err();

        assert_eq!(err, RefreshError::Reused);
        assert!(auth.verify(&t2.access_token).is_none());
        assert_eq!(count_tokens(&dir).await?, 0);
        Ok(())
    }

    // Requirement: only the live pair of a session can be replayed. After a later refresh, a
    // retry of the first token is a reused token.
    #[tokio::test]
    async fn refresh_retry_refuses_a_pair_that_was_rotated_again() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-retry-rotated").await?;
        let t3 = auth
            .refresh_tokens(&t2.refresh_token, |_, _| true)
            .await
            .expect("second rotation succeeds");

        let err = auth
            .refresh_tokens(&t1.refresh_token, |_, _| true)
            .await
            .unwrap_err();

        assert_eq!(err, RefreshError::Reused);
        assert!(auth.verify(&t3.access_token).is_none());
        assert_eq!(count_tokens(&dir).await?, 0);
        Ok(())
    }

    // Requirement: an administrator who revoked a session ends the retry as well.
    #[tokio::test]
    async fn refresh_retry_refuses_a_revoked_session() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-retry-revoked").await?;
        let session_id = auth.list_sessions(&[])[0].id.clone();
        assert!(auth.revoke_session(&session_id).await?);

        let result = auth.refresh_tokens(&t1.refresh_token, |_, _| true).await;

        assert!(result.is_err());
        assert!(auth.verify(&t2.access_token).is_none());
        assert_eq!(count_tokens(&dir).await?, 0);
        Ok(())
    }

    // Requirement: a revoked session loses its access at once, also when the database keeps it.
    // The administrator gets the error, because the next start would load the session again, and
    // finds it in the list to try again.
    #[tokio::test]
    async fn a_session_that_the_database_keeps_has_no_access() -> anyhow::Result<()> {
        let (dir, mut auth, t1, t2) = rotated_once("mcp-revoke-failed").await?;
        let session_id = auth.list_sessions(&[])[0].id.clone();
        auth.pool.as_ref().unwrap().close().await;

        assert!(auth.revoke_session(&session_id).await.is_err());

        assert!(auth.verify(&t2.access_token).is_none());
        for token in [&t2.refresh_token, &t1.refresh_token] {
            assert!(auth.refresh_tokens(token, |_, _| true).await.is_err());
        }
        assert_eq!(auth.list_sessions(&[])[0].id, session_id);
        assert_eq!(count_tokens(&dir).await?, 1);

        auth.pool = McpAuthorizations::open(&dir.0.join("tokens.db"))
            .await?
            .pool;
        assert!(auth.revoke_session(&session_id).await?);
        assert!(auth.list_sessions(&[]).is_empty());
        assert_eq!(count_tokens(&dir).await?, 0);
        Ok(())
    }
}
