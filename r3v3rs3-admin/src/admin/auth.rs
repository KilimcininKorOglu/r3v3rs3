use super::openapi::ErrorResponses;
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::config::account::url_origin;
use crate::origin::matches_origin_host;
use crate::proxy::http::client_ip::ProxiedClient;
use crate::security::login_attempts::{
    LoginAttemptKey, LoginReservation, Refusal, TotpReservation,
};
use crate::server::rpc::accounts::{
    DeletePasskey, Reauthenticate, ReauthenticateOutcome, Reauthenticated, RegisterPasskey,
};
use crate::server::rpc::auth::VerifyAccount;
use crate::sessions::{self, SessionBackend, SessionRecord, SessionScope};
use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use axum_extra::extract::{
    CookieJar,
    cookie::{Cookie, SameSite},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use r3v3rs3_api::{
    audit::AuditAction,
    auth::{
        AccountUpdate, ApiTokenCreated, ApiTokenInfo, CreateApiTokenRequest, LoginMethod,
        LoginRequest, LoginResponse, PasskeyChallenge, PasskeyCredential, PasskeyRegisterRequest,
        Reauthentication, Role, SessionInfo, TokenScope, validate_username,
    },
    client_ip::canonical_client_ip,
    error::{Error, ErrorMessage},
    git_connection::PublicUrl,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing::warn;

/// Name of the session cookie for the admin panel and admin API.
pub const ADMIN_SESSION_COOKIE: &str = crate::sessions::ADMIN_SESSION_COOKIE;

fn resolve_login_username(state: &AppState, request: &mut LoginRequest) {
    if request.username.is_empty()
        && let LoginMethod::Passkey {
            ref credential_id, ..
        } = request.method
        && let Some(user) = state.accounts.borrow().find_by_passkey(credential_id)
    {
        request.username = user;
    }
}

/// A refused sign-in step. The refusal of a limit names the time after which the client may try
/// again, and the answer carries it as `Retry-After` (RFC 6585 section 4).
pub(crate) struct Refused {
    error: Error,
    retry_after: Option<Duration>,
}

impl Refused {
    fn limit(wait: Duration) -> Self {
        Self {
            error: Error::TooManyLoginAttempts,
            retry_after: Some(wait),
        }
    }
}

impl From<Error> for Refused {
    fn from(error: Error) -> Self {
        Self {
            error,
            retry_after: None,
        }
    }
}

impl From<Refused> for AppError {
    fn from(refused: Refused) -> Self {
        match refused.retry_after {
            Some(wait) => AppError::RetryAfter(refused.error, wait),
            None => AppError::R3v3rs3(refused.error),
        }
    }
}

async fn verify_totp_preconditions(
    state: &AppState,
    token: Option<&str>,
    username: &str,
) -> Result<PreLogin, Refused> {
    let Some(token) = token else {
        return Err(Error::InvalidLoginCredentials.into());
    };
    let Some(record) = verify_login_session(state, token, username).await else {
        return Err(Error::InvalidLoginCredentials.into());
    };
    // After the check of the sign-in step, so a client without one holds no code of the account.
    let totp = reserve_totp(state, Some(token), username).await?;
    Ok(PreLogin {
        record: Some(record),
        totp: Some(totp),
    })
}

/// What the checks before the credential check found.
#[derive(Default)]
struct PreLogin {
    /// The sign-in step that a TOTP code completes.
    record: Option<SessionRecord>,
    /// The reserved check of the TOTP code.
    totp: Option<TotpReservation>,
}

/// Reserves the check of a TOTP code of the account before the check runs, so requests that
/// arrive together cannot pass the limit. Refuses an account, or a sign-in step, that has no
/// code left: the wrong codes count from any address.
async fn reserve_totp(
    state: &AppState,
    session: Option<&str>,
    username: &str,
) -> Result<TotpReservation, Refused> {
    let data = state.data.lock().await;
    let max = data.config.admin.max_login_attempts;
    let reset = data.config.admin.login_attempts_reset;
    let now = Instant::now();
    let attempts = &data.login_attempts;
    let reserved = attempts.reserve_totp(session, username, max, reset, now);
    reserved.ok_or_else(|| {
        let block = attempts.totp_block(username, now);
        Refused::limit(block.unwrap_or_else(|| Refusal::Busy.wait()))
    })
}

async fn verify_pre_login_conditions(
    state: &AppState,
    jar: &CookieJar,
    request: &LoginRequest,
    attempt_key: &LoginAttemptKey,
) -> Result<PreLogin, Refused> {
    let token = jar.get(ADMIN_SESSION_COOKIE).map(|c| c.value());
    let mut pre_login = PreLogin::default();
    if let LoginMethod::Totp { .. } = &request.method {
        pre_login = verify_totp_preconditions(state, token, &attempt_key.1).await?;
    }
    if let LoginMethod::Passkey {
        ref client_data_json,
        ..
    } = request.method
        && verify_and_consume_challenge(state, client_data_json, "webauthn.get")
            .await
            .is_none()
    {
        return Err(Error::InvalidLoginCredentials.into());
    }
    Ok(pre_login)
}

async fn cleanup_login_session(state: &AppState, token: &str, username: &str) {
    let backend = {
        let data = state.data.lock().await;
        data.login_attempts.totp(|totp| totp.clear(token, username));
        data.sessions.clone()
    };
    let _ = backend.remove(SessionScope::Login, token).await;
}

/// Counts a wrong TOTP code, and ends the sign-in step that has no code left.
async fn record_totp_failure(state: &AppState, totp: TotpReservation) {
    let token = totp.session().map(str::to_string);
    let exhausted = totp.fail(Instant::now());
    if let Some(token) = token.filter(|_| exhausted) {
        let (backend, _) = session_backend(state).await;
        let _ = backend.remove(SessionScope::Login, &token).await;
    }
}

async fn record_successful_login(
    state: &AppState,
    username: &str,
    peer_ip: &IpAddr,
    attempt: LoginReservation,
) {
    attempt.succeed(Instant::now());
    let bans = state.data.lock().await.ip_bans.clone();
    bans.clear(&canonical_client_ip(*peer_ip));
    let record = AuditRecord::new(AuditAction::Login);
    state.record_audit(username, Some(*peer_ip), record).await;
}

/// The client address that a trusted proxy of the admin API reported: the rightmost
/// `X-Forwarded-For` entry that is not a trusted proxy itself. The entries left of it come from
/// the client, which can write any address there. No other header is read: a proxy that does
/// not write a header passes on the value that the client sent in it.
pub(crate) fn forwarded_client_ip(
    trusted_proxies: &[ipnet::IpNet],
    headers: &axum::http::HeaderMap,
) -> Option<IpAddr> {
    let chain = crate::proxy::http::client_ip::x_forwarded_for_ips(headers);
    chain
        .iter()
        .rev()
        .find(|ip| !trusted_proxies.iter().any(|net| net.contains(*ip)))
        .or(chain.first())
        .copied()
}

/// The address of the client, with the trusted proxies of the admin API. A request that came
/// over TCP gives the forwarded address when the peer is a trusted proxy, else the peer address.
///
/// A request that the proxy of this process handed over follows the same rule with the peer and
/// the headers of the proxy connection. The address of a PROXY protocol header counts only from
/// a trusted peer, and the edge server of a known CDN may name its client in the header of its
/// provider. The client IP settings of the proxy are never read: an account that may only edit
/// proxies could trust every address there and let a client name any address.
pub(crate) fn client_ip_with(
    trusted_proxies: &[ipnet::IpNet],
    peer: IpAddr,
    headers: &axum::http::HeaderMap,
    proxied: Option<&ProxiedClient>,
) -> IpAddr {
    let trusted = |ip: &IpAddr| trusted_proxies.iter().any(|net| net.contains(ip));
    let Some(client) = proxied else {
        return trusted(&peer)
            .then(|| forwarded_client_ip(trusted_proxies, headers))
            .flatten()
            .unwrap_or(peer);
    };
    let hop = if trusted(&client.peer) {
        client.remote
    } else {
        client.peer
    };
    if trusted(&hop) {
        return forwarded_client_ip(trusted_proxies, &client.forwarded).unwrap_or(hop);
    }
    let table = crate::cdn::table();
    crate::proxy::http::client_ip::cdn_client_ip(hop, &client.forwarded, &table).unwrap_or(hop)
}

/// The address of the client ([`client_ip_with`]). Every audit record, ban and rate limit of the
/// admin API takes the client address from that rule.
pub(crate) async fn resolve_client_ip(
    state: &AppState,
    peer: &SocketAddr,
    headers: &axum::http::HeaderMap,
    proxied: Option<&ProxiedClient>,
) -> IpAddr {
    let trusted = {
        let data = state.data.lock().await;
        data.config.admin.trusted_proxies.clone()
    };
    client_ip_with(&trusted, peer.ip(), headers, proxied)
}

/// Whether the client reached the panel over TLS. A request that the proxy of this process handed
/// over carries the answer; any other request follows the trusted proxy list.
async fn is_secure_connection(
    state: &AppState,
    peer: &SocketAddr,
    headers: &axum::http::HeaderMap,
    proxied: Option<&ProxiedClient>,
) -> bool {
    if let Some(client) = proxied {
        return client.secure;
    }
    let trusted = {
        let data = state.data.lock().await;
        data.config.admin.trusted_proxies.clone()
    };
    is_secure_request(&trusted, peer, headers)
}

fn is_secure_request(
    trusted_proxies: &[ipnet::IpNet],
    peer: &SocketAddr,
    headers: &axum::http::HeaderMap,
) -> bool {
    if trusted_proxies.iter().any(|net| net.contains(&peer.ip()))
        && let Some(proto) = headers
            .get("x-forwarded-proto")
            .or_else(|| headers.get("x-forwarded-scheme"))
            .and_then(|v| v.to_str().ok())
    {
        return proto
            .split(',')
            .next()
            .map(|s| s.trim().eq_ignore_ascii_case("https"))
            .unwrap_or(false);
    }
    !peer.ip().is_loopback()
}

/// Signs in and sets the `token` session cookie. An account with TOTP returns `totp_required`
/// first, and a second request with the TOTP code completes the sign-in.
#[utoipa::path(
    post,
    path = "/login",
    tag = "auth",
    operation_id = "login",
    security(()),
    request_body = LoginRequest,
    responses(
        (status = 200, description = "The sign-in step succeeded.", body = LoginResponse),
        (status = 400, description = "The credentials are not valid.", body = ErrorMessage),
        (status = 429, description = "The client made too many sign-in attempts.", body = ErrorMessage),
        (status = 500, description = "The server failed to handle the request.", body = ErrorMessage)
    )
)]
pub async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    proxied: Option<Extension<ProxiedClient>>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
    Json(mut request): Json<LoginRequest>,
) -> Result<impl IntoResponse, AppError> {
    let proxied = proxied.as_deref();
    let client_ip = resolve_client_ip(&state, &peer, &headers, proxied).await;
    resolve_login_username(&state, &mut request);
    let username = request.username.clone();
    let attempt_key = (canonical_client_ip(client_ip), username.clone());
    let attempt = reserve_login_attempt(&state, &attempt_key).await?;

    let login_cookie_token = jar.get(ADMIN_SESSION_COOKIE).map(|c| c.value().to_string());

    let pre_login = match verify_pre_login_conditions(&state, &jar, &request, &attempt_key).await {
        Ok(pre_login) => pre_login,
        Err(err) => {
            record_refused_login(&state, attempt_key, attempt, None, &err.error).await;
            return Err(err.into());
        }
    };
    let PreLogin {
        record: login_record,
        totp,
    } = pre_login;

    let start_record = SessionRecord::new(&username);
    let is_secure = is_secure_connection(&state, &peer, &headers, proxied).await;
    let result = match state.call_system(VerifyAccount { request }).await {
        Ok(result) => result,
        Err(err) => {
            record_refused_login(&state, attempt_key, attempt, totp, &err).await;
            return Err(err.into());
        }
    };

    let (scope, session_record) = match *result {
        LoginResponse::Success => {
            // The sign-in step ends here, and its wrong codes with it. The reserved check of
            // the code goes back when `totp` drops.
            if let Some(token) = &login_cookie_token {
                cleanup_login_session(&state, token, &username).await;
            }
            record_successful_login(&state, &username, &client_ip, attempt).await;
            (SessionScope::Admin, login_record.unwrap_or(start_record))
        }
        _ => {
            drop(attempt);
            (SessionScope::Login, start_record)
        }
    };

    let (backend, expiry) = session_backend(&state).await;
    let token = backend.create(scope, session_record, expiry).await?;

    // Lax instead of Strict, because the MCP authorization flow reaches /oauth/authorize as a
    // cross-site top-level navigation. State-changing requests are POST, PUT or DELETE, which
    // Lax does not send on a cross-site navigation. The path covers the whole panel, because
    // a cookie without a path would stay on /api and a page reload would sign the client out.
    let cookie = Cookie::build((ADMIN_SESSION_COOKIE, token))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .secure(is_secure)
        .build();

    Ok((jar.add(cookie), Json(result)))
}

/// The sessions and their lifetime. The lock is released before the sessions are used, because
/// the sessions of a cluster wait for the store.
pub(crate) async fn session_backend(state: &AppState) -> (Arc<dyn SessionBackend>, Duration) {
    let data = state.data.lock().await;
    (data.sessions.clone(), sessions::expiry(&data.config.admin))
}

async fn reserve_login_attempt(
    state: &AppState,
    key: &LoginAttemptKey,
) -> Result<LoginReservation, Refused> {
    let data = state.data.lock().await;
    let now = Instant::now();
    data.ip_bans.check_banned(&key.0, now)?;
    let reset = data.config.admin.login_attempts_reset;
    let max = data.config.admin.max_login_attempts;
    let attempts = &data.login_attempts;
    attempts.reserve(key, max, reset, now).ok_or_else(|| {
        let refusal = attempts.refusal(key, max, reset, now);
        Refused::limit(refusal.unwrap_or(Refusal::Busy).wait())
    })
}

pub(crate) fn sanitize_audit_username(state: &AppState, raw: &str) -> String {
    if validate_username(raw).is_err() {
        return "[invalid-username]".to_string();
    }
    if state.accounts.borrow().get(raw).is_some() {
        raw.to_string()
    } else {
        "[unknown-account]".to_string()
    }
}

/// Counts a sign-in that the server refused because of wrong credentials. Any other error, for
/// example a failed read of the accounts, is no guess, so the drop of the attempt gives it back.
async fn record_refused_login(
    state: &AppState,
    key: LoginAttemptKey,
    attempt: LoginReservation,
    totp: Option<TotpReservation>,
    err: &Error,
) {
    if !matches!(err, Error::InvalidLoginCredentials) {
        return;
    }
    if let Some(totp) = totp {
        record_totp_failure(state, totp).await;
    }
    record_login_failure(state, key, attempt).await;
}

/// Counts a failed sign-in and records it in the audit log.
async fn record_login_failure(state: &AppState, key: LoginAttemptKey, attempt: LoginReservation) {
    let now = Instant::now();
    attempt.fail(now);
    let audit_username = sanitize_audit_username(state, &key.1);
    let record = AuditRecord::new(AuditAction::LoginFailed);
    state
        .record_audit(&audit_username, Some(key.0), record)
        .await;
    let data = state.data.lock().await;
    data.ip_bans.record_failure(key.0, &data.config.admin, now);
}

/// Checks the password and the TOTP code of the account of the caller before a change of its
/// sign-in methods, so a stolen session or token alone cannot make itself permanent. The failures
/// count with the failures of the sign-in, because the check would otherwise let the holder of a
/// session guess the password without a limit.
pub(crate) async fn reauthenticate(
    state: &AppState,
    caller: &Caller,
    confirmation: Reauthentication,
) -> Result<Reauthenticated, Refused> {
    if confirmation.current_password.is_none() {
        return Err(Error::InvalidLoginCredentials.into());
    }
    let client = caller.client.ok_or(Error::Unauthorized)?;
    let key = (canonical_client_ip(client), caller.username.clone());
    // No sign-in step holds the code of an account that is signed in already.
    let totp = reserve_totp(state, None, &key.1).await?;
    let attempt = reserve_login_attempt(state, &key).await?;
    let outcome = *state.call(caller, Reauthenticate { confirmation }).await?;
    match outcome {
        ReauthenticateOutcome::Confirmed(proof) => {
            attempt.succeed(Instant::now());
            totp.succeed();
            state.data.lock().await.ip_bans.clear(&key.0);
            return Ok(proof);
        }
        // The code was not checked, so the reserved check goes back when `totp` drops.
        ReauthenticateOutcome::WrongPassword => {}
        ReauthenticateOutcome::WrongTotpCode => {
            totp.fail(Instant::now());
        }
    }
    record_login_failure(state, key, attempt).await;
    Err(Error::InvalidLoginCredentials.into())
}

/// The proof that an account update needs. Only a change of the own password needs one.
pub(crate) async fn reauthenticate_update(
    state: &AppState,
    caller: &Caller,
    username: &str,
    update: &mut AccountUpdate,
) -> Result<Option<Reauthenticated>, Refused> {
    caller.authorize(Permission::Admin)?;
    if caller.username != username || update.password.is_none() {
        return Ok(None);
    }
    let confirmation = std::mem::take(&mut update.confirmation);
    reauthenticate(state, caller, confirmation).await.map(Some)
}

async fn verify_login_session(
    state: &AppState,
    token: &str,
    username: &str,
) -> Option<SessionRecord> {
    let (backend, expiry) = session_backend(state).await;
    let record = match backend.get(SessionScope::Login, token).await {
        Ok(rec) => rec?,
        Err(err) => {
            warn!(%err, "failed to read the sign-in session");
            return None;
        }
    };
    let is_active = record.is_active(expiry);
    let is_user = record.subject == username;
    let has_caller = state.accounts.borrow().caller(&record).is_some();
    if is_active && is_user && has_caller {
        Some(record)
    } else {
        None
    }
}

/// Ends the session and removes the `token` cookie.
#[utoipa::path(
    post,
    path = "/logout",
    tag = "auth",
    operation_id = "logout",
    security(()),
    responses(
        (status = 200, description = "The session is ended."),
        (status = 403, description = "Cross-origin request rejected.")
    )
)]
pub async fn logout(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    proxied: Option<Extension<ProxiedClient>>,
    headers: axum::http::HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, AppError> {
    let proxied = proxied.as_deref();
    let public_url = {
        let data = state.data.lock().await;
        data.config.public_url.as_ref().map(|u| u.to_string())
    };
    verify_origin(&headers, public_url.as_deref())?;

    if let Some(token) = jar.get(ADMIN_SESSION_COOKIE) {
        let (backend, _) = session_backend(&state).await;
        let client_ip = resolve_client_ip(&state, &peer, &headers, proxied).await;
        record_logout(&state, backend.as_ref(), token.value(), client_ip).await;
        for scope in [SessionScope::Admin, SessionScope::Login] {
            if let Err(err) = backend.remove(scope, token.value()).await {
                warn!(%err, "failed to end the session");
            }
        }
    }
    let is_secure = is_secure_connection(&state, &peer, &headers, proxied).await;
    let cookie = Cookie::build((ADMIN_SESSION_COOKIE, ""))
        .http_only(true)
        .same_site(SameSite::Lax)
        .path("/")
        .max_age(time::Duration::ZERO)
        .secure(is_secure)
        .build();
    Ok(jar.add(cookie))
}

/// Records the sign-out of the account of an admin session.
async fn record_logout(
    state: &AppState,
    backend: &dyn SessionBackend,
    token: &str,
    client_ip: IpAddr,
) {
    match backend.get(SessionScope::Admin, token).await {
        Ok(Some(record)) => {
            let audit = AuditRecord::new(AuditAction::Logout);
            state
                .record_audit(&record.subject, Some(client_ip), audit)
                .await;
        }
        Ok(None) => {}
        Err(err) => warn!(%err, "failed to read the session"),
    }
}

/// Returns the account of the current session, so the WebUI shows only the pages of its role.
#[utoipa::path(
    get,
    path = "/",
    tag = "auth",
    operation_id = "get_session",
    responses((status = 200, description = "The account of the session.", body = SessionInfo), ErrorResponses)
)]
pub async fn session(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Json<SessionInfo> {
    let cert_expiry_warning = state
        .data
        .lock()
        .await
        .config
        .notifications
        .cert_expiry_warning;
    Json(SessionInfo {
        username: caller.username,
        role: caller.role,
        proxies: caller.proxies,
        cert_expiry_warning,
        display_timezone: state
            .data
            .lock()
            .await
            .config
            .admin
            .display_timezone
            .clone(),
    })
}

/// Returns a new WebAuthn challenge for passkey sign-in or registration.
#[utoipa::path(
    get,
    path = "/passkey/challenge",
    tag = "auth",
    operation_id = "get_passkey_challenge",
    security(()),
    responses(
        (status = 200, description = "A new WebAuthn challenge.", body = PasskeyChallenge),
        (status = 500, description = "Failed to generate challenge.", body = ErrorMessage)
    )
)]
pub async fn get_passkey_challenge(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<PasskeyChallenge>, AppError> {
    let mut challenge_bytes = [0u8; 32];
    use aws_lc_rs::rand::{SecureRandom, SystemRandom};
    SystemRandom::new()
        .fill(&mut challenge_bytes)
        .map_err(|_| Error::InvalidPasskey)?;
    let challenge = URL_SAFE_NO_PAD.encode(challenge_bytes);
    let rp_id = extract_rp_id(&state, &headers).await;

    let mut data = state.data.lock().await;
    data.passkey_challenges
        .insert(challenge.clone(), Instant::now());

    Ok(Json(PasskeyChallenge { challenge, rp_id }))
}

/// Registers a new WebAuthn passkey for the current account. The request needs the current
/// password, and the TOTP code when TOTP is on.
#[utoipa::path(
    post,
    path = "/passkey/register",
    tag = "auth",
    operation_id = "register_passkey",
    request_body = PasskeyRegisterRequest,
    responses(
        (status = 200, description = "The passkey is registered."),
        super::openapi::ErrorResponses,
        (status = 400, description = "The passkey details, the current password or the TOTP code are invalid.", body = ErrorMessage),
        (status = 401, description = "Unauthorized.", body = ErrorMessage),
        (status = 403, description = "The request signed in with a token, not with a session.", body = ErrorMessage),
        (status = 429, description = "Too many wrong passwords or TOTP codes.", body = ErrorMessage)
    )
)]
pub async fn register_passkey(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Extension(caller): Extension<Caller>,
    Json(request): Json<PasskeyRegisterRequest>,
) -> Result<Json<()>, AppError> {
    if request.name.trim().is_empty() || request.credential_id.trim().is_empty() {
        return Err(Error::InvalidPasskey.into());
    }
    if crate::config::account::decode_p256_public_key(&request.public_key).is_none() {
        return Err(Error::InvalidPasskey.into());
    }
    let Some(client_data) = &request.client_data_json else {
        return Err(Error::InvalidPasskey.into());
    };
    let reauthenticated = reauthenticate(&state, &caller, request.confirmation).await?;
    let client_data = verify_and_consume_challenge(&state, client_data, "webauthn.create")
        .await
        .ok_or(Error::InvalidPasskey)?;
    let Some(origin) = passkey_origin(&state, &headers, &client_data).await else {
        warn!("refused a passkey from a page outside the panel address");
        return Err(Error::InvalidPasskey.into());
    };

    let credential = PasskeyCredential {
        id: request.credential_id.trim().to_string(),
        name: request.name.trim().to_string(),
        public_key: request.public_key.trim().to_string(),
        counter: 0,
        created_at: crate::clock::unix_secs(),
        origin: Some(origin),
    };

    let method = RegisterPasskey {
        reauthenticated,
        credential,
    };
    state.call(&caller, method).await?;

    Ok(Json(()))
}

/// Deletes a registered WebAuthn passkey of the current account, and ends the sessions, the API
/// tokens and the MCP connections of the account. The request needs the current password, and the
/// TOTP code when TOTP is on. It is a POST request, because the body of a DELETE request has no
/// defined meaning (RFC 9110 9.3.5).
#[utoipa::path(
    post,
    path = "/passkey/{id}/delete",
    tag = "auth",
    operation_id = "delete_passkey",
    params(("id" = String, Path, description = "Credential ID.")),
    request_body = Reauthentication,
    responses(
        (status = 200, description = "The passkey is deleted."),
        super::openapi::ErrorResponses,
        (status = 400, description = "The current password or the TOTP code is invalid.", body = ErrorMessage),
        (status = 401, description = "Unauthorized.", body = ErrorMessage),
        (status = 403, description = "The request signed in with a token, not with a session.", body = ErrorMessage),
        (status = 404, description = "Passkey not found.", body = ErrorMessage),
        (status = 429, description = "Too many wrong passwords or TOTP codes.", body = ErrorMessage)
    )
)]
pub async fn delete_passkey(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(credential_id): Path<String>,
    Json(confirmation): Json<Reauthentication>,
) -> Result<Json<()>, AppError> {
    let reauthenticated = reauthenticate(&state, &caller, confirmation).await?;
    let method = DeletePasskey {
        reauthenticated,
        credential_id,
    };
    state.call(&caller, method).await?;
    Ok(Json(()))
}

/// Returns the API tokens belonging to the current account.
#[utoipa::path(
    get,
    path = "/tokens",
    tag = "auth",
    operation_id = "list_tokens",
    responses(
        (status = 200, description = "The API tokens of the account.", body = [ApiTokenInfo]),
        ErrorResponses
    )
)]
pub async fn list_tokens(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Vec<ApiTokenInfo>>, AppError> {
    let accounts = state.accounts.borrow();
    let account = accounts
        .get(&caller.username)
        .ok_or_else(|| Error::AccountNotFound {
            username: caller.username.clone(),
        })?;
    let tokens = account
        .tokens
        .iter()
        .map(|tok| ApiTokenInfo {
            id: tok.id.clone(),
            name: tok.name.clone(),
            scope: tok.scope,
            created_at: tok.created_at,
        })
        .collect();
    Ok(Json(tokens))
}

/// Creates a persistent API token for the current account.
#[utoipa::path(
    post,
    path = "/tokens",
    tag = "auth",
    operation_id = "create_token",
    request_body = CreateApiTokenRequest,
    responses(
        (status = 200, description = "The API token was created.", body = ApiTokenCreated),
        ErrorResponses
    )
)]
pub async fn create_token(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(request): Json<CreateApiTokenRequest>,
) -> Result<Json<ApiTokenCreated>, AppError> {
    if caller.role == Role::Viewer && request.scope == TokenScope::Edit {
        return Err(Error::Forbidden.into());
    }
    let result = state
        .call(
            &caller,
            crate::server::rpc::accounts::CreateApiToken {
                username: caller.username.clone(),
                name: request.name,
                scope: request.scope,
            },
        )
        .await?;
    Ok(Json(*result))
}

/// Deletes an API token belonging to the current account.
#[utoipa::path(
    delete,
    path = "/tokens/{id}",
    tag = "auth",
    operation_id = "delete_token",
    params(("id" = String, Path, description = "Token ID.")),
    responses(
        (status = 200, description = "The API token was deleted."),
        ErrorResponses
    )
)]
pub async fn delete_token(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Result<Json<()>, AppError> {
    state
        .call(
            &caller,
            crate::server::rpc::accounts::DeleteApiToken {
                username: caller.username.clone(),
                token_id: id,
            },
        )
        .await?;
    Ok(Json(()))
}

/// The host of a `Host` header or a URL without the port. A loopback address gives `localhost`,
/// because a browser adds no passkey on an IP address.
fn rp_domain(host: &str) -> Option<String> {
    let authority: http::uri::Authority = host.parse().ok()?;
    Some(match authority.host() {
        "127.0.0.1" | "[::1]" => "localhost".to_string(),
        host => host.to_string(),
    })
}

fn header_domain(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    let val = headers.get(name)?.to_str().ok()?;
    rp_domain(val.split(',').next()?.trim())
}

fn domain_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let host_domain = header_domain(headers, "host");
    if let Some(domain) = host_domain.as_deref()
        && domain != "localhost"
    {
        return host_domain;
    }
    if let Some(fwd) = header_domain(headers, "x-forwarded-host") {
        return Some(fwd);
    }
    host_domain
}

async fn extract_rp_id(state: &AppState, headers: &axum::http::HeaderMap) -> String {
    let data = state.data.lock().await;
    if let Some(url) = &data.config.public_url
        && let Ok(parsed) = url::Url::parse(url.as_str())
        && let Some(domain) = parsed.host_str().and_then(rp_domain)
    {
        return domain;
    }
    drop(data);
    if let Some(domain) = domain_from_headers(headers) {
        return domain;
    }
    "localhost".to_string()
}

/// Whether a page of the origin may add a passkey. With a public address the page is there.
/// Without one the page has the host of the request; the port can differ, because a proxy can
/// drop it from the `Host` header. The caller already proved the password of the account, so the
/// headers of this request come from the owner.
fn may_add_passkey(origin: &str, public_url: Option<&PublicUrl>, request_domain: &str) -> bool {
    if url_origin(origin).as_deref() != Some(origin) {
        return false;
    }
    match public_url {
        Some(address) => url_origin(address.as_str()).as_deref() == Some(origin),
        None => url::Url::parse(origin).is_ok_and(|url| {
            url.host_str()
                .and_then(rp_domain)
                .is_some_and(|domain| domain.eq_ignore_ascii_case(request_domain))
        }),
    }
}

/// The origin of the page that adds a passkey, when the page is a page of the panel.
async fn passkey_origin(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    client_data: &serde_json::Value,
) -> Option<String> {
    let origin = client_data["origin"].as_str()?;
    let public_url = state.data.lock().await.config.public_url.clone();
    let request_domain = domain_from_headers(headers).unwrap_or_default();
    may_add_passkey(origin, public_url.as_ref(), &request_domain).then(|| origin.to_string())
}

pub(crate) fn matches_origin_public_url(origin: &url::Url, public_url: &str) -> bool {
    let Ok(pub_url) = url::Url::parse(public_url) else {
        return false;
    };
    origin.scheme() == pub_url.scheme()
        && origin.host_str() == pub_url.host_str()
        && origin.port_or_known_default() == pub_url.port_or_known_default()
}

fn has_preflight_custom_header(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("x-requested-with")
        || headers.contains_key("x-csrf-token")
        || headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json"))
}

fn check_sec_fetch_site(headers: &axum::http::HeaderMap) -> Option<Result<(), Error>> {
    let site = headers.get("sec-fetch-site")?.to_str().ok()?;
    if site.eq_ignore_ascii_case("same-origin") {
        Some(Ok(()))
    } else if site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site") {
        Some(Err(Error::Unauthorized))
    } else {
        None
    }
}

fn matches_request_origin(
    origin: &url::Url,
    headers: &axum::http::HeaderMap,
    public_url: Option<&str>,
) -> bool {
    let host_matches = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| matches_origin_host(origin, host));
    let public_matches =
        public_url.is_some_and(|pub_url| matches_origin_public_url(origin, pub_url));
    host_matches || public_matches
}

pub(crate) fn verify_origin(
    headers: &axum::http::HeaderMap,
    public_url: Option<&str>,
) -> Result<(), Error> {
    if let Some(res) = check_sec_fetch_site(headers) {
        return res;
    }
    if has_preflight_custom_header(headers) {
        return Ok(());
    }
    let Some(origin_val) = headers
        .get(axum::http::header::ORIGIN)
        .or_else(|| headers.get(axum::http::header::REFERER))
    else {
        return Ok(());
    };
    let origin_str = origin_val.to_str().map_err(|_| Error::Unauthorized)?;
    let origin_url = url::Url::parse(origin_str).map_err(|_| Error::Unauthorized)?;
    if matches_request_origin(&origin_url, headers, public_url) {
        Ok(())
    } else {
        Err(Error::Unauthorized)
    }
}

/// The client data of a WebAuthn answer, when it has the type and an open challenge. The challenge
/// works only once.
async fn verify_and_consume_challenge(
    state: &AppState,
    client_data_b64: &str,
    expected_type: &str,
) -> Option<serde_json::Value> {
    let bytes = crate::config::account::decode_base64_or_hex(client_data_b64)?;
    let client_data: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if client_data["type"].as_str() != Some(expected_type) {
        return None;
    }
    let challenge = client_data["challenge"].as_str()?;
    let mut data = state.data.lock().await;
    data.passkey_challenges
        .consume(challenge, Instant::now())
        .then_some(client_data)
}

pub(crate) fn api_token_caller(state: &AppState, token: &str) -> Option<Caller> {
    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
    state.accounts.borrow().token_caller(&token_hash)
}

/// What a request signed in with. A token of an account gets the role of a viewer when it has no
/// edit scope, so the role of the caller does not tell such a token from a viewer account.
#[derive(Clone)]
pub enum Credential {
    /// The token of an active admin session.
    Session(String),
    /// An API token or an OAuth access token.
    Token { edit: bool },
}

impl Credential {
    fn is_session(&self) -> bool {
        matches!(self, Self::Session(_))
    }

    fn can_edit(&self) -> bool {
        matches!(self, Self::Session(_) | Self::Token { edit: true })
    }
}

/// How often a stream checks its sign-in again.
const SIGN_IN_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// The sign-in of a request. A stream that outlives the request checks it again, so the stream
/// ends with the session, the token or the rights that opened it.
#[derive(Clone)]
pub struct SignIn {
    /// The caller at the sign-in, without the address of the client.
    caller: Caller,
    proof: Proof,
}

#[derive(Clone)]
enum Proof {
    /// The token of an admin session.
    Session(String),
    /// An API token or an OAuth access token.
    Token(String),
}

impl SignIn {
    fn new(caller: &Caller, credential: &Credential, bearer: Option<&str>) -> Self {
        let proof = match credential {
            Credential::Session(token) => Proof::Session(token.clone()),
            Credential::Token { .. } => Proof::Token(bearer.unwrap_or_default().to_string()),
        };
        Self {
            caller: caller.clone(),
            proof,
        }
    }

    /// Whether the same credential still signs the same account in with the same rights.
    pub(crate) async fn holds(&self, state: &AppState) -> bool {
        let caller = match &self.proof {
            Proof::Session(token) => session_caller(state, token).await,
            Proof::Token(token) => token_caller(state, token).await,
        };
        caller.is_ok_and(|caller| caller == self.caller)
    }

    /// Returns when the sign-in no longer holds.
    pub(crate) async fn ended(self, state: AppState) {
        let mut interval = tokio::time::interval(SIGN_IN_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if !self.holds(&state).await {
                return;
            }
        }
    }

    /// Runs `stream` until it ends or the sign-in no longer holds.
    pub(crate) async fn guard(self, state: AppState, stream: impl Future<Output = ()>) {
        tokio::select! {
            _ = stream => {}
            _ = self.ended(state) => {}
        }
    }
}

/// The account of an API token or of an OAuth access token.
async fn token_caller(state: &AppState, token: &str) -> Result<Caller, Error> {
    match api_token_caller(state, token) {
        Some(caller) => Ok(caller),
        None => Ok(bearer_caller(state, token).await?.0),
    }
}

async fn resolve_caller(
    state: &AppState,
    bearer: Option<&str>,
    cookie: Option<&str>,
) -> Result<(Caller, Credential), Error> {
    if let Some(token) = bearer {
        if let Some(caller) = api_token_caller(state, token) {
            let edit = caller.role != Role::Viewer;
            return Ok((caller, Credential::Token { edit }));
        }
        if let Ok(signed_in) = bearer_caller(state, token).await {
            return Ok(signed_in);
        }
        if let Ok(caller) = session_caller(state, token).await {
            return Ok((caller, Credential::Session(token.to_string())));
        }
    }
    if let Some(token) = cookie
        && let Ok(caller) = session_caller(state, token).await
    {
        return Ok((caller, Credential::Session(token.to_string())));
    }
    Err(Error::Unauthorized)
}

/// Lets only an admin session through. A passkey signs in without the password and TOTP and
/// outlives the token that added it, so no token adds or deletes one.
pub async fn require_session(
    Extension(credential): Extension<Credential>,
    request: Request,
    next: Next,
) -> Response {
    pass_if(credential.is_session(), request, next).await
}

/// Lets an admin session or a token with the edit scope through. A read token must not create
/// another token, which would stay valid after the read token is deleted.
pub async fn require_edit_credential(
    Extension(credential): Extension<Credential>,
    request: Request,
    next: Next,
) -> Response {
    pass_if(credential.can_edit(), request, next).await
}

async fn pass_if(allowed: bool, request: Request, next: Next) -> Response {
    if allowed {
        next.run(request).await
    } else {
        AppError::R3v3rs3(Error::Forbidden).into_response()
    }
}

fn is_state_changing(method: &axum::http::Method) -> bool {
    matches!(
        method,
        &axum::http::Method::POST
            | &axum::http::Method::PUT
            | &axum::http::Method::DELETE
            | &axum::http::Method::PATCH
    )
}

/// The token of a `Bearer` authorization. The name of the scheme has no case (RFC 9110 section
/// 11.1).
pub(crate) fn bearer_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    let value = headers.get(axum::http::header::AUTHORIZATION)?;
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Accepts a request with an active admin session, API token, or valid OAuth Bearer token and adds its `Caller` to the request.
pub async fn verify(
    State(state): State<AppState>,
    jar: CookieJar,
    mut request: Request,
    next: Next,
) -> Response {
    let bearer = bearer_token(request.headers());
    let cookie = jar.get(ADMIN_SESSION_COOKIE).map(|c| c.value());
    match resolve_caller(&state, bearer, cookie).await {
        Ok((mut caller, credential)) => {
            if credential.is_session() && bearer.is_none() && is_state_changing(request.method()) {
                let public_url = {
                    let data = state.data.lock().await;
                    data.config.public_url.as_ref().map(|u| u.to_string())
                };
                if let Err(err) = verify_origin(request.headers(), public_url.as_deref()) {
                    return AppError::R3v3rs3(err).into_response();
                }
            }
            let sign_in = SignIn::new(&caller, &credential, bearer);
            let peer = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0);
            let proxied = request.extensions().get::<ProxiedClient>();
            caller.client = match peer {
                Some(peer) => {
                    Some(resolve_client_ip(&state, &peer, request.headers(), proxied).await)
                }
                None => proxied.map(|client| client.peer),
            };
            request.extensions_mut().insert(caller);
            request.extensions_mut().insert(credential);
            request.extensions_mut().insert(sign_in);
            next.run(request).await
        }
        Err(err) => AppError::R3v3rs3(err).into_response(),
    }
}

fn has_edit_scope(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == "edit")
}

/// The caller that a token with `scope` acts as: a token without the `edit` scope is a viewer.
pub(crate) fn apply_scope_to_caller(mut caller: Caller, scope: &str) -> Caller {
    if !has_edit_scope(scope) {
        caller.role = Role::Viewer;
    }
    caller
}

pub(crate) async fn bearer_caller(
    state: &AppState,
    token: &str,
) -> Result<(Caller, Credential), Error> {
    let (username, created_at, scope) = {
        let data = state.data.lock().await;
        if !data.config.mcp.enabled {
            return Err(Error::Unauthorized);
        }
        match data.mcp.verify(token) {
            Some(grant) => (
                grant.username().to_string(),
                grant.created_at(),
                grant.scope.clone(),
            ),
            None => return Err(Error::Unauthorized),
        }
    };
    let mut record = crate::sessions::SessionRecord::new(&username);
    record.started_at = created_at;
    let caller = state
        .accounts
        .borrow()
        .caller(&record)
        .ok_or(Error::Unauthorized)?;
    let edit = has_edit_scope(&scope);
    Ok((
        apply_scope_to_caller(caller, &scope),
        Credential::Token { edit },
    ))
}

/// The account of an active admin session. The account must exist, and its last change must not
/// be later than the start of the session.
pub(crate) async fn session_caller(state: &AppState, token: &str) -> Result<Caller, Error> {
    let (backend, expiry) = session_backend(state).await;
    let record = backend
        .get(SessionScope::Admin, token)
        .await?
        .filter(|record| record.is_active(expiry))
        .ok_or(Error::Unauthorized)?;
    let caller = state.accounts.borrow().caller(&record);
    caller.ok_or(Error::Unauthorized)
}

/// Maximum number of active WebAuthn challenges held in memory.
const MAX_PASSKEY_CHALLENGES: usize = 1024;

/// Active WebAuthn challenges with 2-minute expiration.
#[derive(Default)]
pub struct PasskeyChallenges {
    entries: HashMap<String, Instant>,
}

impl PasskeyChallenges {
    pub fn insert(&mut self, challenge: String, now: Instant) {
        self.entries
            .retain(|_, time| now.duration_since(*time) < Duration::from_secs(120));
        if self.entries.len() >= MAX_PASSKEY_CHALLENGES {
            Self::prune_oldest(&mut self.entries);
        }
        self.entries.insert(challenge, now);
    }

    fn prune_oldest(entries: &mut HashMap<String, Instant>) {
        if let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, time)| *time)
            .map(|(k, _)| k.clone())
        {
            entries.remove(&oldest);
        }
    }

    pub fn consume(&mut self, challenge: &str, now: Instant) -> bool {
        self.entries
            .retain(|_, time| now.duration_since(*time) < Duration::from_secs(120));
        self.entries.remove(challenge).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// A request that the proxy of this process handed over, with the client IP headers that
    /// the peer of the proxy sent.
    fn handed_over(peer: &str, remote: &str, forwarded: &[(&'static str, &str)]) -> ProxiedClient {
        let mut headers = axum::http::HeaderMap::new();
        for (name, value) in forwarded {
            headers.append(*name, value.parse().unwrap());
        }
        ProxiedClient {
            peer: ip(peer),
            remote: ip(remote),
            forwarded: headers,
            secure: true,
            host: None,
        }
    }

    /// The client address of a handed-over request. The panel sees a loopback peer and headers
    /// that the proxy rewrote, so neither may decide the address.
    fn seen(trusted: &[&str], client: &ProxiedClient) -> IpAddr {
        let trusted: Vec<ipnet::IpNet> = trusted.iter().map(|net| net.parse().unwrap()).collect();
        let mut rewritten = axum::http::HeaderMap::new();
        rewritten.insert("x-forwarded-for", "192.0.2.200".parse().unwrap());
        client_ip_with(&trusted, ip("127.0.0.1"), &rewritten, Some(client))
    }

    /// The attack: an account that may only edit proxies points a route at the panel and trusts
    /// every address in the client IP settings of that proxy. A client then names any address in
    /// `X-Forwarded-For`, a provider header or a PROXY protocol header, and gets new sign-in
    /// attempts and a false audit address with each one. The required behavior: without a
    /// trusted proxy of the admin API, the client is the peer of the connection.
    #[test]
    fn a_handed_over_request_cannot_name_its_own_address() {
        let attacker = "203.0.113.7";
        let forged = [
            ("x-forwarded-for", "198.51.100.99"),
            ("x-real-ip", "198.51.100.98"),
            ("cf-connecting-ip", "198.51.100.97"),
            ("forwarded", "for=198.51.100.96"),
        ];
        let direct = handed_over(attacker, attacker, &forged);
        assert_eq!(seen(&[], &direct), ip(attacker));
        // A PROXY protocol header from a peer that the admin API does not trust.
        let proxy_header = handed_over(attacker, "198.51.100.95", &forged);
        assert_eq!(seen(&[], &proxy_header), ip(attacker));
        // Another trusted proxy does not make this peer trusted.
        assert_eq!(seen(&["10.0.0.0/8"], &proxy_header), ip(attacker));
    }

    /// A trusted proxy of the admin API in front of the port names the client: in
    /// `X-Forwarded-For` (the rightmost entry that is no trusted proxy; the client wrote the
    /// entries left of it), or in its PROXY protocol header.
    #[test]
    fn a_trusted_proxy_of_the_admin_api_names_the_client_of_a_handed_over_request() {
        let balancer = "10.0.0.5";
        let chain = [("x-forwarded-for", "203.0.113.195, 198.51.100.20")];
        let forwarded = handed_over(balancer, balancer, &chain);
        assert_eq!(seen(&["10.0.0.0/8"], &forwarded), ip("198.51.100.20"));
        let silent = handed_over(balancer, balancer, &[]);
        assert_eq!(seen(&["10.0.0.0/8"], &silent), ip(balancer));
        let proxy_header = handed_over(balancer, "198.51.100.30", &chain);
        assert_eq!(seen(&["10.0.0.0/8"], &proxy_header), ip("198.51.100.30"));
    }

    /// The edge server of a known CDN names its client in the header of its provider (Cloudflare:
    /// `CF-Connecting-IP`; 173.245.48.0/20 is a published Cloudflare range). The same header from
    /// any other peer is the word of the client.
    #[test]
    fn a_cdn_edge_names_the_client_of_a_handed_over_request() {
        let visitor = [("cf-connecting-ip", "198.51.100.40")];
        let edge = handed_over("173.245.48.10", "173.245.48.10", &visitor);
        assert_eq!(seen(&[], &edge), ip("198.51.100.40"));
        let other = handed_over("203.0.113.7", "203.0.113.7", &visitor);
        assert_eq!(seen(&[], &other), ip("203.0.113.7"));
    }

    /// Source: WebAuthn Level 2 7.1 step 9 (the origin of the registration matches the relying
    /// party). Without a public address the page and the request have the same host; a proxy can
    /// drop the port from the request.
    #[test]
    fn a_passkey_is_added_on_a_page_of_the_request_host() {
        for (origin, domain) in [
            ("http://localhost:46492", "localhost"),
            ("https://panel.example.com", "panel.example.com"),
            ("https://panel.example.com:8443", "PANEL.example.com"),
        ] {
            assert!(may_add_passkey(origin, None, domain), "{origin}");
        }
        for origin in [
            "https://admin.panel.example.com",
            "https://example.com",
            "https://attacker-panel.example.com",
            "https://panel.example.com/page",
            "https://user@panel.example.com",
            "panel.example.com",
            "null",
            "",
        ] {
            assert!(
                !may_add_passkey(origin, None, "panel.example.com"),
                "{origin}"
            );
        }
    }

    /// Source: the approved behavior of the public address: a passkey works only there.
    #[test]
    fn a_passkey_is_added_only_at_the_public_address() -> anyhow::Result<()> {
        for address in [
            "https://panel.example.com",
            "https://panel.example.com/r3",
            "https://panel.example.com:443",
        ] {
            let address: PublicUrl = address.parse()?;
            let allowed = |origin| may_add_passkey(origin, Some(&address), "localhost");
            assert!(allowed("https://panel.example.com"));
            for origin in [
                "https://panel.example.com:8443",
                "http://panel.example.com",
                "https://admin.panel.example.com",
                "http://localhost:46492",
            ] {
                assert!(!allowed(origin), "{origin}");
            }
        }
        Ok(())
    }

    #[test]
    fn passkey_challenges_cap_and_expiry() {
        let mut challenges = PasskeyChallenges::default();
        let now = Instant::now();
        for i in 0..1030 {
            challenges.insert(format!("ch_{i}"), now + Duration::from_millis(i as u64));
        }
        assert!(challenges.entries.len() <= MAX_PASSKEY_CHALLENGES);
        assert!(!challenges.consume("ch_0", now));
        assert!(challenges.consume("ch_1029", now + Duration::from_millis(1029)));

        let expired = now + Duration::from_secs(125);
        assert!(!challenges.consume("ch_1028", expired));
    }

    #[test]
    fn bearer_scope_downgrades_to_viewer_when_read_only() {
        let caller = Caller {
            username: "admin".to_string(),
            role: Role::Admin,
            proxies: None,
            client: None,
        };
        let read_caller = apply_scope_to_caller(caller.clone(), "read");
        assert_eq!(read_caller.role, Role::Viewer);

        let edit_caller = apply_scope_to_caller(caller.clone(), "read edit");
        assert_eq!(edit_caller.role, Role::Admin);

        let edit_only_caller = apply_scope_to_caller(caller, "edit");
        assert_eq!(edit_only_caller.role, Role::Admin);
    }

    #[test]
    fn verify_origin_enforces_port_and_sec_fetch_site() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::HOST, "localhost:46492".parse().unwrap());
        headers.insert(
            axum::http::header::COOKIE,
            format!("{ADMIN_SESSION_COOKIE}=xyz").parse().unwrap(),
        );

        // Cross-origin with different port -> rejected
        headers.insert(
            axum::http::header::ORIGIN,
            "http://localhost:3000".parse().unwrap(),
        );
        assert!(verify_origin(&headers, None).is_err());

        // Same-origin with exact port -> allowed
        headers.insert(
            axum::http::header::ORIGIN,
            "http://localhost:46492".parse().unwrap(),
        );
        assert!(verify_origin(&headers, None).is_ok());

        // Sec-fetch-site same-site -> rejected
        headers.insert("sec-fetch-site", "same-site".parse().unwrap());
        assert!(verify_origin(&headers, None).is_err());

        // Sec-fetch-site same-origin -> allowed
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(verify_origin(&headers, None).is_ok());
    }

    /// Source: RFC 3986 3.2.2 (an IPv6 host is in brackets, its colons are not the port) and
    /// RFC 6454 4 (the origin is the scheme, the host and the port).
    #[test]
    fn an_origin_with_an_ipv6_host_matches_its_own_port() -> anyhow::Result<()> {
        for (host, origin, allowed) in [
            ("[2001:db8::1]:46492", "http://[2001:db8::1]:46492", true),
            ("[2001:db8::1]", "https://[2001:db8::1]", true),
            ("[2001:db8::1]:46492", "http://[2001:db8::1]:3000", false),
            ("[2001:db8::1]:46492", "http://[2001:db8::2]:46492", false),
            ("[2001:db8::1]:46492", "http://[2001:db8::1]", false),
        ] {
            let headers = axum::http::HeaderMap::from_iter([
                (axum::http::header::HOST, host.parse()?),
                (axum::http::header::ORIGIN, origin.parse()?),
            ]);
            let result = verify_origin(&headers, None);
            assert_eq!(result.is_ok(), allowed, "{origin} at {host}");
        }
        Ok(())
    }

    /// Source: RFC 3986 3.2.2 and WebAuthn Level 2 7.1 step 9. The page of another IPv6 address
    /// adds no passkey.
    #[test]
    fn a_passkey_is_added_only_at_the_same_ipv6_address() -> anyhow::Result<()> {
        let host = "[2001:db8::1]:46492".parse()?;
        let headers = axum::http::HeaderMap::from_iter([(axum::http::header::HOST, host)]);
        let domain = domain_from_headers(&headers).unwrap_or_default();
        assert!(may_add_passkey("http://[2001:db8::1]:46492", None, &domain));
        assert!(!may_add_passkey(
            "http://[2001:db8::2]:46492",
            None,
            &domain
        ));
        Ok(())
    }

    #[test]
    fn the_forwarded_client_is_the_rightmost_untrusted_address() {
        let trusted: Vec<ipnet::IpNet> = vec!["10.0.0.0/8".parse().unwrap()];
        let mut headers = axum::http::HeaderMap::new();
        // The client wrote 1.2.3.4 itself; the trusted proxy appended the real client.
        headers.insert("x-forwarded-for", "1.2.3.4, 203.0.113.9".parse().unwrap());
        assert_eq!(
            forwarded_client_ip(&trusted, &headers),
            Some("203.0.113.9".parse().unwrap())
        );
        headers.insert("x-forwarded-for", "203.0.113.9, 10.0.0.7".parse().unwrap());
        assert_eq!(
            forwarded_client_ip(&trusted, &headers),
            Some("203.0.113.9".parse().unwrap())
        );
        // A client sends X-Real-IP through a proxy that does not write it.
        headers.remove("x-forwarded-for");
        headers.insert("x-real-ip", "198.51.100.4".parse().unwrap());
        assert_eq!(forwarded_client_ip(&trusted, &headers), None);
    }

    #[test]
    fn is_secure_request_derives_security_from_network_and_headers() {
        let trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];
        let loopback: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let remote: SocketAddr = "198.51.100.1:12345".parse().unwrap();

        // 1. Loopback without forwarded header -> false
        let headers = axum::http::HeaderMap::new();
        assert!(!is_secure_request(&trusted_proxies, &loopback, &headers));

        // 2. Loopback with trusted proto http -> false
        let mut headers_http = axum::http::HeaderMap::new();
        headers_http.insert("x-forwarded-proto", "http".parse().unwrap());
        assert!(!is_secure_request(
            &trusted_proxies,
            &loopback,
            &headers_http
        ));

        // 3. Loopback with trusted proto https -> true
        let mut headers_https = axum::http::HeaderMap::new();
        headers_https.insert("x-forwarded-proto", "https".parse().unwrap());
        assert!(is_secure_request(
            &trusted_proxies,
            &loopback,
            &headers_https
        ));

        // 4. Remote connection -> always true
        assert!(is_secure_request(&trusted_proxies, &remote, &headers));

        // 5. Untrusted client sending x-forwarded-proto is ignored
        let empty_trusted: Vec<ipnet::IpNet> = Vec::new();
        assert!(!is_secure_request(
            &empty_trusted,
            &loopback,
            &headers_https
        ));
    }

    #[tokio::test]
    async fn sanitize_audit_username_prevents_password_and_invalid_leakage() {
        let temp_dir =
            std::env::temp_dir().join(format!("r3-auth-test-{}", r3v3rs3_api::id::ShortId::new()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let _ = crate::log::open_database(&temp_dir.join("log.db"))
            .await
            .unwrap();
        let app_info = crate::config::app_info("0.0.0-test", &temp_dir, &temp_dir);
        let data = Arc::new(tokio::sync::Mutex::new(
            crate::admin::Data::new(app_info).await.unwrap(),
        ));
        let (sender, _) = tokio::sync::mpsc::channel(1);
        let (event, _) = tokio::sync::broadcast::channel(1);
        let mut accounts_map = HashMap::new();
        accounts_map.insert("admin".to_string(), r3v3rs3_api::auth::Account::default());
        let directory = Arc::new(crate::accounts::AccountDirectory::new(&accounts_map));
        let (_, accounts) = tokio::sync::watch::channel(directory);
        let (process, _) = tokio::sync::mpsc::channel(1);
        let state = AppState {
            sender,
            event,
            event_listener_counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            accounts,
            process,
            upgrade_stage: Arc::new(std::sync::Mutex::new(None)),
            data,
        };

        // 1. Existing account is retained
        assert_eq!(sanitize_audit_username(&state, "admin"), "admin");

        // 2. Unknown account (valid format, but not in directory) is redacted
        assert_eq!(
            sanitize_audit_username(&state, "secretpass123"),
            "[unknown-account]"
        );

        // 3. Invalid username format (contains invalid characters or spaces) is redacted
        assert_eq!(
            sanitize_audit_username(&state, "secret:password"),
            "[invalid-username]"
        );
        assert_eq!(
            sanitize_audit_username(&state, "secret password"),
            "[invalid-username]"
        );
        assert_eq!(sanitize_audit_username(&state, ""), "[invalid-username]");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn extract_rp_id_prioritizes_public_url_over_forwarded_host() {
        let temp_dir =
            std::env::temp_dir().join(format!("r3-rpid-test-{}", r3v3rs3_api::id::ShortId::new()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let _ = crate::log::open_database(&temp_dir.join("log.db"))
            .await
            .unwrap();
        let app_info = crate::config::app_info("0.0.0-test", &temp_dir, &temp_dir);
        let mut app_data = crate::admin::Data::new(app_info).await.unwrap();
        app_data.config.public_url = "https://panel.example.com".parse().ok();
        let data = Arc::new(tokio::sync::Mutex::new(app_data));
        let (sender, _) = tokio::sync::mpsc::channel(1);
        let (event, _) = tokio::sync::broadcast::channel(1);
        let (_, accounts) = tokio::sync::watch::channel(Arc::new(Default::default()));
        let (process, _) = tokio::sync::mpsc::channel(1);
        let state = AppState {
            sender,
            event,
            event_listener_counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            accounts,
            process,
            upgrade_stage: Arc::new(std::sync::Mutex::new(None)),
            data,
        };

        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-host", "attacker.com".parse().unwrap());
        headers.insert("host", "another-attacker.com".parse().unwrap());

        // 1. With configured public_url, attacker headers are ignored
        let rp_id = extract_rp_id(&state, &headers).await;
        assert_eq!(rp_id, "panel.example.com");

        // 2. Without public_url, host header is preferred over x-forwarded-host
        state.data.lock().await.config.public_url = None;
        let rp_id = extract_rp_id(&state, &headers).await;
        assert_eq!(rp_id, "another-attacker.com");

        // 3. When host is loopback/localhost (reverse-proxied), x-forwarded-host is used
        headers.insert("host", "127.0.0.1:46492".parse().unwrap());
        headers.insert("x-forwarded-host", "admin.example.com".parse().unwrap());
        let rp_id = extract_rp_id(&state, &headers).await;
        assert_eq!(rp_id, "admin.example.com");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn logout_cookie_sets_max_age_zero_and_security_attributes() {
        let cookie = Cookie::build((ADMIN_SESSION_COOKIE, ""))
            .http_only(true)
            .same_site(SameSite::Lax)
            .path("/")
            .max_age(time::Duration::ZERO)
            .secure(true)
            .build();
        assert_eq!(cookie.value(), "");
        assert_eq!(cookie.path(), Some("/"));
        assert_eq!(cookie.max_age(), Some(time::Duration::ZERO));
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.same_site(), Some(SameSite::Lax));
        assert_eq!(cookie.secure(), Some(true));
    }
}
