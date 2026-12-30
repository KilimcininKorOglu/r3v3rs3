use super::super::cookie::{cookie_values, remove_cookie};
use super::super::origin;
use super::super::page::PagePreferences;
use super::session::{ENDPOINT_PREFIX, safe_redirect};
use super::{AuthContext, AuthRejection, COOKIE_CHALLENGE, cross_origin_rejected, verify_origin};
use crate::hyper_tls::client::HttpsConnector;
use crate::security::login_attempts::retry_after_seconds;
use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use base64::Engine;
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::Body,
    header::{
        ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName, HeaderValue,
        LOCATION, PRAGMA, RETRY_AFTER, SET_COOKIE, WWW_AUTHENTICATE,
    },
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use r3v3rs3_api::app::is_loopback_host;
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::policy::{OidcAuth, default_oidc_scopes, is_email_allowed, is_safe_oidc_endpoint};
use r3v3rs3_api::subject_name::SubjectName;
use r3v3rs3_api::vhost::VirtualHost;
use rand::distr::{Alphanumeric, SampleString};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio_rustls::rustls::ClientConfig;
use tracing::error;
use url::form_urlencoded;

use super::session::SessionService;

const COOKIE_NAME: &str = "r3v3rs3_oidc";
const STATE_COOKIE_NAME: &str = "r3v3rs3_oidc_state";
/// The length of a PKCE verifier, within the 43 to 128 characters of RFC 7636 section 4.1.
const VERIFIER_LENGTH: usize = 64;
const MAX_BODY_SIZE: usize = 1024 * 1024;
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct OidcAuthenticator {
    config: OidcAuth,
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    sessions: Arc<SessionService>,
    binding: String,
}

#[derive(Debug, PartialEq, Eq)]
enum OidcAction {
    Login,
    Callback,
    Logout,
    MethodNotAllowed(&'static str),
}

impl OidcAuthenticator {
    pub fn new(
        config: OidcAuth,
        tls_client_config: Arc<ClientConfig>,
        sessions: Arc<SessionService>,
        proxy: ShortId,
    ) -> Self {
        let client =
            Client::builder(TokioExecutor::new()).build(HttpsConnector::new(tls_client_config));
        let binding = oidc_binding(proxy, &config);
        Self {
            config,
            client,
            sessions,
            binding,
        }
    }

    pub async fn serve<B>(
        &self,
        req: Request<B>,
        ctx: &AuthContext<'_>,
    ) -> std::ops::ControlFlow<Response<Full<Bytes>>, Request<B>>
    where
        B: Body<Data = Bytes>,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let Some(action) = oidc_action(ctx.path_segments, req.method()) else {
            return std::ops::ControlFlow::Continue(req);
        };
        let response = match action {
            OidcAction::Login => self.handle_login(&req, ctx),
            OidcAction::Callback => self.handle_callback(req, ctx).await,
            OidcAction::Logout => self.handle_logout(req.headers(), ctx).await,
            OidcAction::MethodNotAllowed(allow) => method_not_allowed(allow),
        };
        std::ops::ControlFlow::Break(response)
    }

    pub async fn authorize<B>(
        &self,
        req: &mut Request<B>,
        ctx: &AuthContext<'_>,
    ) -> Result<(), AuthRejection> {
        let host = ctx.host.unwrap_or_default();
        // The browser may send an OIDC cookie for every nested route, so try each value and accept
        // the one this authenticator started (its proxy, route and provider config).
        let tokens: Vec<String> = cookie_values(req.headers(), COOKIE_NAME)
            .map(str::to_string)
            .collect();
        let mut user = None;
        for token in &tokens {
            if let Some(account) = self
                .sessions
                .get_proxy_session(token, host, &self.binding)
                .await
            {
                user = Some(account);
                break;
            }
        }
        let Some(user) = user else {
            return Err(AuthRejection::Response(Box::new(sign_in_required(
                req, ctx,
            ))));
        };
        if !is_email_allowed(&user, &self.config.allowed_emails) {
            let locale = PagePreferences::from_headers(req.headers()).locale;
            let page = forbidden_page(&user, locale);
            return Err(AuthRejection::Response(Box::new(page)));
        }
        remove_oidc_cookie(req.headers_mut());
        inject_user_headers(req.headers_mut(), &user);
        Ok(())
    }

    fn handle_login<B>(&self, req: &Request<B>, ctx: &AuthContext<'_>) -> Response<Full<Bytes>> {
        let target = query_redirect(req);
        let state = new_random_string(16);
        let verifier = new_random_string(VERIFIER_LENGTH);
        let auth_url = self.build_authorization_url(ctx, &state, &challenge_of(&verifier));
        // The target is client input: encoded, it cannot end the cookie value or add an attribute.
        let target: String = form_urlencoded::byte_serialize(target.as_bytes()).collect();
        let state_val = format!("{state}:{verifier}:{target}");
        let secure = secure_attr(ctx);
        let path = cookie_path(ctx);
        let cookie = format!(
            "{STATE_COOKIE_NAME}={state_val}; Path={path}; Max-Age=300; HttpOnly; SameSite=Lax{secure}"
        );
        redirect_response(StatusCode::FOUND, &auth_url, Some(&cookie))
    }

    async fn handle_callback<B>(
        &self,
        req: Request<B>,
        ctx: &AuthContext<'_>,
    ) -> Response<Full<Bytes>>
    where
        B: Body<Data = Bytes>,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let query = req.uri().query().unwrap_or_default();
        let Some((code, state)) = parse_callback_params(query) else {
            return text_response(StatusCode::BAD_REQUEST, "Missing code or state parameter\n");
        };
        let Some(pending) = read_state_cookie(req.headers()) else {
            return text_response(
                StatusCode::BAD_REQUEST,
                "Missing or expired authentication state\n",
            );
        };
        let locale = PagePreferences::from_headers(req.headers()).locale;
        let mut response = if bool::from(state.as_bytes().ct_eq(pending.state.as_bytes())) {
            self.sign_in_with_code(&code, &pending, ctx, locale).await
        } else {
            text_response(StatusCode::BAD_REQUEST, "Invalid OIDC state\n")
        };
        // The state is for one callback: every answer ends its cookie, also a refused one.
        let secure = secure_attr(ctx);
        let path = cookie_path(ctx);
        let clear_state =
            format!("{STATE_COOKIE_NAME}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax{secure}");
        if let Ok(val) = HeaderValue::from_str(&clear_state) {
            response.headers_mut().append(SET_COOKIE, val);
        }
        response
    }

    /// Exchanges the code of a callback with a valid state and starts the session. The client
    /// writes the state cookie itself, so the exchanges of an address have a limit: each one is a
    /// request of the server to the provider.
    async fn sign_in_with_code(
        &self,
        code: &str,
        pending: &PendingLogin,
        ctx: &AuthContext<'_>,
        locale: Locale,
    ) -> Response<Full<Bytes>> {
        let exchange = match self.sessions.reserve_exchange(ctx.client) {
            Ok(exchange) => exchange,
            Err(wait) => {
                let status = StatusCode::TOO_MANY_REQUESTS;
                let mut res = text_response(status, "Too many sign-in attempts\n");
                res.headers_mut()
                    .insert(RETRY_AFTER, retry_after_seconds(wait).into());
                return res;
            }
        };
        let user = match self
            .exchange_code_for_user(code, &pending.verifier, ctx)
            .await
        {
            Ok(user) => user,
            Err(err) => {
                error!(err = %err.message, "OIDC token exchange failed");
                // A provider that did not answer refused nothing, so the drop gives the
                // attempt back.
                if err.refused {
                    exchange.refused();
                }
                return text_response(StatusCode::BAD_GATEWAY, "OIDC authentication failed\n");
            }
        };
        exchange.succeed();
        if !is_email_allowed(&user, &self.config.allowed_emails) {
            return forbidden_page(&user, locale);
        }
        self.create_session_and_redirect(ctx, &user, &pending.target)
            .await
    }

    async fn handle_logout(
        &self,
        headers: &HeaderMap,
        ctx: &AuthContext<'_>,
    ) -> Response<Full<Bytes>> {
        if !verify_origin(headers, ctx) {
            return cross_origin_rejected();
        }
        // End only the session this authenticator started, so a logout on one route or provider
        // keeps the sessions of the others.
        let host = ctx.host.unwrap_or_default();
        let tokens: Vec<String> = cookie_values(headers, COOKIE_NAME)
            .map(str::to_string)
            .collect();
        for token in &tokens {
            if self
                .sessions
                .get_proxy_session(token, host, &self.binding)
                .await
                .is_some()
            {
                self.sessions.remove_proxy_session(token).await;
            }
        }
        let secure = secure_attr(ctx);
        let path = cookie_path(ctx);
        let cookie =
            format!("{COOKIE_NAME}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Lax{secure}");
        let target = if ctx.base_path.is_empty() {
            "/"
        } else {
            ctx.base_path
        };
        redirect_response(StatusCode::FOUND, target, Some(&cookie))
    }

    /// The address of the sign-in page of the provider. The PKCE challenge is also the `nonce`, so
    /// a provider without PKCE support binds the ID token to the same login (RFC 9700 section
    /// 2.1.1).
    fn build_authorization_url(
        &self,
        ctx: &AuthContext<'_>,
        state: &str,
        challenge: &str,
    ) -> String {
        let auth_endpoint = resolve_auth_endpoint(&self.config);
        let redirect_uri = callback_uri(ctx);
        let scopes = if self.config.scopes.is_empty() {
            default_oidc_scopes()
        } else {
            self.config.scopes.clone()
        };
        let scope_str = scopes.join(" ");

        let mut pairs = form_urlencoded::Serializer::new(String::new());
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", &self.config.client_id);
        pairs.append_pair("redirect_uri", &redirect_uri);
        pairs.append_pair("scope", &scope_str);
        pairs.append_pair("state", state);
        pairs.append_pair("nonce", challenge);
        pairs.append_pair("code_challenge", challenge);
        pairs.append_pair("code_challenge_method", "S256");
        let query = pairs.finish();

        if auth_endpoint.contains('?') {
            format!("{auth_endpoint}&{query}")
        } else {
            format!("{auth_endpoint}?{query}")
        }
    }

    async fn exchange_code_for_user(
        &self,
        code: &str,
        verifier: &str,
        ctx: &AuthContext<'_>,
    ) -> Result<String, ProviderError> {
        let token_endpoint = resolve_token_endpoint(&self.config);
        let redirect_uri = callback_uri(ctx);
        let form_body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("client_id", &self.config.client_id)
            .append_pair("client_secret", &self.config.client_secret)
            .append_pair("code_verifier", verifier)
            .finish();

        let req = Request::builder()
            .method(Method::POST)
            .uri(&token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(Full::new(Bytes::from(form_body)))
            .map_err(|e| e.to_string())?;

        let token_json = request_json(&self.client, req).await?;
        if let Some(id_token) = token_json.get("id_token").and_then(|v| v.as_str()) {
            let nonce = challenge_of(verifier);
            return Ok(self.verify_and_decode_id_token(id_token, &nonce).await?);
        }
        if let Some(access_token) = token_json.get("access_token").and_then(|v| v.as_str()) {
            return Ok(self.fetch_userinfo(access_token).await?);
        }
        if let Some(user) = extract_user_from_json(&token_json) {
            return Ok(user);
        }
        Err("No user identity found in OIDC token response"
            .to_string()
            .into())
    }

    async fn fetch_userinfo(&self, access_token: &str) -> Result<String, String> {
        let endpoint = resolve_userinfo_endpoint(&self.config);
        if endpoint.is_empty() {
            return Err("No userinfo endpoint available".to_string());
        }
        let req = Request::builder()
            .method(Method::GET)
            .uri(&endpoint)
            .header("authorization", format!("Bearer {access_token}"))
            .header("accept", "application/json")
            .body(Full::new(Bytes::new()))
            .map_err(|e| e.to_string())?;

        let userinfo_json = self.execute_request(req).await?;
        extract_user_from_json(&userinfo_json)
            .ok_or_else(|| "Failed to extract user from userinfo".to_string())
    }

    async fn execute_request(
        &self,
        req: Request<Full<Bytes>>,
    ) -> Result<serde_json::Value, String> {
        let json = request_json(&self.client, req).await;
        json.map_err(|err| err.message)
    }

    async fn create_session_and_redirect(
        &self,
        ctx: &AuthContext<'_>,
        user: &str,
        target: &str,
    ) -> Response<Full<Bytes>> {
        let host = ctx.host.unwrap_or("localhost");
        let (token, expiry) = match self
            .sessions
            .create_proxy_session(host, user, &self.binding)
            .await
        {
            Ok(session) => session,
            Err(err) => {
                error!(%err, "failed to create proxy session");
                return text_response(StatusCode::SERVICE_UNAVAILABLE, "Service Unavailable\n");
            }
        };
        let secure = secure_attr(ctx);
        let path = cookie_path(ctx);
        let session_cookie = format!(
            "{COOKIE_NAME}={token}; Path={path}; Max-Age={}; HttpOnly; SameSite=Lax{secure}",
            expiry.as_secs()
        );
        redirect_response(
            StatusCode::SEE_OTHER,
            safe_redirect(target),
            Some(&session_cookie),
        )
    }

    async fn fetch_jwks(&self) -> Result<serde_json::Value, String> {
        let endpoint = resolve_jwks_endpoint(&self.config);
        if endpoint.is_empty() {
            return Err("no JWKS endpoint configured".to_string());
        }
        let req = Request::builder()
            .method(Method::GET)
            .uri(&endpoint)
            .header("accept", "application/json")
            .body(Full::new(Bytes::new()))
            .map_err(|e| e.to_string())?;
        self.execute_request(req).await
    }

    async fn verify_jwt_signature(
        &self,
        alg: &str,
        kid: Option<&str>,
        message: &[u8],
        sig_bytes: &[u8],
    ) -> Result<(), String> {
        match alg {
            "none" => Err("algorithm 'none' is forbidden for ID tokens".to_string()),
            "HS256" => self.verify_hs256_signature(message, sig_bytes),
            "RS256" => self.verify_rs256_signature(kid, message, sig_bytes).await,
            other => Err(format!("unsupported ID token algorithm: {other}")),
        }
    }

    fn verify_hs256_signature(&self, message: &[u8], sig_bytes: &[u8]) -> Result<(), String> {
        if self.config.client_secret.is_empty() {
            return Err("client_secret required for HS256 verification".to_string());
        }
        if verify_hs256(message, sig_bytes, self.config.client_secret.as_bytes()) {
            Ok(())
        } else {
            Err("invalid HS256 signature".to_string())
        }
    }

    async fn verify_rs256_signature(
        &self,
        kid: Option<&str>,
        message: &[u8],
        sig_bytes: &[u8],
    ) -> Result<(), String> {
        let jwks = self.fetch_jwks().await?;
        let keys = jwks
            .get("keys")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "invalid JWKS keys array".to_string())?;
        let verified = keys.iter().any(|k| {
            if let Some(expected_kid) = kid
                && k.get("kid").and_then(|v| v.as_str()) != Some(expected_kid)
            {
                return false;
            }
            verify_rs256_jwk(message, sig_bytes, k)
        });
        if verified {
            Ok(())
        } else {
            Err("invalid RS256 signature".to_string())
        }
    }

    async fn verify_and_decode_id_token(&self, jwt: &str, nonce: &str) -> Result<String, String> {
        let (header_b64, payload_b64, sig_b64) = parse_jwt_parts(jwt)?;
        let header = parse_jwt_header(header_b64)?;
        let alg = header
            .get("alg")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing alg in header".to_string())?;
        let kid = header.get("kid").and_then(|v| v.as_str());

        let sig_bytes =
            b64_decode(sig_b64).ok_or_else(|| "invalid base64 signature".to_string())?;
        let message = format!("{header_b64}.{payload_b64}");

        self.verify_jwt_signature(alg, kid, message.as_bytes(), &sig_bytes)
            .await?;

        let payload = parse_jwt_payload(payload_b64)?;
        validate_nonce(&payload, nonce)?;
        validate_jwt_claims(&payload, &self.config)
    }
}

/// Why a request to the provider gave no result.
#[derive(Debug)]
struct ProviderError {
    message: String,
    /// The provider answered and refused the request (a 4xx status). False for a provider that
    /// did not answer or failed itself.
    refused: bool,
}

impl From<String> for ProviderError {
    fn from(message: String) -> Self {
        Self {
            message,
            refused: false,
        }
    }
}

/// Sends a request to the provider and returns its JSON answer. A request carries the client
/// secret, a token or the trust in the signing keys, so it leaves only for an address that
/// `is_safe_oidc_endpoint` allows; a proxy of an older release can still hold another one.
async fn request_json(
    client: &Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    req: Request<Full<Bytes>>,
) -> Result<serde_json::Value, ProviderError> {
    let uri = req.uri().clone();
    if !is_safe_oidc_endpoint(&uri.to_string()) {
        let host = uri.host().unwrap_or_default();
        let message = format!("Request to {host} refused: the provider address is not HTTPS");
        return Err(message.into());
    }
    let resp = tokio::time::timeout(TOKEN_REQUEST_TIMEOUT, client.request(req))
        .await
        .map_err(|_| format!("Request to {uri} timed out"))?
        .map_err(|e| format!("Request to {uri} failed: {e}"))?;

    let status = resp.status();
    let body = Limited::new(resp.into_body(), MAX_BODY_SIZE)
        .collect()
        .await
        .map_err(|e| format!("Failed to read response body: {e}"))?
        .to_bytes();

    if !status.is_success() {
        return Err(ProviderError {
            message: format!("Server returned error status {status}"),
            refused: status.is_client_error(),
        });
    }
    Ok(serde_json::from_slice(&body).map_err(|e| format!("Invalid JSON response: {e}"))?)
}

fn oidc_action(segments: &[String], method: &Method) -> Option<OidcAction> {
    if segments.len() < 3 || segments[0] != ENDPOINT_PREFIX[0] || segments[1] != ENDPOINT_PREFIX[1]
    {
        return None;
    }
    let target = if segments[2] == "oidc" && segments.len() >= 4 {
        segments[3].as_str()
    } else {
        segments[2].as_str()
    };
    match (target, method) {
        ("login", &Method::GET | &Method::HEAD) => Some(OidcAction::Login),
        ("login", _) => Some(OidcAction::MethodNotAllowed("GET, HEAD")),
        ("callback", &Method::GET | &Method::HEAD) => Some(OidcAction::Callback),
        ("callback", _) => Some(OidcAction::MethodNotAllowed("GET, HEAD")),
        ("logout", &Method::POST) => Some(OidcAction::Logout),
        ("logout", _) => Some(OidcAction::MethodNotAllowed("POST")),
        _ => None,
    }
}

fn resolve_auth_endpoint(config: &OidcAuth) -> String {
    if !config.authorization_url.is_empty() {
        return config.authorization_url.clone();
    }
    let issuer = config.issuer_url.trim_end_matches('/');
    if issuer.contains("accounts.google.com") {
        "https://accounts.google.com/o/oauth2/v2/auth".to_string()
    } else if issuer.contains("github.com") {
        "https://github.com/login/oauth/authorize".to_string()
    } else {
        format!("{issuer}/protocol/openid-connect/auth")
    }
}

fn resolve_token_endpoint(config: &OidcAuth) -> String {
    if !config.token_url.is_empty() {
        return config.token_url.clone();
    }
    let issuer = config.issuer_url.trim_end_matches('/');
    if issuer.contains("accounts.google.com") {
        "https://oauth2.googleapis.com/token".to_string()
    } else if issuer.contains("github.com") {
        "https://github.com/login/oauth/access_token".to_string()
    } else {
        format!("{issuer}/protocol/openid-connect/token")
    }
}

fn resolve_userinfo_endpoint(config: &OidcAuth) -> String {
    if !config.userinfo_url.is_empty() {
        return config.userinfo_url.clone();
    }
    let issuer = config.issuer_url.trim_end_matches('/');
    if issuer.contains("accounts.google.com") {
        "https://openidconnect.googleapis.com/v1/userinfo".to_string()
    } else if issuer.contains("github.com") {
        "https://api.github.com/user".to_string()
    } else if !issuer.is_empty() {
        format!("{issuer}/protocol/openid-connect/userinfo")
    } else {
        String::new()
    }
}

/// The host and the port of the callback address. A host that the proxy does not serve is replaced,
/// and the port that came with it is dropped.
fn resolve_callback_host(ctx: &AuthContext<'_>) -> (String, Option<u16>) {
    let raw_host = ctx.host.unwrap_or("localhost");
    if is_host_allowed(raw_host, ctx.vhosts) {
        return (raw_host.to_string(), ctx.port);
    }
    let host = match ctx.vhosts.first() {
        Some(VirtualHost::SubjectName(SubjectName::WildcardDnsName(name))) => name.to_string(),
        // The host of a URL holds an IPv6 address in brackets (RFC 3986 section 3.2.2).
        Some(VirtualHost::SubjectName(SubjectName::IPAddress(ip))) if ip.is_ipv6() => {
            format!("[{ip}]")
        }
        Some(vhost) => vhost.to_string(),
        None => "localhost".to_string(),
    };
    (host, None)
}

fn is_host_allowed(host: &str, vhosts: &[VirtualHost]) -> bool {
    let host_only = crate::proxy::http::host_name(host);
    if vhosts.is_empty() {
        return is_loopback_host(host_only);
    }
    if vhosts.iter().any(|v| v.test(host_only) || v.test(host)) {
        return true;
    }
    let vhost_has_loopback = vhosts.iter().any(|v| match v {
        VirtualHost::SubjectName(SubjectName::DnsName(n)) => is_loopback_host(n),
        VirtualHost::SubjectName(SubjectName::IPAddress(ip)) => ip.is_loopback(),
        _ => false,
    });
    vhost_has_loopback && is_loopback_host(host_only)
}

fn callback_uri(ctx: &AuthContext<'_>) -> String {
    let (host, port) = resolve_callback_host(ctx);
    format!(
        "{}{}/{}/{}/oidc/callback",
        origin(ctx.scheme(), &host, port),
        ctx.base_path,
        ENDPOINT_PREFIX[0],
        ENDPOINT_PREFIX[1]
    )
}

fn cookie_path<'a>(ctx: &'a AuthContext<'_>) -> std::borrow::Cow<'a, str> {
    super::super::cookie::path_attribute(ctx.base_path)
}

fn new_random_string(len: usize) -> String {
    Alphanumeric.sample_string(&mut rand::rng(), len)
}

fn secure_attr(ctx: &AuthContext<'_>) -> &'static str {
    if ctx.proto == "http" { "" } else { "; Secure" }
}

/// The binding of an OIDC session: the proxy and a fingerprint of the provider identity, so a
/// token this authenticator minted is refused by another proxy, another route of the same proxy
/// with a different config, and the panel `Session` authenticator. `allowed_emails` is left out of
/// the fingerprint because `authorize` re-checks the allowlist on every request, so a list change
/// must not sign everyone out.
fn oidc_binding(proxy: ShortId, config: &OidcAuth) -> String {
    let identity = format!(
        "{}\n{}\n{}\n{}\n{}",
        config.issuer_url,
        config.authorization_url,
        config.token_url,
        config.userinfo_url,
        config.client_id,
    );
    let fingerprint = hex::encode(Sha256::digest(identity.as_bytes()));
    format!("oidc:{proxy}:{fingerprint}")
}

pub(crate) fn remove_oidc_cookie(headers: &mut HeaderMap) {
    remove_cookie(headers, COOKIE_NAME);
    remove_cookie(headers, STATE_COOKIE_NAME);
}

fn inject_user_headers(headers: &mut HeaderMap, user: &str) {
    if let Ok(val) = HeaderValue::from_str(user) {
        headers.insert(HeaderName::from_static("x-forwarded-user"), val.clone());
        headers.insert(HeaderName::from_static("x-forwarded-email"), val);
    }
}

fn parse_callback_params(query: &str) -> Option<(String, String)> {
    let mut code = None;
    let mut state = None;
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        if k == "code" {
            code = Some(v.into_owned());
        } else if k == "state" {
            state = Some(v.into_owned());
        }
    }
    Some((code?, state?))
}

/// A login that waits for the callback of the provider, from the state cookie of its browser.
struct PendingLogin {
    state: String,
    /// The PKCE verifier. Only this browser knows it, so the code of another login is refused.
    verifier: String,
    target: String,
}

fn read_state_cookie(headers: &HeaderMap) -> Option<PendingLogin> {
    let val = cookie_values(headers, STATE_COOKIE_NAME).next()?;
    let (state, rest) = val.split_once(':')?;
    let (verifier, target) = rest.split_once(':')?;
    // The encoded target holds no `=` and no `&`, so it parses as one name. The cookie is client
    // input, so the decoded target passes the redirect check again.
    let (target, _) = form_urlencoded::parse(target.as_bytes()).next()?;
    Some(PendingLogin {
        state: state.to_string(),
        verifier: verifier.to_string(),
        target: safe_redirect(&target).to_string(),
    })
}

/// The S256 challenge of a PKCE verifier (RFC 7636 section 4.2).
fn challenge_of(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn resolve_jwks_endpoint(config: &OidcAuth) -> String {
    let issuer = config.issuer_url.trim_end_matches('/');
    if issuer.contains("accounts.google.com") {
        "https://www.googleapis.com/oauth2/v3/certs".to_string()
    } else if !issuer.is_empty() {
        format!("{issuer}/.well-known/jwks.json")
    } else {
        String::new()
    }
}

fn b64_decode(input: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(input))
        .ok()
}

fn parse_jwt_parts(jwt: &str) -> Result<(&str, &str, &str), String> {
    let mut parts = jwt.split('.');
    let header = parts.next().ok_or("missing header")?;
    let payload = parts.next().ok_or("missing payload")?;
    let signature = parts.next().ok_or("missing signature")?;
    if parts.next().is_some() {
        return Err("too many JWT segments".to_string());
    }
    Ok((header, payload, signature))
}

fn parse_jwt_header(header_b64: &str) -> Result<serde_json::Value, String> {
    let bytes = b64_decode(header_b64).ok_or("invalid base64 header")?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid header json: {e}"))
}

fn parse_jwt_payload(payload_b64: &str) -> Result<serde_json::Value, String> {
    let bytes = b64_decode(payload_b64).ok_or("invalid base64 payload")?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid payload json: {e}"))
}

fn validate_jwt_claims(payload: &serde_json::Value, config: &OidcAuth) -> Result<String, String> {
    validate_exp(payload)?;
    validate_iss(payload, config)?;
    validate_aud(payload, config)?;
    extract_user_from_json(payload).ok_or_else(|| "no user identity in ID token".to_string())
}

/// The token must carry the `nonce` of the login that asked for it (OpenID Connect Core 1.0
/// section 3.1.3.7).
fn validate_nonce(payload: &serde_json::Value, expected: &str) -> Result<(), String> {
    match payload.get("nonce").and_then(|v| v.as_str()) {
        Some(nonce) if bool::from(nonce.as_bytes().ct_eq(expected.as_bytes())) => Ok(()),
        _ => Err("the nonce of the ID token does not match the login".to_string()),
    }
}

/// OpenID Connect Core requires the `exp` claim. RFC 7519 defines it as a JSON number that can
/// have a fraction, so a token with any other type of value is refused like one without it.
fn validate_exp(payload: &serde_json::Value) -> Result<(), String> {
    const CLOCK_SKEW_SECS: f64 = 60.0;
    let Some(exp) = payload.get("exp").and_then(|v| v.as_f64()) else {
        return Err("missing or invalid exp claim in ID token".to_string());
    };
    if exp + CLOCK_SKEW_SECS < crate::clock::unix_secs() as f64 {
        return Err("ID token has expired".to_string());
    }
    Ok(())
}

fn validate_iss(payload: &serde_json::Value, config: &OidcAuth) -> Result<(), String> {
    if config.issuer_url.is_empty() {
        return Ok(());
    }
    let Some(iss) = payload.get("iss").and_then(|v| v.as_str()) else {
        return Err("missing iss claim in ID token".to_string());
    };
    if iss.trim_end_matches('/') != config.issuer_url.trim_end_matches('/') {
        return Err(format!(
            "ID token issuer mismatch: expected {}, got {iss}",
            config.issuer_url
        ));
    }
    Ok(())
}

fn validate_aud(payload: &serde_json::Value, config: &OidcAuth) -> Result<(), String> {
    if config.client_id.is_empty() {
        return Ok(());
    }
    let Some(aud) = payload.get("aud") else {
        return Err("missing aud claim in ID token".to_string());
    };
    let matches = match aud {
        serde_json::Value::String(s) => s == &config.client_id,
        serde_json::Value::Array(arr) => arr.iter().any(|v| v.as_str() == Some(&config.client_id)),
        _ => false,
    };
    if !matches {
        return Err(format!(
            "ID token audience mismatch: expected {}",
            config.client_id
        ));
    }
    Ok(())
}

fn verify_hs256(message: &[u8], sig_bytes: &[u8], secret: &[u8]) -> bool {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(message);
    mac.verify_slice(sig_bytes).is_ok()
}

fn verify_rs256_jwk(message: &[u8], sig_bytes: &[u8], jwk: &serde_json::Value) -> bool {
    let Some(n_b64) = jwk.get("n").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(e_b64) = jwk.get("e").and_then(|v| v.as_str()) else {
        return false;
    };
    let Some(n) = b64_decode(n_b64) else {
        return false;
    };
    let Some(e) = b64_decode(e_b64) else {
        return false;
    };
    let der = rsa_pkcs1_der_from_jwk_n_e(&n, &e);
    let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &der);
    verifier.verify(message, sig_bytes).is_ok()
}

fn encode_asn1_int(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0x02);
    let pad = usize::from(!bytes.is_empty() && (bytes[0] & 0x80) != 0);
    let len = bytes.len() + pad;
    if len < 128 {
        out.push(len as u8);
    } else if len < 256 {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    }
    if pad == 1 {
        out.push(0x00);
    }
    out.extend_from_slice(bytes);
    out
}

fn rsa_pkcs1_der_from_jwk_n_e(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut seq = Vec::new();
    seq.extend_from_slice(&encode_asn1_int(n));
    seq.extend_from_slice(&encode_asn1_int(e));
    let mut der = Vec::new();
    der.push(0x30);
    let len = seq.len();
    if len < 128 {
        der.push(len as u8);
    } else if len < 256 {
        der.push(0x81);
        der.push(len as u8);
    } else {
        der.push(0x82);
        der.push((len >> 8) as u8);
        der.push((len & 0xff) as u8);
    }
    der.extend_from_slice(&seq);
    der
}

fn extract_user_from_json(json: &serde_json::Value) -> Option<String> {
    if let Some(email) = json.get("email").and_then(|v| v.as_str())
        && !email.is_empty()
    {
        return Some(email.to_string());
    }
    if let Some(username) = json.get("preferred_username").and_then(|v| v.as_str())
        && !username.is_empty()
    {
        return Some(username.to_string());
    }
    if let Some(login) = json.get("login").and_then(|v| v.as_str())
        && !login.is_empty()
    {
        return Some(login.to_string());
    }
    if let Some(sub) = json.get("sub").and_then(|v| v.as_str())
        && !sub.is_empty()
    {
        return Some(sub.to_string());
    }
    None
}

fn query_redirect<B>(req: &Request<B>) -> String {
    let query = req.uri().query().unwrap_or_default();
    form_urlencoded::parse(query.as_bytes())
        .find(|(name, _)| name == "redirect")
        .map_or_else(|| "/".to_string(), |(_, v)| safe_redirect(&v).to_string())
}

fn sign_in_required<B>(req: &Request<B>, ctx: &AuthContext<'_>) -> Response<Full<Bytes>> {
    if ![Method::GET, Method::HEAD].contains(req.method()) {
        let mut res = text_response(StatusCode::UNAUTHORIZED, "Unauthorized\n");
        res.headers_mut().insert(WWW_AUTHENTICATE, COOKIE_CHALLENGE);
        return res;
    }
    let target = req.uri().path_and_query().map_or("/", |t| t.as_str());
    let redirect: String = form_urlencoded::byte_serialize(target.as_bytes()).collect();
    let location = format!(
        "{}/{}/{}/oidc/login?redirect={redirect}",
        ctx.base_path, ENDPOINT_PREFIX[0], ENDPOINT_PREFIX[1]
    );
    redirect_response(StatusCode::FOUND, &location, None)
}

/// The page of an account that signed in but is not on the list of the route, in the language
/// of the visitor.
fn forbidden_page(user: &str, locale: Locale) -> Response<Full<Bytes>> {
    use r3v3rs3_api::error_page_theme::escape_html;
    let title = escape_html(locale.t("error_page.oidc_denied_title"));
    let account = format!("<strong>{}</strong>", escape_html(user));
    let text = escape_html(locale.t("error_page.oidc_denied_body")).replace("{account}", &account);
    let sign_out = escape_html(locale.t("error_page.oidc_sign_out"));
    let body = format!(
        "<!DOCTYPE html><html lang=\"{}\"><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0;background:#09090b;color:#f4f4f5;}}\
         .card{{background:#18181b;padding:2rem;border-radius:0.5rem;max-width:28rem;text-align:center;box-shadow:0 10px 15px -3px rgba(0,0,0,0.5);}}\
         h1{{font-size:1.5rem;margin-bottom:0.75rem;color:#ef4444;}}p{{color:#a1a1aa;margin-bottom:1.5rem;}}\
         button{{display:inline-block;padding:0.5rem 1rem;background:#27272a;color:#f4f4f5;border:none;border-radius:0.375rem;cursor:pointer;}}\
         </style></head><body><div class=\"card\"><h1>{title}</h1>\
         <p>{text}</p>\
         <form method=\"POST\" action=\"/{}/{}/oidc/logout\"><button type=\"submit\">{sign_out}</button></form></div></body></html>",
        locale.code(),
        ENDPOINT_PREFIX[0],
        ENDPOINT_PREFIX[1]
    );
    let mut res = Response::new(Full::new(Bytes::from(body)));
    *res.status_mut() = StatusCode::FORBIDDEN;
    let headers = res.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    res
}

fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    let mut res = text_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed\n");
    res.headers_mut()
        .insert(ALLOW, HeaderValue::from_static(allow));
    res
}

pub(super) fn text_response(status: StatusCode, text: &str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::from(text.to_string())));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

fn redirect_response(
    status: StatusCode,
    location: &str,
    cookie: Option<&str>,
) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::new()));
    *res.status_mut() = status;
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, must-revalidate, private"),
    );
    res.headers_mut()
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    if let Ok(val) = HeaderValue::from_str(location) {
        res.headers_mut().insert(LOCATION, val);
    }
    if let Some(c) = cookie
        && let Ok(val) = HeaderValue::from_str(c)
    {
        res.headers_mut().insert(SET_COOKIE, val);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_jwt(
        header: &serde_json::Value,
        payload: &serde_json::Value,
        secret: &str,
    ) -> String {
        let b64 = &base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let h = b64.encode(header.to_string());
        let p = b64.encode(payload.to_string());
        let message = format!("{h}.{p}");
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(message.as_bytes());
        let sig = b64.encode(mac.finalize().into_bytes());
        format!("{message}.{sig}")
    }

    /// The attack: a proxy that an older release stored names a token endpoint over plain HTTP,
    /// so the client secret would cross the network in plain text.
    /// Source: RFC 6749 section 3.2, the token endpoint requires TLS.
    #[tokio::test]
    async fn no_request_leaves_for_a_provider_over_plain_http() {
        use tokio_rustls::rustls::RootCertStore;
        let tls = ClientConfig::builder()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let client =
            Client::builder(TokioExecutor::new()).build(HttpsConnector::new(Arc::new(tls)));
        // RFC 5737 reserves the address, so a request that is sent gets no answer.
        let request = Request::builder()
            .method(Method::POST)
            .uri("http://192.0.2.1/token")
            .body(Full::new(Bytes::from("client_secret=secret")))
            .unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(2), request_json(&client, request));
        let error = answer.await.expect("the request was sent").unwrap_err();
        assert!(error.message.contains("not HTTPS"), "{error:?}");
    }

    #[test]
    fn validate_jwt_claims_checks_exp_iss_and_aud() {
        let config = OidcAuth {
            issuer_url: "https://auth.example.com".to_string(),
            client_id: "my-app".to_string(),
            ..Default::default()
        };

        let valid = serde_json::json!({
            "sub": "user1",
            "iss": "https://auth.example.com",
            "aud": "my-app",
            "exp": (crate::clock::unix_ms() / 1000) + 3600
        });
        assert_eq!(validate_jwt_claims(&valid, &config).unwrap(), "user1");

        let expired = serde_json::json!({
            "sub": "user1",
            "iss": "https://auth.example.com",
            "aud": "my-app",
            "exp": (crate::clock::unix_ms() / 1000) - 100
        });
        assert!(validate_jwt_claims(&expired, &config).is_err());

        let wrong_iss = serde_json::json!({
            "sub": "user1",
            "iss": "https://evil.com",
            "aud": "my-app",
            "exp": (crate::clock::unix_ms() / 1000) + 3600
        });
        assert!(validate_jwt_claims(&wrong_iss, &config).is_err());

        let wrong_aud = serde_json::json!({
            "sub": "user1",
            "iss": "https://auth.example.com",
            "aud": "other-app",
            "exp": (crate::clock::unix_ms() / 1000) + 3600
        });
        assert!(validate_jwt_claims(&wrong_aud, &config).is_err());
    }

    /// OpenID Connect Core 1.0, section 2: `exp` is REQUIRED, and the token must not be accepted
    /// on or after that time. RFC 7519 section 2: its value is a JSON number, which can have a
    /// fraction. A token without a readable expiry would open a session forever.
    #[test]
    fn an_id_token_needs_a_numeric_expiry() {
        let config = OidcAuth::default();
        let accepts = |exp: serde_json::Value| {
            let claims = serde_json::json!({ "sub": "user1", "exp": exp });
            validate_jwt_claims(&claims, &config).is_ok()
        };
        let now = crate::clock::unix_secs();
        assert!(validate_jwt_claims(&serde_json::json!({ "sub": "user1" }), &config).is_err());
        for exp in [
            serde_json::json!(null),
            serde_json::json!("9999999999"),
            serde_json::json!(true),
            serde_json::json!([9_999_999_999u64]),
            serde_json::json!(now as f64 - 100.5),
            serde_json::json!(i64::MIN),
        ] {
            assert!(!accepts(exp.clone()), "accepted the expiry {exp}");
        }
        assert!(accepts(serde_json::json!(now as f64 + 100.5)));
        // The largest integer must not overflow when the clock skew is added.
        assert!(accepts(serde_json::json!(i64::MAX)));
    }

    #[test]
    fn hs256_signature_verification_succeeds_for_valid_key() {
        let header = serde_json::json!({ "alg": "HS256", "typ": "JWT" });
        let payload = serde_json::json!({ "sub": "alice" });
        let jwt = build_test_jwt(&header, &payload, "secret-key");
        let (h, p, s) = parse_jwt_parts(&jwt).unwrap();
        let message = format!("{h}.{p}");
        let sig = b64_decode(s).unwrap();
        assert!(verify_hs256(message.as_bytes(), &sig, b"secret-key"));
        assert!(!verify_hs256(message.as_bytes(), &sig, b"wrong-secret"));
    }

    #[tokio::test]
    async fn forbidden_page_escapes_user_input() {
        use http_body_util::BodyExt;
        let xss_user = "<script>alert(1)</script>";
        let res = forbidden_page(xss_user, Locale::En);
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            res.headers()
                .get(hyper::header::CONTENT_SECURITY_POLICY)
                .unwrap(),
            "frame-ancestors 'none'"
        );
        assert_eq!(res.headers().get("x-frame-options").unwrap(), "DENY");
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("<script>"));
        assert!(text.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    }

    /// The sign-in page of a route shows in the language of the visitor (the `r3v3rs3_lang`
    /// cookie), so the page that refuses the account must too: no English text for a Turkish
    /// visitor, and the `lang` attribute names the language for a screen reader.
    #[tokio::test]
    async fn the_forbidden_page_is_in_the_language_of_the_visitor() {
        use http_body_util::BodyExt;
        let res = forbidden_page("bob@example.com", Locale::Tr);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("<html lang=\"tr\">"), "{text}");
        for english in ["Access Denied", "is not authorized", "Sign out"] {
            assert!(!text.contains(english), "{english}");
        }
        assert!(text.contains("<strong>bob@example.com</strong>"), "{text}");
        for key in ["error_page.oidc_denied_title", "error_page.oidc_sign_out"] {
            assert!(text.contains(Locale::Tr.t(key)), "{key}");
        }
    }

    /// OIDC Core 3.1.2.1 compares `redirect_uri` as a string, so the default port of the scheme
    /// stays out (RFC 3986 6.2.3). A forged `Host` must not send the code to another site or port.
    /// The attack: the client writes the state cookie itself, with a target on another site.
    /// Source: OWASP unvalidated redirects, the target of a sign-in is a path of the same host.
    #[test]
    fn a_forged_state_cookie_cannot_redirect_to_another_site() {
        let target_of = |cookie: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(hyper::header::COOKIE, HeaderValue::from_static(cookie));
            read_state_cookie(&headers).map(|login| login.target)
        };
        let forged = target_of("r3v3rs3_oidc_state=s:v:%2F%2Fevil.example%2F");
        assert_eq!(forged.as_deref(), Some("/"));
        let absolute = target_of("r3v3rs3_oidc_state=s:v:https%3A%2F%2Fevil.example");
        assert_eq!(absolute.as_deref(), Some("/"));
        let own = target_of("r3v3rs3_oidc_state=s:v:%2Fa%3Bb%3Fx%3D1");
        assert_eq!(own.as_deref(), Some("/a;b?x=1"));
    }

    /// RFC 3986 section 3.2.2: an IPv6 host is in brackets. The provider sends the code to the
    /// address of the request, and a forged `Host` gets the address of the proxy.
    #[test]
    fn the_callback_of_an_ipv6_site_keeps_its_address() -> anyhow::Result<()> {
        let vhosts: [VirtualHost; 1] = ["2001:db8::1".parse()?];
        let callback = |host, vhosts| -> anyhow::Result<String> {
            Ok(callback_uri(&AuthContext {
                client: "127.0.0.1".parse()?,
                peer: "127.0.0.1".parse()?,
                host: Some(host),
                port: Some(8443),
                proto: "https",
                base_path: "",
                path_segments: &[],
                preferences: Default::default(),
                vhosts,
            }))
        };
        let path = "/.r3v3rs3/auth/oidc/callback";
        assert_eq!(
            callback("[2001:db8::1]", &vhosts)?,
            format!("https://[2001:db8::1]:8443{path}")
        );
        assert_eq!(callback("[::1]", &[])?, format!("https://[::1]:8443{path}"));
        assert_eq!(
            callback("[2001:db8::2]", &vhosts)?,
            format!("https://[2001:db8::1]{path}")
        );
        let vhosts: [VirtualHost; 1] = ["app.example.com".parse()?];
        assert_eq!(
            callback("[app.example.com]", &vhosts)?,
            format!("https://app.example.com{path}")
        );
        Ok(())
    }

    #[test]
    fn callback_uri_rejects_untrusted_host_header() {
        use std::str::FromStr;
        let vhosts = vec![VirtualHost::from_str("app.example.com").unwrap()];

        // 1. Legitimate request matching configured vhost
        let valid_ctx = AuthContext {
            client: "127.0.0.1".parse().unwrap(),
            peer: "127.0.0.1".parse().unwrap(),
            host: Some("app.example.com"),
            port: Some(443),
            proto: "https",
            base_path: "",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &vhosts,
        };
        assert_eq!(
            callback_uri(&valid_ctx),
            "https://app.example.com/.r3v3rs3/auth/oidc/callback"
        );

        // 2. Poisoned request with untrusted Host header falls back to configured vhost
        let poisoned_ctx = AuthContext {
            client: "127.0.0.1".parse().unwrap(),
            peer: "127.0.0.1".parse().unwrap(),
            host: Some("attacker.com"),
            port: Some(8443),
            proto: "https",
            base_path: "",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &vhosts,
        };
        assert_eq!(
            callback_uri(&poisoned_ctx),
            "https://app.example.com/.r3v3rs3/auth/oidc/callback"
        );

        // 3. No vhosts configured: accepts loopback host
        let loopback_ctx = AuthContext {
            client: "127.0.0.1".parse().unwrap(),
            peer: "127.0.0.1".parse().unwrap(),
            host: Some("127.0.0.1"),
            port: Some(8080),
            proto: "http",
            base_path: "/sub",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &[],
        };
        assert_eq!(
            callback_uri(&loopback_ctx),
            "http://127.0.0.1:8080/sub/.r3v3rs3/auth/oidc/callback"
        );

        // 4. No vhosts configured: rejects untrusted host and falls back to localhost
        let no_vhosts_poisoned = AuthContext {
            client: "127.0.0.1".parse().unwrap(),
            peer: "127.0.0.1".parse().unwrap(),
            host: Some("evil.com"),
            port: Some(8443),
            proto: "https",
            base_path: "",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &[],
        };
        assert_eq!(
            callback_uri(&no_vhosts_poisoned),
            "https://localhost/.r3v3rs3/auth/oidc/callback"
        );
    }

    #[test]
    fn oidc_action_enforces_correct_methods() {
        let seg_logout = vec![
            ".r3v3rs3".into(),
            "auth".into(),
            "oidc".into(),
            "logout".into(),
        ];
        assert_eq!(
            oidc_action(&seg_logout, &Method::POST),
            Some(OidcAction::Logout)
        );
        assert_eq!(
            oidc_action(&seg_logout, &Method::GET),
            Some(OidcAction::MethodNotAllowed("POST"))
        );

        let seg_login = vec![
            ".r3v3rs3".into(),
            "auth".into(),
            "oidc".into(),
            "login".into(),
        ];
        assert_eq!(
            oidc_action(&seg_login, &Method::GET),
            Some(OidcAction::Login)
        );
        assert_eq!(
            oidc_action(&seg_login, &Method::POST),
            Some(OidcAction::MethodNotAllowed("GET, HEAD"))
        );
    }

    #[test]
    fn verify_origin_enforces_same_origin_and_rejects_cross_site() {
        let ctx = AuthContext {
            client: "127.0.0.1".parse().unwrap(),
            peer: "127.0.0.1".parse().unwrap(),
            host: Some("example.com"),
            port: Some(443),
            proto: "https",
            base_path: "",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &[],
        };

        // Sec-Fetch-Site cross-site -> rejected
        let mut headers = HeaderMap::new();
        headers.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(!verify_origin(&headers, &ctx));

        // Sec-Fetch-Site same-origin -> allowed
        let mut headers = HeaderMap::new();
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(verify_origin(&headers, &ctx));

        // Origin host mismatch -> rejected
        let mut headers = HeaderMap::new();
        headers.insert(hyper::header::ORIGIN, "https://evil.com".parse().unwrap());
        assert!(!verify_origin(&headers, &ctx));

        // Origin host and port match -> allowed
        let mut headers = HeaderMap::new();
        headers.insert(
            hyper::header::ORIGIN,
            "https://example.com".parse().unwrap(),
        );
        assert!(verify_origin(&headers, &ctx));
    }

    /// The scheme is a part of the origin (RFC 6454 4). Anyone on the network path can write the
    /// `http` page of a site, so that page must not end a session of the `https` site. A site
    /// behind a proxy that ends TLS gets plain HTTP requests from its own `https` pages.
    #[test]
    fn an_https_site_refuses_the_origin_of_its_http_page() -> anyhow::Result<()> {
        for (proto, port, origin, allowed) in [
            ("https", None, "http://example.com", false),
            ("https", Some(8443), "http://example.com:8443", false),
            ("h3", None, "http://example.com", false),
            ("https", None, "https://example.com", true),
            ("h3", None, "https://example.com", true),
            ("http", None, "http://example.com", true),
            ("http", None, "https://example.com", true),
        ] {
            let ctx = AuthContext {
                client: "127.0.0.1".parse()?,
                peer: "127.0.0.1".parse()?,
                host: Some("example.com"),
                port,
                proto,
                base_path: "",
                path_segments: &[],
                preferences: Default::default(),
                vhosts: &[],
            };
            let headers = HeaderMap::from_iter([(hyper::header::ORIGIN, origin.parse()?)]);
            assert_eq!(verify_origin(&headers, &ctx), allowed, "{proto} {origin}");
        }
        Ok(())
    }

    /// Source: RFC 3986 3.2.2 (an IPv6 host is in brackets, its colons are not the port) and
    /// RFC 6454 4 (the origin is the scheme, the host and the port).
    #[test]
    fn an_origin_with_an_ipv6_host_matches_its_own_port() -> anyhow::Result<()> {
        let ctx = AuthContext {
            client: "127.0.0.1".parse()?,
            peer: "127.0.0.1".parse()?,
            host: Some("[2001:db8::1]"),
            port: Some(8443),
            proto: "https",
            base_path: "",
            path_segments: &[],
            preferences: Default::default(),
            vhosts: &[],
        };
        for (origin, allowed) in [
            ("https://[2001:db8::1]:8443", true),
            ("https://[2001:db8::1]:9443", false),
            ("https://[2001:db8::2]:8443", false),
        ] {
            let headers = HeaderMap::from_iter([(hyper::header::ORIGIN, origin.parse()?)]);
            assert_eq!(verify_origin(&headers, &ctx), allowed, "{origin}");
        }
        Ok(())
    }

    #[test]
    fn oidc_state_constant_time_comparison() {
        let state = "abcdef123456";
        let expected = "abcdef123456";
        let wrong = "abcdef123457";
        assert!(bool::from(state.as_bytes().ct_eq(expected.as_bytes())));
        assert!(!bool::from(state.as_bytes().ct_eq(wrong.as_bytes())));
    }
}
