use super::page::PagePreferences;
use hyper::StatusCode;
use hyper::header::{HeaderMap, HeaderValue, RETRY_AFTER, WWW_AUTHENTICATE};
use r3v3rs3_api::i18n::Locale;
use sailfish::TemplateOnce;
use std::time::Duration;
use thiserror::Error;
use tokio_rustls::rustls;

#[derive(Debug, Clone, Error)]
pub enum ProxyError {
    #[error("domain fronting detected")]
    DomainFrontingDetected,

    #[error("no route found")]
    NoRouteFound,

    #[error("client IP address is not allowed")]
    IpNotAllowed,

    #[error("client certificate required")]
    ClientCertRequired,

    #[error("too many requests")]
    TooManyRequests { retry_after: Duration },

    #[error("too many concurrent requests")]
    TooManyConcurrentRequests,

    #[error("authentication required")]
    Unauthorized { challenge: HeaderValue },

    #[error("authentication service is unavailable")]
    AuthServiceUnavailable,

    #[error("the upstream client certificate of the proxy is invalid")]
    UpstreamClientCertInvalid,

    #[error("the upstream server did not respond in time")]
    UpstreamTimeout,

    #[error("the client did not send the request body in time")]
    RequestTimeout,

    #[error("the client sent a malformed or incomplete request body")]
    InvalidRequestBody,

    #[error("every upstream server of the route has an open circuit")]
    NoUpstreamAvailable,

    #[error("the route has no upstream server")]
    NoUpstreamServers,

    #[error("the request body is larger than the limit of the route")]
    PayloadTooLarge,

    #[error("the request URI for the upstream server cannot be built")]
    UpstreamUriInvalid,

    #[error("automated AI scraper or crawler blocked")]
    BotBlocked,

    /// A route in maintenance that answers with the error page of the theme.
    #[error("the route is in maintenance")]
    Maintenance {
        status: StatusCode,
        retry_after: Option<u32>,
    },
}

impl ProxyError {
    fn code(&self) -> StatusCode {
        match self {
            Self::UpstreamTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
            Self::InvalidRequestBody => StatusCode::BAD_REQUEST,
            Self::NoUpstreamAvailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::DomainFrontingDetected => StatusCode::MISDIRECTED_REQUEST,
            Self::NoRouteFound => StatusCode::BAD_GATEWAY,
            Self::IpNotAllowed | Self::ClientCertRequired | Self::BotBlocked => {
                StatusCode::FORBIDDEN
            }
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::TooManyRequests { .. } | Self::TooManyConcurrentRequests => {
                StatusCode::TOO_MANY_REQUESTS
            }
            Self::Unauthorized { .. } => StatusCode::UNAUTHORIZED,
            Self::AuthServiceUnavailable
            | Self::UpstreamClientCertInvalid
            | Self::NoUpstreamServers
            | Self::UpstreamUriInvalid => StatusCode::BAD_GATEWAY,
            Self::Maintenance { status, .. } => *status,
        }
    }

    /// True for a failure of the client: its request body came too late, was malformed or
    /// incomplete, or was larger than the limit. Such a failure is not a failure of the upstream
    /// server.
    pub fn is_client_failure(&self) -> bool {
        matches!(
            self,
            Self::RequestTimeout | Self::InvalidRequestBody | Self::PayloadTooLarge
        )
    }
}

/// Returns the headers that the error response must carry: `Retry-After` for a rate limited
/// client and `WWW-Authenticate` for an unauthenticated client.
pub fn error_headers(err: &anyhow::Error) -> HeaderMap {
    let mut headers = HeaderMap::new();
    match err.downcast_ref::<ProxyError>() {
        Some(ProxyError::TooManyRequests { retry_after }) => {
            let seconds = retry_after.as_secs() + u64::from(retry_after.subsec_nanos() > 0);
            headers.insert(RETRY_AFTER, HeaderValue::from(seconds.max(1)));
        }
        Some(ProxyError::TooManyConcurrentRequests) => {
            headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
        }
        Some(ProxyError::Unauthorized { challenge }) => {
            headers.insert(WWW_AUTHENTICATE, challenge.clone());
        }
        Some(ProxyError::Maintenance {
            retry_after: Some(seconds),
            ..
        }) => {
            headers.insert(RETRY_AFTER, HeaderValue::from(*seconds));
        }
        _ => {}
    }
    headers
}

/// A failed TLS connection to the upstream, an untrusted certificate included, is an invalid
/// upstream answer: 502 Bad Gateway (RFC 9110 §15.6.3).
fn check_rustls_error(err: &(dyn std::error::Error + 'static)) -> Option<StatusCode> {
    err.downcast_ref::<rustls::Error>()
        .map(|_| StatusCode::BAD_GATEWAY)
}

fn classify_tls_error(err: &anyhow::Error) -> Option<StatusCode> {
    for cause in err.chain() {
        if let Some(code) = check_rustls_error(cause) {
            return Some(code);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && let Some(inner) = io_err.get_ref()
            && let Some(code) = check_rustls_error(inner)
        {
            return Some(code);
        }
    }
    None
}

fn is_unreachable_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::ConnectionReset
    )
}

/// An unreachable upstream is 502 Bad Gateway and an upstream that does not answer in time is
/// 504 Gateway Timeout (RFC 9110 §15.6.3, §15.6.5).
fn classify_connect_error(err: &anyhow::Error) -> Option<StatusCode> {
    for cause in err.chain() {
        if let Some(err) = cause.downcast_ref::<hyper_util::client::legacy::Error>()
            && err.is_connect()
        {
            return Some(StatusCode::BAD_GATEWAY);
        }
        if let Some(err) = cause.downcast_ref::<std::io::Error>() {
            if err.kind() == std::io::ErrorKind::TimedOut {
                return Some(StatusCode::GATEWAY_TIMEOUT);
            }
            if is_unreachable_io_error(err) {
                return Some(StatusCode::BAD_GATEWAY);
            }
        }
    }
    None
}

pub fn map_error(err: anyhow::Error) -> StatusCode {
    if let Some(err) = err.downcast_ref::<ProxyError>() {
        return err.code();
    }
    for cause in err.chain() {
        if let Some(err) = cause.downcast_ref::<ProxyError>() {
            return err.code();
        }
    }
    if let Some(code) = classify_tls_error(&err) {
        return code;
    }
    if let Some(code) = classify_connect_error(&err) {
        return code;
    }
    StatusCode::BAD_GATEWAY
}

/// The `error_page.<code>` key of every status code that [`map_error`] returns, and of 404 and
/// 500, which a maintenance page often answers with.
const ERROR_PAGE_KEYS: [(u16, &str); 12] = [
    (400, "error_page.400"),
    (401, "error_page.401"),
    (403, "error_page.403"),
    (404, "error_page.404"),
    (408, "error_page.408"),
    (413, "error_page.413"),
    (421, "error_page.421"),
    (429, "error_page.429"),
    (500, "error_page.500"),
    (502, "error_page.502"),
    (503, "error_page.503"),
    (504, "error_page.504"),
];

/// Returns the reason phrase that the error page shows for the status code. A status code
/// without a key shows its English reason phrase.
pub fn status_text(code: StatusCode, locale: Locale) -> &'static str {
    ERROR_PAGE_KEYS
        .iter()
        .find(|(value, _)| *value == code.as_u16())
        .map_or_else(
            || code.canonical_reason().unwrap_or("Bad Gateway"),
            |(_, key)| locale.t(key),
        )
}

#[derive(TemplateOnce)]
#[template(path = "error.stpl")]
pub struct ErrorTemplate<'a> {
    pub code: u16,
    pub text: &'static str,
    pub preferences: PagePreferences,
    pub request_id: Option<&'a str>,
    pub hide_branding: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_names_every_error_status() {
        let text = |code| status_text(code, Locale::En);
        assert_eq!(text(StatusCode::UNAUTHORIZED), "Unauthorized");
        assert_eq!(text(StatusCode::FORBIDDEN), "Forbidden");
        assert_eq!(text(StatusCode::PAYLOAD_TOO_LARGE), "Payload Too Large");
        assert_eq!(text(StatusCode::TOO_MANY_REQUESTS), "Too Many Requests");
        assert_eq!(text(StatusCode::GATEWAY_TIMEOUT), "Gateway Timeout");
        assert_eq!(text(StatusCode::MISDIRECTED_REQUEST), "Misdirected Request");
        assert_eq!(text(StatusCode::BAD_GATEWAY), "Bad Gateway");
        assert_eq!(text(StatusCode::SERVICE_UNAVAILABLE), "Service Unavailable");
        assert_eq!(text(StatusCode::NOT_FOUND), "Not Found");
    }

    #[test]
    fn status_text_uses_the_selected_language() {
        for (code, key) in ERROR_PAGE_KEYS {
            let code = StatusCode::from_u16(code).unwrap();
            assert_eq!(status_text(code, Locale::Tr), Locale::Tr.t(key));
            assert_ne!(status_text(code, Locale::Tr), key);
        }
        // A maintenance page with `error_page` answers with any status. The documentation says
        // that the error pages show in the language of the visitor, so 404 and 500 must too.
        for code in [
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert_ne!(status_text(code, Locale::Tr), status_text(code, Locale::En));
        }
    }

    #[test]
    fn test_map_error_classifies_sources() {
        use std::io;

        let invalid_cert =
            rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        let wrapped_tls = anyhow::Error::new(io::Error::other(invalid_cert));
        assert_eq!(map_error(wrapped_tls), StatusCode::BAD_GATEWAY);

        let handshake_err = rustls::Error::General("handshake failed".into());
        let wrapped_handshake = anyhow::Error::new(io::Error::other(handshake_err));
        assert_eq!(map_error(wrapped_handshake), StatusCode::BAD_GATEWAY);

        let refused = io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused");
        let wrapped_refused = anyhow::Error::new(refused).context("client connect error");
        assert_eq!(map_error(wrapped_refused), StatusCode::BAD_GATEWAY);

        let timed_out = io::Error::new(io::ErrorKind::TimedOut, "operation timed out");
        let wrapped_timeout = anyhow::Error::new(timed_out);
        assert_eq!(map_error(wrapped_timeout), StatusCode::GATEWAY_TIMEOUT);

        let proxy_err = anyhow::Error::new(ProxyError::UpstreamTimeout);
        assert_eq!(map_error(proxy_err), StatusCode::GATEWAY_TIMEOUT);

        let generic = anyhow::anyhow!("unknown upstream failure");
        assert_eq!(map_error(generic), StatusCode::BAD_GATEWAY);
    }
}
