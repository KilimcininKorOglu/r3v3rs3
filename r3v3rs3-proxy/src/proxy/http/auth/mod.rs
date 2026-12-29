use super::error::ProxyError;
use super::page::PagePreferences;
use crate::origin::matches_origin_host;
use bytes::Bytes;
use http_body_util::Full;
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::Body,
    header::{HOST, HeaderValue, ORIGIN, REFERER, UPGRADE},
};
use once_cell::sync::Lazy;
use r3v3rs3_api::{id::ShortId, policy::AuthPolicy, vhost::VirtualHost};
use std::{
    error::Error, fmt, net::IpAddr, ops::ControlFlow, path::Path, sync::Arc, time::Duration,
};
use tokio::sync::Semaphore;
use tokio_rustls::rustls::ClientConfig;

mod basic;
mod bearer;
pub mod forward;
mod oidc;
mod session;

pub(crate) static PASSWORD_HASH_SEMAPHORE: Lazy<Semaphore> = Lazy::new(|| {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    Semaphore::new(cpus.clamp(2, 4))
});

pub(crate) const HASH_PERMIT_TIMEOUT: Duration = Duration::from_secs(5);

use basic::BasicAuthenticator;
use bearer::BearerAuthenticator;
use forward::ForwardAuthenticator;
use oidc::OidcAuthenticator;
use session::SessionAuthenticator;
pub use session::SessionService;

/// The `WWW-Authenticate` challenge of a sign-in with a form and a cookie. Every 401 answer needs a
/// challenge (RFC 9110 section 11.6.1), but no registered scheme names this sign-in. `Basic` would
/// open the password dialog of the browser.
const COOKIE_CHALLENGE: HeaderValue = HeaderValue::from_static("Cookie realm=\"r3v3rs3\"");

/// Strips internal proxy authentication cookies so upstream servers never receive them.
pub(crate) fn remove_auth_cookies(headers: &mut HeaderMap) {
    oidc::remove_oidc_cookie(headers);
    session::remove_session_cookie(headers);
}

/// Strips the session cookie of the panel, which only the panel itself may receive: an app that
/// shares the host name of the panel could use it on the admin API.
pub(crate) fn remove_panel_cookie(headers: &mut HeaderMap) {
    super::cookie::remove_cookie(headers, crate::sessions::ADMIN_SESSION_COOKIE);
}

/// Authenticates the requests of a route.
#[derive(Debug)]
pub enum Authenticator {
    Basic(Box<BasicAuthenticator>),
    Bearer(BearerAuthenticator),
    Forward(Box<ForwardAuthenticator>),
    Session(SessionAuthenticator),
    Oidc(Box<OidcAuthenticator>),
}

/// Details of the client request that are not in the request itself.
pub struct AuthContext<'a> {
    pub client: IpAddr,
    pub peer: IpAddr,
    /// Host of the request without its port.
    pub host: Option<&'a str>,
    /// Port that the client sent with the host. It is not the port of the listener, which differs
    /// behind a port forwarding.
    pub port: Option<u16>,
    pub proto: &'static str,
    /// Path of the matched route without a trailing slash, e.g. `/admin`. Empty for `/`.
    pub base_path: &'a str,
    /// Segments of the request path below the route path.
    pub path_segments: &'a [String],
    /// Language and theme of the pages that the authenticator renders.
    pub preferences: PagePreferences,
    /// Configured virtual hosts of the matched route.
    pub vhosts: &'a [VirtualHost],
}

impl AuthContext<'_> {
    /// Scheme of the site address.
    fn scheme(&self) -> &'static str {
        super::request_scheme(self.proto)
    }
}

/// Why a request did not pass authentication.
pub enum AuthRejection {
    /// r3v3rs3 renders the error response.
    Error(ProxyError),
    /// A response for the client, like the forward auth response or a sign-in redirect. Boxed,
    /// because a response is much larger than an error.
    Response(Box<Response<Full<Bytes>>>),
}

impl From<ProxyError> for AuthRejection {
    fn from(err: ProxyError) -> Self {
        Self::Error(err)
    }
}

impl fmt::Display for AuthRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error(err) => err.fmt(f),
            Self::Response(res) => write!(f, "authentication denied with status {}", res.status()),
        }
    }
}

impl Authenticator {
    /// Returns `None` when the policy does not require authentication. The session policy signs in
    /// only the accounts that see `proxy`.
    pub fn new(
        policy: AuthPolicy,
        tls_client_config: &Arc<ClientConfig>,
        sessions: &Arc<SessionService>,
        proxy: ShortId,
        config_dir: &Path,
    ) -> Option<Arc<Self>> {
        let authenticator = match policy {
            AuthPolicy::None => return None,
            AuthPolicy::Basic(basic) => {
                Self::Basic(Box::new(BasicAuthenticator::new(basic, config_dir)))
            }
            AuthPolicy::Bearer(bearer) => Self::Bearer(BearerAuthenticator::new(bearer)),
            AuthPolicy::Forward(forward) => Self::Forward(Box::new(ForwardAuthenticator::new(
                *forward,
                tls_client_config.clone(),
            ))),
            AuthPolicy::Session => {
                Self::Session(SessionAuthenticator::new(sessions.clone(), proxy))
            }
            AuthPolicy::Oidc(oidc) => Self::Oidc(Box::new(OidcAuthenticator::new(
                *oidc,
                tls_client_config.clone(),
                sessions.clone(),
                proxy,
            ))),
        };
        Some(Arc::new(authenticator))
    }

    /// Answers the requests that the authenticator serves itself, like the sign-in page. Other
    /// requests continue to [`Self::authorize`].
    pub async fn serve<B>(
        &self,
        req: Request<B>,
        ctx: &AuthContext<'_>,
    ) -> ControlFlow<Response<Full<Bytes>>, Request<B>>
    where
        B: Body<Data = Bytes>,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        match self {
            Self::Session(session) => session.serve(req, ctx).await,
            Self::Oidc(oidc) => oidc.serve(req, ctx).await,
            _ => ControlFlow::Continue(req),
        }
    }

    /// Checks the credentials of the request. Basic and bearer credentials and the session cookie
    /// are removed so that they do not reach the upstream server.
    pub async fn authorize<B>(
        &self,
        req: &mut Request<B>,
        ctx: &AuthContext<'_>,
    ) -> Result<(), AuthRejection> {
        match self {
            Self::Basic(basic) => Ok(basic.authorize(req.headers_mut(), ctx.client).await?),
            Self::Bearer(bearer) => Ok(bearer.authorize(req.headers_mut())?),
            Self::Forward(forward) => forward.authorize(req, ctx).await,
            Self::Session(session) => {
                check_upgrade_origin(req.headers(), ctx)?;
                session.authorize(req, ctx).await
            }
            Self::Oidc(oidc) => {
                check_upgrade_origin(req.headers(), ctx)?;
                oidc.authorize(req, ctx).await
            }
        }
    }
}

/// Refuses an upgrade that a page of another origin started. The same-origin policy does not
/// cover a WebSocket, and the browser sends a `SameSite=Lax` session cookie to every origin of
/// the site. A browser always sends `Origin` with the handshake (RFC 6455 4.1), so a request
/// without it comes from another kind of client.
fn check_upgrade_origin(headers: &HeaderMap, ctx: &AuthContext<'_>) -> Result<(), AuthRejection> {
    let foreign = headers.contains_key(UPGRADE)
        && headers
            .get(ORIGIN)
            .is_some_and(|origin| !is_site_origin(origin, headers, ctx));
    if foreign {
        return Err(AuthRejection::Response(Box::new(cross_origin_rejected())));
    }
    Ok(())
}

fn cross_origin_rejected() -> Response<Full<Bytes>> {
    oidc::text_response(StatusCode::FORBIDDEN, "Cross-origin request rejected\n")
}

/// Whether the request comes from a page of the site itself or from a client that is no browser.
fn verify_origin(headers: &HeaderMap, ctx: &AuthContext<'_>) -> bool {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site") {
            return false;
        }
        if site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none") {
            return true;
        }
    }
    headers
        .get(ORIGIN)
        .or_else(|| headers.get(REFERER))
        .is_none_or(|origin| is_site_origin(origin, headers, ctx))
}

/// Whether the origin is the address of the site.
fn is_site_origin(origin: &HeaderValue, headers: &HeaderMap, ctx: &AuthContext<'_>) -> bool {
    let Some(origin) = origin.to_str().ok().and_then(|v| url::Url::parse(v).ok()) else {
        return false;
    };
    // An `https` origin can reach a plain HTTP port through a proxy that ends TLS.
    if origin.scheme() != "https" && ctx.scheme() == "https" {
        return false;
    }
    let host = ctx
        .host
        .or_else(|| headers.get(HOST).and_then(|v| v.to_str().ok()))
        .unwrap_or_default();
    match ctx.port {
        Some(port) => matches_origin_host(&origin, &format!("{host}:{port}")),
        None => matches_origin_host(&origin, host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::COOKIE;

    #[test]
    fn strips_internal_session_cookie_while_preserving_app_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_static("r3v3rs3_session=internal; token=user_jwt; user_pref=dark"),
        );
        remove_auth_cookies(&mut headers);
        assert_eq!(
            headers.get(COOKIE).map(|v| v.to_str().unwrap()),
            Some("token=user_jwt; user_pref=dark")
        );
    }
}
