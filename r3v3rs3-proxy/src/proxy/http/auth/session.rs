use super::super::cookie::{cookie_values, remove_cookie};
use super::super::page::PagePreferences;
use super::{AuthContext, AuthRejection, COOKIE_CHALLENGE, cross_origin_rejected, verify_origin};
use crate::accounts::AccountDirectory;
use crate::config::storage::Storage;
use crate::security::ban::{SharedIpBans, ban_wait};
use crate::security::login_attempts::{
    LoginAttempts, LoginReservation, Refusal, SharedLoginAttempts, TotpReservation,
    retry_after_seconds,
};
use crate::sessions::{self, SessionBackend, SessionRecord, SessionScope};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Body,
    header::{
        ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderMap, HeaderName,
        HeaderValue, LOCATION, PRAGMA, REFERRER_POLICY, RETRY_AFTER, SET_COOKIE, WWW_AUTHENTICATE,
    },
};
use r3v3rs3_api::{
    app::AdminConfig,
    auth::{LoginMethod, LoginRequest, LoginResponse},
    client_ip::canonical_client_ip,
    error::Error,
    id::ShortId,
};
use sailfish::TemplateOnce;
use std::{
    collections::HashMap,
    fmt,
    net::IpAddr,
    ops::ControlFlow,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use tracing::{error, warn};
use url::form_urlencoded;

/// Name of the session cookie. The cookie has no `Domain` attribute, so the browser sends it
/// only to the host that set it.
const COOKIE_NAME: &str = "r3v3rs3_session";

/// Path segments below the route path that lead to the sign-in endpoints.
pub(crate) const ENDPOINT_PREFIX: [&str; 2] = [".r3v3rs3", "auth"];

const MAX_FORM_SIZE: usize = 8 * 1024;
const MAX_REDIRECT_LENGTH: usize = 2048;

const CONTENT_SECURITY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'";
const INVALID_CREDENTIALS: &str = "login.invalid_credentials";
const TOTP_REQUIRED: &str = "login.totp_required";
const TOO_MANY_ATTEMPTS: &str = "login.too_many_attempts";

/// Signs clients in with the panel accounts and keeps their sessions. The server keeps one
/// instance for all proxies, so the sessions survive a proxy reload.
pub struct SessionService {
    storage: Arc<dyn Storage>,
    backend: Arc<dyn SessionBackend>,
    accounts: watch::Receiver<Arc<AccountDirectory>>,
    state: Arc<Mutex<SessionState>>,
}

struct SessionState {
    config: AdminConfig,
    attempts: SharedLoginAttempts,
    bans: SharedIpBans,
    rate_limits: HashMap<IpAddr, (u32, Instant)>,
    /// The token exchanges of the OIDC callbacks that run or that the provider refused, for each
    /// client address.
    exchanges: LoginAttempts<IpAddr>,
}

/// A reserved token exchange of an OIDC callback. Without a result the drop gives it back, so a
/// provider that does not answer and a client that hangs up use up no attempt.
pub(super) struct ExchangeReservation {
    state: Arc<Mutex<SessionState>>,
    client: IpAddr,
    settled: bool,
}

impl ExchangeReservation {
    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts an exchange that the provider refused.
    pub(super) fn refused(mut self) {
        self.settled = true;
        let mut state = self.state();
        let max = state.config.max_login_attempts;
        let reset = state.config.login_attempts_reset;
        state
            .exchanges
            .record_failure(self.client, max, reset, Instant::now());
    }

    /// Forgets the refused exchanges of the address after a sign-in.
    pub(super) fn succeed(mut self) {
        self.settled = true;
        self.state().exchanges.clear(&self.client);
    }
}

impl Drop for ExchangeReservation {
    fn drop(&mut self) {
        if !self.settled {
            self.state().exchanges.release(&self.client);
        }
    }
}

enum Verification {
    Success,
    TotpRequired,
    Failed,
    /// The password was right, but the account sent too many wrong TOTP codes. The block ends
    /// after this time.
    Blocked(Duration),
    /// The server could not check the credentials, so they are neither right nor wrong.
    Unavailable,
}

impl From<Error> for Verification {
    fn from(err: Error) -> Self {
        match err {
            Error::InvalidLoginCredentials => Self::Failed,
            _ => Self::Unavailable,
        }
    }
}

impl fmt::Debug for SessionService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionService").finish_non_exhaustive()
    }
}

impl SessionState {
    fn expiry(&self) -> Duration {
        sessions::expiry(&self.config)
    }

    fn check_rate_limit(&mut self, ip: &IpAddr, now: Instant) -> bool {
        self.rate_limits
            .retain(|_, (_, time)| now.duration_since(*time) < Duration::from_secs(2));
        if self.rate_limits.len() >= 1024
            && let Some(oldest) = self
                .rate_limits
                .iter()
                .min_by_key(|(_, (_, time))| *time)
                .map(|(k, _)| *k)
        {
            self.rate_limits.remove(&oldest);
        }
        let entry = self.rate_limits.entry(*ip).or_insert((0, now));
        if now.duration_since(entry.1) >= Duration::from_secs(1) {
            *entry = (1, now);
            true
        } else if entry.0 < 10 {
            entry.0 += 1;
            true
        } else {
            false
        }
    }
}

impl SessionService {
    pub fn new(
        storage: Arc<dyn Storage>,
        backend: Arc<dyn SessionBackend>,
        accounts: watch::Receiver<Arc<AccountDirectory>>,
        config: AdminConfig,
    ) -> Self {
        let state = Arc::new(Mutex::new(SessionState {
            config,
            attempts: SharedLoginAttempts::default(),
            bans: SharedIpBans::default(),
            rate_limits: HashMap::new(),
            exchanges: LoginAttempts::default(),
        }));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak_state = Arc::downgrade(&state);
            handle.spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(30));
                loop {
                    interval.tick().await;
                    let Some(state_arc) = weak_state.upgrade() else {
                        break;
                    };
                    let now = Instant::now();
                    let mut state = state_arc.lock().unwrap_or_else(PoisonError::into_inner);
                    let reset = state.config.login_attempts_reset;
                    state.attempts.prune_expired(reset, now);
                    state.exchanges.prune_expired(reset, now);
                }
            });
        }
        Self {
            storage,
            backend,
            accounts,
            state,
        }
    }

    pub fn set_config(&self, config: AdminConfig) {
        self.state().config = config;
    }

    /// The failed sign-ins, which the admin API of this process counts too.
    pub fn login_attempts(&self) -> SharedLoginAttempts {
        self.state().attempts.clone()
    }

    /// Reserves a token exchange of an OIDC callback for the client address. Returns the time to
    /// wait while the exchanges of the address that run, together with the ones the provider
    /// refused, reach `max_login_attempts`, so a client cannot make the server send requests to
    /// the provider without a limit.
    pub(super) fn reserve_exchange(&self, client: IpAddr) -> Result<ExchangeReservation, Duration> {
        let client = canonical_client_ip(client);
        let mut state = self.state();
        let max = state.config.max_login_attempts;
        let reset = state.config.login_attempts_reset;
        let now = Instant::now();
        if !state.exchanges.acquire(&client, max, reset, now) {
            let refusal = state.exchanges.refusal(&client, max, reset, now);
            return Err(refusal.unwrap_or(Refusal::Busy).wait());
        }
        Ok(ExchangeReservation {
            state: self.state.clone(),
            client,
            settled: false,
        })
    }

    /// The banned addresses, which the admin API of this process uses, lists and releases too.
    pub fn ip_bans(&self) -> SharedIpBans {
        self.state().bans.clone()
    }

    fn state(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns true when the token belongs to an unexpired session of the host that this
    /// authenticator started (`binding`), and the account of the session still sees the proxy.
    async fn is_valid(&self, token: &str, host: &str, proxy: ShortId, binding: &str) -> bool {
        let expiry = self.state().expiry();
        match self.backend.get(SessionScope::Proxy, token).await {
            Ok(record) => record.is_some_and(|record| {
                record.is_active(expiry)
                    && record.subject.eq_ignore_ascii_case(host)
                    && record.binding.as_deref() == Some(binding)
                    && self.can_open(&record, proxy)
            }),
            Err(err) => {
                warn!(%err, "failed to read the session");
                false
            }
        }
    }

    /// True when the account of the session sees the proxy and did not change after the start of
    /// the session.
    fn can_open(&self, record: &SessionRecord, proxy: ShortId) -> bool {
        record.account.as_deref().is_some_and(|account| {
            self.accounts
                .borrow()
                .can_open(account, record.started_at, proxy)
        })
    }

    /// Starts the session and returns its token and lifetime.
    async fn create_session(&self, record: SessionRecord) -> Result<(String, Duration), Error> {
        let expiry = self.state().expiry();
        let token = self
            .backend
            .create(SessionScope::Proxy, record, expiry)
            .await?;
        Ok((token, expiry))
    }

    pub(crate) async fn create_proxy_session(
        &self,
        host: &str,
        account: &str,
        binding: &str,
    ) -> Result<(String, Duration), Error> {
        let record = SessionRecord::proxy(host, account, binding);
        self.create_session(record).await
    }

    /// Returns the account of an unexpired session of the host that the authenticator of `binding`
    /// started. A token minted by another proxy, route or auth method has a different binding and
    /// returns `None`.
    pub(crate) async fn get_proxy_session(
        &self,
        token: &str,
        host: &str,
        binding: &str,
    ) -> Option<String> {
        let expiry = self.state().expiry();
        match self.backend.get(SessionScope::Proxy, token).await {
            Ok(Some(record))
                if record.is_active(expiry)
                    && record.subject.eq_ignore_ascii_case(host)
                    && record.binding.as_deref() == Some(binding) =>
            {
                record.account
            }
            _ => None,
        }
    }

    pub(crate) async fn remove_proxy_session(&self, token: &str) {
        self.remove_session(token).await;
    }

    async fn remove_session(&self, token: &str) {
        if let Err(err) = self.backend.remove(SessionScope::Proxy, token).await {
            warn!(%err, "failed to end the session");
        }
    }

    /// Reserves a sign-in, or returns why it is refused and the time to wait.
    fn reserve_attempt(
        &self,
        client_ip: IpAddr,
        username: &str,
    ) -> Result<LoginReservation, (Error, Duration)> {
        let mut state = self.state();
        let now = Instant::now();
        if !state.check_rate_limit(&client_ip, now) {
            // The limit counts the requests of one second.
            return Err((Error::TooManyLoginAttempts, Duration::from_secs(1)));
        }
        if let Err(err) = state.bans.check_banned(&client_ip, now) {
            let wait = ban_wait(&err);
            return Err((err, wait));
        }
        let reset = state.config.login_attempts_reset;
        let max = state.config.max_login_attempts;
        let key = (client_ip, username.to_string());
        state
            .attempts
            .reserve(&key, max, reset, now)
            .ok_or_else(|| {
                let refusal = state.attempts.refusal(&key, max, reset, now);
                let wait = refusal.unwrap_or(Refusal::Busy).wait();
                (Error::TooManyLoginAttempts, wait)
            })
    }

    fn record_failure(&self, client_ip: IpAddr, attempt: LoginReservation) {
        let now = Instant::now();
        attempt.fail(now);
        let state = self.state();
        state.bans.record_failure(client_ip, &state.config, now);
    }

    fn clear_failures(&self, client_ip: &IpAddr, attempt: LoginReservation) {
        attempt.succeed(Instant::now());
        self.state().bans.clear(client_ip);
    }

    /// Checks the password, and the TOTP code when the account requires one. Every request carries
    /// both, so no earlier request can replace the password.
    async fn verify(&self, form: &LoginForm) -> Verification {
        let password = LoginMethod::Password {
            password: form.password.clone(),
        };
        match self.verify_account(&form.username, password).await {
            Ok(LoginResponse::Success) => Verification::Success,
            Ok(LoginResponse::TotpRequired) if form.totp.is_empty() => Verification::TotpRequired,
            Ok(LoginResponse::TotpRequired) => self.verify_totp(form).await,
            Err(err) => err.into(),
        }
    }

    /// Checks the TOTP code of an account whose password was right. The wrong codes of an account
    /// count over all addresses, together with the ones of the admin sign-in, so a client with
    /// the password gets no new guesses from another address.
    async fn verify_totp(&self, form: &LoginForm) -> Verification {
        // Reserved before the check, so codes that arrive together cannot pass the limit of the
        // account. Without a result the drop gives the check back.
        let reserved = match self.reserve_totp(&form.username) {
            Ok(reserved) => reserved,
            Err(wait) => return Verification::Blocked(wait),
        };
        let totp = LoginMethod::Totp {
            token: form.totp.clone(),
        };
        let verification = match self.verify_account(&form.username, totp).await {
            Ok(LoginResponse::Success) => Verification::Success,
            Ok(LoginResponse::TotpRequired) => Verification::Failed,
            Err(err) => err.into(),
        };
        match verification {
            Verification::Success => reserved.succeed(),
            Verification::Failed => {
                reserved.fail(Instant::now());
            }
            _ => {}
        }
        verification
    }

    /// Reserves the check of a TOTP code of the account, or returns the time to wait when it has
    /// no code left.
    fn reserve_totp(&self, username: &str) -> Result<TotpReservation, Duration> {
        let state = self.state();
        let max = state.config.max_login_attempts;
        let reset = state.config.login_attempts_reset;
        let now = Instant::now();
        state
            .attempts
            .reserve_totp(None, username, max, reset, now)
            .ok_or_else(|| {
                let block = state.attempts.totp_block(username, now);
                block.unwrap_or_else(|| Refusal::Busy.wait())
            })
    }

    /// Verifies the credential on a blocking thread, bounded by PASSWORD_HASH_SEMAPHORE.
    async fn verify_account(
        &self,
        username: &str,
        method: LoginMethod,
    ) -> Result<LoginResponse, Error> {
        let _permit = match tokio::time::timeout(
            super::HASH_PERMIT_TIMEOUT,
            super::PASSWORD_HASH_SEMAPHORE.acquire(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            _ => return Err(Error::TooManyLoginAttempts),
        };
        let storage = self.storage.clone();
        let request = LoginRequest {
            username: username.to_string(),
            method,
        };
        let runtime = tokio::runtime::Handle::current();
        // The sign-in page of a proxy takes no passkey, so no address of the panel is needed.
        tokio::task::spawn_blocking(move || runtime.block_on(storage.verify_account(request, None)))
            .await
            .map_err(|err| {
                error!(%err, "failed to verify the account");
                Error::FailedToLoadAccounts
            })?
    }
}

/// Requires a session that a client gets by signing in with a panel account.
#[derive(Debug)]
pub struct SessionAuthenticator {
    service: Arc<SessionService>,
    proxy: ShortId,
}

enum Action {
    Page,
    Login,
    Logout,
    NotAllowed(&'static str),
    NotFound,
}

impl SessionAuthenticator {
    pub fn new(service: Arc<SessionService>, proxy: ShortId) -> Self {
        Self { service, proxy }
    }

    /// Serves the sign-in endpoints below the route path. Other requests continue.
    pub async fn serve<B>(
        &self,
        req: Request<B>,
        ctx: &AuthContext<'_>,
    ) -> ControlFlow<Response<Full<Bytes>>, Request<B>>
    where
        B: Body<Data = Bytes>,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let Some(endpoint) = endpoint(ctx.path_segments) else {
            return ControlFlow::Continue(req);
        };
        let requested = action(endpoint, req.method());
        let response = match requested {
            Action::Page => login_page(
                LoginTemplate {
                    username: "",
                    redirect: &query_redirect(&req),
                    error: None,
                    totp: false,
                    preferences: ctx.preferences,
                },
                StatusCode::OK,
            ),
            Action::Login => self.login(req, ctx).await,
            Action::Logout => self.logout(req.headers(), ctx).await,
            Action::NotAllowed(allow) => method_not_allowed(allow),
            Action::NotFound => text_response(StatusCode::NOT_FOUND, "Not Found"),
        };
        ControlFlow::Break(response)
    }

    /// Lets a request with a valid session through and removes the session cookie from it.
    pub async fn authorize<B>(
        &self,
        req: &mut Request<B>,
        ctx: &AuthContext<'_>,
    ) -> Result<(), AuthRejection> {
        let host = ctx.host.unwrap_or_default();
        let binding = session_binding(self.proxy);
        // The browser may send a session cookie for every nested route, so try each value and
        // accept the one this authenticator started.
        let tokens: Vec<String> = cookie_values(req.headers(), COOKIE_NAME)
            .map(str::to_string)
            .collect();
        let mut signed_in = false;
        for token in &tokens {
            if self
                .service
                .is_valid(token, host, self.proxy, &binding)
                .await
            {
                signed_in = true;
                break;
            }
        }
        if !signed_in {
            return Err(AuthRejection::Response(Box::new(sign_in_required(
                req, ctx,
            ))));
        }
        remove_session_cookie(req.headers_mut());
        Ok(())
    }

    async fn complete_login(
        &self,
        record: SessionRecord,
        form: &LoginForm,
        ctx: &AuthContext<'_>,
    ) -> Response<Full<Bytes>> {
        let (token, expiry) = match self.service.create_session(record).await {
            Ok(session) => session,
            Err(err) => {
                error!(%err, "failed to start the session");
                return text_response(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable");
            }
        };
        let path = cookie_path(ctx);
        let cookie = format!(
            "{COOKIE_NAME}={token}; Path={path}; Max-Age={}; HttpOnly; SameSite=Lax{}",
            expiry.as_secs(),
            secure_attribute(ctx)
        );
        redirect_response(StatusCode::SEE_OTHER, &form.redirect, Some(&cookie))
    }

    async fn login<B>(&self, req: Request<B>, ctx: &AuthContext<'_>) -> Response<Full<Bytes>>
    where
        B: Body<Data = Bytes>,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        // A form that another site posts would sign the visitor in to the account of an attacker,
        // and would use up the attempts of the visitor's address.
        if !verify_origin(req.headers(), ctx) {
            return cross_origin_rejected();
        }
        let Some(form) = read_form(req.into_body()).await else {
            return text_response(StatusCode::BAD_REQUEST, "Bad Request");
        };
        let client_ip = canonical_client_ip(ctx.peer);
        let attempt = match self.service.reserve_attempt(client_ip, &form.username) {
            Ok(attempt) => attempt,
            Err((err, wait)) => {
                warn!(peer = %ctx.peer, %err, "sign-in blocked");
                return blocked_page(&form, ctx, wait);
            }
        };
        let record = SessionRecord::proxy(
            ctx.host.unwrap_or_default(),
            &form.username,
            &session_binding(self.proxy),
        );
        let verification = match self.service.verify(&form).await {
            // The answer is the same for every username, so it does not tell which accounts exist.
            Verification::Unavailable => Verification::Unavailable,
            Verification::Failed => Verification::Failed,
            // An account that does not see the proxy gets the answer of a wrong password.
            _ if !self.service.can_open(&record, self.proxy) => Verification::Failed,
            verification => verification,
        };
        self.finish_login(verification, attempt, record, &form, ctx)
            .await
    }

    /// Answers a sign-in whose credentials were checked.
    async fn finish_login(
        &self,
        verification: Verification,
        attempt: LoginReservation,
        record: SessionRecord,
        form: &LoginForm,
        ctx: &AuthContext<'_>,
    ) -> Response<Full<Bytes>> {
        let client_ip = canonical_client_ip(ctx.peer);
        match verification {
            Verification::Success => {
                self.service.clear_failures(&client_ip, attempt);
                self.complete_login(record, form, ctx).await
            }
            Verification::TotpRequired => {
                drop(attempt);
                render_login_page(form, ctx, TOTP_REQUIRED, true, StatusCode::UNAUTHORIZED)
            }
            // The password was right, so the drop gives the attempt of the address back: the
            // limit of the wrong codes holds the account.
            Verification::Blocked(wait) => {
                warn!(peer = %ctx.peer, "sign-in blocked");
                blocked_page(form, ctx, wait)
            }
            // The drop of the attempt gives it back: nobody guessed a password.
            Verification::Unavailable => {
                error!(peer = %ctx.peer, "failed to check a sign-in");
                text_response(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable")
            }
            Verification::Failed => {
                warn!(peer = %ctx.peer, "sign-in failed");
                self.service.record_failure(client_ip, attempt);
                render_login_page(
                    form,
                    ctx,
                    INVALID_CREDENTIALS,
                    false,
                    StatusCode::UNAUTHORIZED,
                )
            }
        }
    }

    async fn logout(&self, headers: &HeaderMap, ctx: &AuthContext<'_>) -> Response<Full<Bytes>> {
        if !verify_origin(headers, ctx) {
            return cross_origin_rejected();
        }
        let host = ctx.host.unwrap_or_default();
        let binding = session_binding(self.proxy);
        // End only the session this authenticator started, so a logout of one nested route keeps
        // the sessions of the others.
        for token in cookie_values(headers, COOKIE_NAME) {
            if self
                .service
                .is_valid(token, host, self.proxy, &binding)
                .await
            {
                self.service.remove_session(token).await;
            }
        }
        let path = cookie_path(ctx);
        let cookie = format!(
            "{COOKIE_NAME}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax{}",
            secure_attribute(ctx)
        );
        redirect_response(StatusCode::SEE_OTHER, &login_path(ctx), Some(&cookie))
    }
}

/// Returns the name of the sign-in endpoint when the path below the route leads to one.
fn endpoint(segments: &[String]) -> Option<&str> {
    match segments {
        [first, second, name]
            if first.as_str() == ENDPOINT_PREFIX[0] && second.as_str() == ENDPOINT_PREFIX[1] =>
        {
            Some(name.as_str())
        }
        _ => None,
    }
}

fn action(endpoint: &str, method: &Method) -> Action {
    let read = *method == Method::GET || *method == Method::HEAD;
    match (endpoint, read, *method == Method::POST) {
        ("login", true, _) => Action::Page,
        ("login", _, true) => Action::Login,
        ("logout", _, true) => Action::Logout,
        ("login", _, _) => Action::NotAllowed("GET, HEAD, POST"),
        ("logout", _, _) => Action::NotAllowed("POST"),
        _ => Action::NotFound,
    }
}

/// Sends a browser to the sign-in page. Other clients receive `401 Unauthorized`.
fn sign_in_required<B>(req: &Request<B>, ctx: &AuthContext<'_>) -> Response<Full<Bytes>> {
    if ![Method::GET, Method::HEAD].contains(req.method()) {
        return text_response(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let target = req
        .uri()
        .path_and_query()
        .map_or("/", |target| target.as_str());
    let redirect: String = form_urlencoded::byte_serialize(target.as_bytes()).collect();
    let location = format!("{}?redirect={redirect}", login_path(ctx));
    redirect_response(StatusCode::FOUND, &location, None)
}

fn login_path(ctx: &AuthContext<'_>) -> String {
    format!(
        "{}/{}/{}/login",
        ctx.base_path, ENDPOINT_PREFIX[0], ENDPOINT_PREFIX[1]
    )
}

fn secure_attribute(ctx: &AuthContext<'_>) -> &'static str {
    if ctx.proto == "http" { "" } else { "; Secure" }
}

fn cookie_path<'a>(ctx: &'a AuthContext<'_>) -> std::borrow::Cow<'a, str> {
    super::super::cookie::path_attribute(ctx.base_path)
}

fn query_redirect<B>(req: &Request<B>) -> String {
    let query = req.uri().query().unwrap_or_default();
    form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "redirect")
        .map_or_else(
            || "/".to_string(),
            |(_, value)| safe_redirect(&value).to_string(),
        )
}

/// Returns the target when it is a path on the same host, and `/` otherwise. This prevents an
/// open redirect to another site.
pub(crate) fn safe_redirect(target: &str) -> &str {
    let valid = target.starts_with('/')
        && !target.starts_with("//")
        && !target.starts_with("/\\")
        && target.len() <= MAX_REDIRECT_LENGTH
        && target.bytes().all(|b| b.is_ascii_graphic());
    if valid { target } else { "/" }
}

#[derive(Default)]
struct LoginForm {
    username: String,
    password: String,
    totp: String,
    redirect: String,
}

impl LoginForm {
    fn parse(body: &[u8]) -> Self {
        let mut form = Self::default();
        for (name, value) in form_urlencoded::parse(body) {
            let field = match name.as_ref() {
                "username" => &mut form.username,
                "password" => &mut form.password,
                "totp" => &mut form.totp,
                "redirect" => &mut form.redirect,
                _ => continue,
            };
            *field = value.into_owned();
        }
        Self {
            username: form.username.trim().to_string(),
            totp: form.totp.trim().to_string(),
            redirect: safe_redirect(&form.redirect).to_string(),
            password: form.password,
        }
    }
}

async fn read_form<B>(body: B) -> Option<LoginForm>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match Limited::new(body, MAX_FORM_SIZE).collect().await {
        Ok(body) => Some(LoginForm::parse(&body.to_bytes())),
        Err(err) => {
            warn!(%err, "failed to read the sign-in form");
            None
        }
    }
}

/// The binding of a panel-account session of `proxy`. A session cookie is accepted only by the
/// `Session` authenticator of the same proxy, never by another proxy or by an OIDC authenticator.
fn session_binding(proxy: ShortId) -> String {
    format!("session:{proxy}")
}

/// Removes the session cookie, so the upstream server never receives the session token.
pub(crate) fn remove_session_cookie(headers: &mut HeaderMap) {
    remove_cookie(headers, COOKIE_NAME);
}

fn render_login_page(
    form: &LoginForm,
    ctx: &AuthContext<'_>,
    error_key: &str,
    totp: bool,
    status: StatusCode,
) -> Response<Full<Bytes>> {
    let template = LoginTemplate {
        username: &form.username,
        redirect: &form.redirect,
        error: Some(ctx.preferences.locale.t(error_key)),
        totp,
        preferences: ctx.preferences,
    };
    login_page(template, status)
}

/// The sign-in page for a client that must wait before the next attempt.
fn blocked_page(form: &LoginForm, ctx: &AuthContext<'_>, wait: Duration) -> Response<Full<Bytes>> {
    let status = StatusCode::TOO_MANY_REQUESTS;
    let mut res = render_login_page(form, ctx, TOO_MANY_ATTEMPTS, false, status);
    res.headers_mut()
        .insert(RETRY_AFTER, retry_after_seconds(wait).into());
    res
}

#[derive(TemplateOnce)]
#[template(path = "login.stpl")]
struct LoginTemplate<'a> {
    username: &'a str,
    redirect: &'a str,
    error: Option<&'a str>,
    totp: bool,
    preferences: PagePreferences,
}

fn login_page(template: LoginTemplate<'_>, status: StatusCode) -> Response<Full<Bytes>> {
    let html = match template.render_once() {
        Ok(html) => html,
        Err(err) => {
            error!(%err, "failed to render the sign-in page");
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    let mut res = response(status, Bytes::from(html), "text/html; charset=utf-8");
    let headers = res.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    // `no-referrer` would make the browser post the form with `Origin: null` (Fetch standard,
    // "append a request Origin header"), which the sign-in refuses as a foreign page.
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    res
}

fn text_response(status: StatusCode, text: &'static str) -> Response<Full<Bytes>> {
    response(
        status,
        Bytes::from_static(text.as_bytes()),
        "text/plain; charset=utf-8",
    )
}

fn response(status: StatusCode, body: Bytes, content_type: &'static str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(body));
    *res.status_mut() = status;
    let headers = res.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(WWW_AUTHENTICATE, COOKIE_CHALLENGE);
    }
    res
}

fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    let mut res = text_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    res.headers_mut()
        .insert(ALLOW, HeaderValue::from_static(allow));
    res
}

/// Builds a redirect. The location and the cookie contain only visible ASCII characters, so a
/// header error is a bug and results in `500 Internal Server Error`.
fn redirect_response(
    status: StatusCode,
    location: &str,
    cookie: Option<&str>,
) -> Response<Full<Bytes>> {
    let mut res = text_response(status, "");
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate, private"),
    );
    res.headers_mut()
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    for (name, value) in [(LOCATION, Some(location)), (SET_COOKIE, cookie)] {
        let Some(value) = value else {
            continue;
        };
        match HeaderValue::from_str(value) {
            Ok(value) => {
                res.headers_mut().insert(name, value);
            }
            Err(err) => {
                error!(%err, %name, "invalid sign-in response header");
                return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
            }
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_redirect_keeps_same_host_paths() {
        assert_eq!(safe_redirect("/private?page=1"), "/private?page=1");
        for target in [
            "",
            "private",
            "//evil.example/",
            "/\\evil.example",
            "https://evil.example/",
            "/a b",
            "/\u{e9}",
        ] {
            assert_eq!(safe_redirect(target), "/", "{target}");
        }
    }

    #[test]
    fn login_form_is_parsed_and_trimmed() {
        let form = LoginForm::parse(
            b"username=+admin+&password=p%40ss+word&totp=+123456+&redirect=%2F%2Fevil.example&other=1",
        );
        assert_eq!(form.username, "admin");
        assert_eq!(form.password, "p@ss word");
        assert_eq!(form.totp, "123456");
        assert_eq!(form.redirect, "/");
    }

    #[test]
    fn endpoint_requires_the_prefix() {
        let segments = |path: &str| path.split('/').map(str::to_string).collect::<Vec<_>>();
        assert_eq!(endpoint(&segments(".r3v3rs3/auth/login")), Some("login"));
        assert_eq!(endpoint(&segments(".r3v3rs3/auth/login/extra")), None);
        assert_eq!(endpoint(&segments("auth/login/x")), None);
    }

    #[test]
    fn endpoint_methods() {
        assert!(matches!(action("login", &Method::HEAD), Action::Page));
        assert!(matches!(action("login", &Method::POST), Action::Login));
        assert!(matches!(action("logout", &Method::POST), Action::Logout));
        assert!(matches!(
            action("logout", &Method::GET),
            Action::NotAllowed("POST")
        ));
        assert!(matches!(action("other", &Method::GET), Action::NotFound));
    }

    /// Sends the sign-in form of a site from `peer`.
    async fn submit(
        page: &SessionAuthenticator,
        peer: IpAddr,
        username: &str,
    ) -> Response<Full<Bytes>> {
        let segments = [".r3v3rs3", "auth", "login"].map(str::to_string);
        let ctx = AuthContext {
            client: peer,
            peer,
            host: Some("site.example.com"),
            port: None,
            proto: "https",
            base_path: "",
            path_segments: &segments,
            preferences: PagePreferences::default(),
            vhosts: &[],
        };
        let form = format!("username={username}&password=secret");
        let req = Request::post("/.r3v3rs3/auth/login")
            .body(Full::new(Bytes::from(form)))
            .unwrap();
        match page.serve(req, &ctx).await {
            ControlFlow::Break(response) => response,
            ControlFlow::Continue(_) => panic!("the sign-in endpoint must answer"),
        }
    }

    /// What a browser sends with the form of the sign-in page of the site itself.
    const OWN_PAGE: (&str, &str) = ("sec-fetch-site", "same-origin");

    /// A site with the account `owner` (password `secret`), whose sign-in allows `max` failures.
    struct Site {
        service: Arc<SessionService>,
        page: SessionAuthenticator,
        owner: r3v3rs3_api::auth::Account,
        dir: std::path::PathBuf,
    }

    impl Site {
        async fn new(name: &str, max: u32, totp: bool) -> Self {
            let dir = std::env::temp_dir().join(format!("r3-{name}-{}", std::process::id()));
            let storage = crate::config::sqlite::SqliteStorage::open(&dir)
                .await
                .unwrap();
            let owner = storage
                .add_account("owner", "secret", totp, r3v3rs3_api::auth::Role::Admin)
                .await
                .unwrap();
            let accounts = AccountDirectory::new(&storage.load_accounts().await.unwrap());
            let (sender, receiver) = watch::channel(Arc::new(accounts));
            // The directory lives as long as the test process, like the one of a server.
            std::mem::forget(sender);
            let config = AdminConfig {
                max_login_attempts: max,
                ..Default::default()
            };
            let service = Arc::new(SessionService::new(
                Arc::new(storage),
                Arc::new(sessions::LocalSessions::default()),
                receiver,
                config,
            ));
            let page = SessionAuthenticator::new(service.clone(), ShortId::new());
            Self {
                service,
                page,
                owner,
                dir,
            }
        }

        /// Posts the form from the address `peer`, with one header that tells where the form
        /// comes from (`Sec-Fetch-Site` or `Origin`).
        async fn post(&self, peer: &str, form: &str, from: (&str, &str)) -> Response<Full<Bytes>> {
            let segments = [".r3v3rs3", "auth", "login"].map(str::to_string);
            let peer: IpAddr = peer.parse().unwrap();
            let ctx = AuthContext {
                client: peer,
                peer,
                host: Some("site.example.com"),
                port: None,
                proto: "https",
                base_path: "",
                path_segments: &segments,
                preferences: PagePreferences::default(),
                vhosts: &[],
            };
            let req = Request::post("/.r3v3rs3/auth/login")
                .header(from.0, from.1)
                .body(Full::new(Bytes::from(form.to_string())))
                .unwrap();
            match self.page.serve(req, &ctx).await {
                ControlFlow::Break(response) => response,
                ControlFlow::Continue(_) => panic!("the sign-in endpoint must answer"),
            }
        }

        /// Whether the wrong TOTP codes block the account, as the panel reads it.
        fn totp_blocked(&self) -> bool {
            let reset = AdminConfig::default().login_attempts_reset;
            self.service
                .login_attempts()
                .totp(|totp| totp.is_account_blocked("owner", reset, Instant::now()))
        }
    }

    /// Source: login CSRF (OWASP CSRF cheat sheet, "Login CSRF"). A page of another site posts
    /// the form with the account of the attacker, and the visitor then uses the site as that
    /// account. The same post with wrong passwords would use up the attempts of the visitor.
    #[tokio::test]
    async fn a_sign_in_form_from_another_site_is_refused() {
        let site = Site::new("session-csrf", 1, false).await;
        let peer = "203.0.113.93";

        // A page of another site, a sibling subdomain, and a sandboxed frame (`Origin: null`).
        let foreign = [
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-site", "same-site"),
            ("origin", "https://evil.example.com"),
            ("origin", "null"),
        ];
        for from in foreign {
            let forged = site
                .post(peer, "username=owner&password=secret", from)
                .await;
            assert_eq!(forged.status(), StatusCode::FORBIDDEN, "{from:?}");
            assert!(!forged.headers().contains_key(SET_COOKIE), "{from:?}");
            // One failure would block the username for this address: a forged form counts none.
            let wrong = site.post(peer, "username=owner&password=wrong", from).await;
            assert_eq!(wrong.status(), StatusCode::FORBIDDEN, "{from:?}");
        }

        // A browser that sends no `Sec-Fetch-Site`, for example on plain HTTP, names the site in
        // `Origin`.
        let own = site
            .post(
                peer,
                "username=owner&password=secret",
                ("origin", "https://site.example.com"),
            )
            .await;
        assert_eq!(own.status(), StatusCode::SEE_OTHER);
        assert!(own.headers().contains_key(SET_COOKIE));
        std::fs::remove_dir_all(&site.dir).unwrap();
    }

    /// A six-digit code that the account does not accept.
    fn wrong_code(owner: &r3v3rs3_api::auth::Account) -> &'static str {
        let accepted = [
            crate::config::account::current_totp_code(owner).unwrap(),
            crate::config::account::next_totp_code(owner).unwrap(),
        ];
        if accepted.iter().any(|code| code == "000000") {
            "500000"
        } else {
            "000000"
        }
    }

    /// Source: the attack on the second factor. A client that holds the password guesses the
    /// six-digit code, and takes a new address for each guess, so the limit of one address does
    /// not stop it. The wrong codes count for the account over all addresses. A client without
    /// the password must not get a tool to lock the owner out (OWASP authentication cheat sheet,
    /// account lockout), so its guesses do not count here, and a right code clears the count.
    #[tokio::test]
    async fn wrong_totp_codes_from_many_addresses_block_the_account() {
        let site = Site::new("session-totp", 2, true).await;
        let wrong = wrong_code(&site.owner);
        let guess = format!("username=owner&password=secret&totp={wrong}");

        for peer in ["203.0.113.101", "203.0.113.102"] {
            let form = format!("username=owner&password=wrong&totp={wrong}");
            let refused = site.post(peer, &form, OWN_PAGE).await;
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{peer}");
        }
        assert!(!site.totp_blocked(), "a wrong password counts no code");

        let first = site.post("203.0.113.103", &guess, OWN_PAGE).await;
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
        let code = crate::config::account::current_totp_code(&site.owner).unwrap();
        let right = format!("username=owner&password=secret&totp={code}");
        let signed_in = site.post("203.0.113.104", &right, OWN_PAGE).await;
        assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);

        // The sign-in cleared the first wrong code, so two more are allowed.
        for peer in ["203.0.113.105", "203.0.113.106"] {
            let refused = site.post(peer, &guess, OWN_PAGE).await;
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{peer}");
        }
        assert!(site.totp_blocked(), "the panel reads the same count");

        let next = crate::config::account::next_totp_code(&site.owner).unwrap();
        let right = format!("username=owner&password=secret&totp={next}");
        let blocked = site.post("203.0.113.107", &right, OWN_PAGE).await;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(!blocked.headers().contains_key(SET_COOKIE));
        assert_waits_for_the_reset(&blocked);
        std::fs::remove_dir_all(&site.dir).unwrap();
    }

    /// Source: RFC 6585 section 4 (a 429 tells how long to wait) and RFC 9110 section 10.2.3
    /// (`Retry-After` in seconds). The block of a sign-in, of a TOTP code and of an address ends
    /// after `login_attempts_reset`, so the answer names that time, less what already passed.
    fn assert_waits_for_the_reset(response: &Response<Full<Bytes>>) {
        let reset = AdminConfig::default().login_attempts_reset.as_secs();
        let seconds: u64 = response
            .headers()
            .get("retry-after")
            .expect("a refused sign-in names no time")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((reset - 60..=reset).contains(&seconds), "{seconds}");
    }

    /// A client that used up its attempts for one account learns when it can sign in again.
    #[tokio::test]
    async fn a_blocked_sign_in_names_the_time_to_wait() {
        let site = Site::new("session-retry-after", 1, false).await;
        let peer = "203.0.113.121";
        let wrong = "username=owner&password=wrong";
        let refused = site.post(peer, wrong, OWN_PAGE).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert!(!refused.headers().contains_key("retry-after"));

        let right = "username=owner&password=secret";
        let blocked = site.post(peer, right, OWN_PAGE).await;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_waits_for_the_reset(&blocked);
        std::fs::remove_dir_all(&site.dir).unwrap();
    }

    /// The attack of the test above, with the guesses sent at the same time: each one reads the
    /// count of the account before the check of another one raised it. The limit of the account
    /// (`max_login_attempts`) holds for the codes whose check runs too, so only that many codes
    /// are checked (RFC 6238 section 5.2: the verifier limits the attempts).
    #[tokio::test]
    async fn totp_codes_sent_together_cannot_pass_the_limit_of_the_account() {
        const LIMIT: usize = 3;
        let site = Site::new("session-totp-race", LIMIT as u32, true).await;
        let wrong = wrong_code(&site.owner);
        let guess = format!("username=owner&password=secret&totp={wrong}");
        // More guesses than password checks that run at once, so the first guesses reach the
        // check of the code while the other ones still wait for their password check.
        let parallel = super::super::PASSWORD_HASH_SEMAPHORE.available_permits();
        let guesses = (parallel + LIMIT + 1).min(26);
        let posts = (1..=guesses).map(|address| {
            let (site, guess) = (&site, &guess);
            async move {
                let peer = format!("203.0.113.{address}");
                site.post(&peer, guess, OWN_PAGE).await.status()
            }
        });
        let answers = futures::future::join_all(posts).await;

        let with = |status| answers.iter().filter(|answer| **answer == status).count();
        assert_eq!(with(StatusCode::UNAUTHORIZED), LIMIT, "checked codes");
        assert_eq!(with(StatusCode::TOO_MANY_REQUESTS), guesses - LIMIT);
        assert!(site.totp_blocked(), "the wrong codes block the account");
        std::fs::remove_dir_all(&site.dir).unwrap();
    }

    /// The panel lifts a ban through the shared handle. A ban that only the panel forgets keeps
    /// the client out of the site.
    #[tokio::test]
    async fn a_lifted_ban_lets_the_client_sign_in_to_the_site() {
        let dir = std::env::temp_dir().join(format!("r3-session-ban-{}", std::process::id()));
        let storage = crate::config::sqlite::SqliteStorage::open(&dir)
            .await
            .unwrap();
        storage
            .add_account("owner", "secret", false, r3v3rs3_api::auth::Role::Admin)
            .await
            .unwrap();
        let accounts = AccountDirectory::new(&storage.load_accounts().await.unwrap());
        let (_accounts, receiver) = watch::channel(Arc::new(accounts));
        // One failure blocks one username, and five failures ban the address.
        let config = AdminConfig {
            max_login_attempts: 1,
            ..Default::default()
        };
        let service = Arc::new(SessionService::new(
            Arc::new(storage),
            Arc::new(sessions::LocalSessions::default()),
            receiver,
            config,
        ));
        let page = SessionAuthenticator::new(service.clone(), ShortId::new());
        let peer: IpAddr = "203.0.113.92".parse().unwrap();
        for guess in ["a", "b", "c", "d", "e"] {
            let refused = submit(&page, peer, guess).await;
            assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{guess}");
        }

        let banned = submit(&page, peer, "owner").await;
        assert_eq!(banned.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(!banned.headers().contains_key(SET_COOKIE));
        assert_waits_for_the_reset(&banned);

        assert!(service.ip_bans().unban(&peer), "the handle holds the ban");
        let signed_in = submit(&page, peer, "owner").await;
        assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
        assert!(signed_in.headers().contains_key(SET_COOKIE));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn login_page_emits_anti_framing_headers() {
        let template = LoginTemplate {
            username: "",
            redirect: "/",
            error: None,
            totp: false,
            preferences: PagePreferences::default(),
        };
        let res = login_page(template, StatusCode::OK);
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(hyper::header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            CONTENT_SECURITY
        );
        assert_eq!(res.headers().get("x-frame-options").unwrap(), "DENY");
        // Source: the Fetch standard ("append a request Origin header"). Under `no-referrer` the
        // browser posts the form of this page with `Origin: null`, and the sign-in could not
        // tell it from the form of another site. `same-origin` sends the address of the page
        // only to the site itself.
        assert_eq!(
            res.headers().get(hyper::header::REFERRER_POLICY).unwrap(),
            "same-origin"
        );
    }
}
