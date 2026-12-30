use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::header::{
    ALT_SVC, CACHE_CONTROL, CONNECTION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, SET_COOKIE, TE,
    TRANSFER_ENCODING, UPGRADE, X_FRAME_OPTIONS,
};
use hyper::{
    HeaderMap,
    header::{FORWARDED, VIA},
    http::{HeaderValue, header::Entry},
};
use hyper::{Response, StatusCode, Version, body::Body};
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::proxy::CustomErrorPage;
use sailfish::TemplateOnce;
use std::{iter, net::IpAddr, sync::Arc, sync::PoisonError};

use super::affinity::CookieSlot;
use super::cache::field_value;
use super::client_ip::{CLIENT_IP_HEADERS, ClientAddr};
use super::compression::ResponseCompression;
use super::error::{ErrorTemplate, error_headers, map_error, status_text};
use super::header_rules::{CompiledHeaderRules, HeaderVariables};
use super::page::PagePreferences;
use hyper::header::HeaderName;

#[derive(Default, Debug)]
pub struct RequestRewriter {
    set_via: Option<HeaderValue>,
}

impl RequestRewriter {
    pub fn builder() -> RequestRewriterBuilder {
        Default::default()
    }

    fn remove_untrusted_headers(&self, headers: &mut HeaderMap) {
        for key in CLIENT_IP_HEADERS {
            if let Entry::Occupied(entry) = headers.entry(*key) {
                entry.remove_entry_mult();
            }
        }
    }

    fn parse_x_forwarded_for(&self, headers: &mut HeaderMap) -> Vec<IpAddr> {
        if let Entry::Occupied(entry) = headers.entry("x-forwarded-for") {
            return entry
                .remove_entry_mult()
                .1
                .flat_map(|v| {
                    v.to_str()
                        .ok()
                        .unwrap_or_default()
                        .split(',')
                        .filter_map(|ip| ip.trim().parse().ok())
                        .collect::<Vec<IpAddr>>()
                })
                .collect();
        }
        Vec::new()
    }

    /// Rewrites the forwarding headers for the upstream server. The `Forwarded` header is always
    /// built from the `X-Forwarded-For` chain: a trusted proxy writes only `X-Forwarded-For`, so
    /// an incoming `Forwarded` header comes from the client and would name any address.
    pub fn pre_process(
        &self,
        headers: &mut HeaderMap,
        client: &ClientAddr,
        request_host: Option<String>,
        forwarded_proto: &'static str,
    ) {
        let mut x_forwarded_for = Vec::new();
        let remote_addr = client.peer;

        if client.trusted_peer {
            x_forwarded_for = self.parse_x_forwarded_for(headers);
            headers.remove(FORWARDED);
            if let Ok(real_ip) = HeaderValue::from_str(&client.ip.to_string()) {
                headers.insert("x-real-ip", real_ip);
            }
        } else {
            self.remove_untrusted_headers(headers);
        }

        let forwarded: Vec<String> = x_forwarded_for
            .iter()
            .map(|ip| forwarded_for_directive(*ip))
            .collect();
        let current_hop = iter::once(forwarded_for_directive(remote_addr))
            .chain(request_host.as_deref().and_then(forwarded_host_directive))
            .chain(iter::once(forwarded_proto_directive(forwarded_proto)))
            .collect::<Vec<_>>()
            .join(";");
        if let Ok(forwarded_value) = HeaderValue::from_str(
            &forwarded
                .into_iter()
                .chain(iter::once(current_hop))
                .collect::<Vec<_>>()
                .join(", "),
        ) {
            headers.insert(FORWARDED, forwarded_value);
        }

        if let Ok(x_forwarded_value) = HeaderValue::from_str(
            &x_forwarded_for
                .iter()
                .chain(iter::once(&remote_addr))
                .map(|ip| ip.to_string())
                .collect::<Vec<_>>()
                .join(", "),
        ) {
            headers.insert("x-forwarded-for", x_forwarded_value);
        }

        headers.insert(
            "x-forwarded-proto",
            HeaderValue::from_static(forwarded_proto),
        );

        if let Some(host) = &request_host
            && let Ok(host) = HeaderValue::from_str(host)
        {
            headers.insert("x-forwarded-host", host);
        }
    }

    /// Adds this server to `Via` behind the hops before it, with the protocol version of the
    /// request that the client sent (RFC 9110 section 7.6.3).
    pub fn post_process(&self, headers: &mut HeaderMap, version: Version) {
        let Some(name) = &self.set_via else {
            return;
        };
        let mut via = Vec::new();
        if let Some(earlier) = field_value(headers, &VIA) {
            via.extend_from_slice(earlier.as_bytes());
            via.extend_from_slice(b", ");
        }
        via.extend_from_slice(version_number(version));
        via.push(b' ');
        via.extend_from_slice(name.as_bytes());
        // The parts are valid header values, so the joined value is valid too.
        if let Ok(via) = HeaderValue::from_bytes(&via) {
            headers.insert(VIA, via);
        }
    }
}

fn version_number(version: Version) -> &'static [u8] {
    match version {
        Version::HTTP_10 => b"1.0",
        Version::HTTP_2 => b"2.0",
        Version::HTTP_3 => b"3.0",
        _ => b"1.1",
    }
}

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
    "http2-settings",
];

fn is_websocket_upgrade(headers: &HeaderMap, method: &hyper::Method) -> bool {
    if method != hyper::Method::GET {
        return false;
    }
    let has_ws = headers.get_all(hyper::header::UPGRADE).iter().any(|v| {
        v.to_str()
            .is_ok_and(|s| s.eq_ignore_ascii_case("websocket"))
    });
    let has_upgrade = headers.get_all(hyper::header::CONNECTION).iter().any(|v| {
        v.to_str().is_ok_and(|s| {
            s.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
        })
    });
    has_ws && has_upgrade
}

fn remove_connection_named_headers(headers: &mut HeaderMap) {
    let mut to_remove = Vec::new();
    for value in headers.get_all(hyper::header::CONNECTION) {
        if let Ok(val_str) = value.to_str() {
            for token in val_str.split(',') {
                let trimmed = token.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("upgrade")
                    && let Ok(name) = hyper::header::HeaderName::from_bytes(trimmed.as_bytes())
                {
                    to_remove.push(name);
                }
            }
        }
    }
    for name in to_remove {
        headers.remove(name);
    }
}

fn sanitize_te_header(headers: &mut HeaderMap) {
    let is_trailers = headers
        .get(hyper::header::TE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("trailers"));
    if !is_trailers {
        headers.remove(hyper::header::TE);
    }
}

/// Removes RFC 9110 hop-by-hop headers and any header named in the `Connection` header
/// from the request headers before forwarding to upstream.
pub fn remove_hop_by_hop_headers(headers: &mut HeaderMap, method: &hyper::Method) {
    let ws = is_websocket_upgrade(headers, method);
    remove_connection_named_headers(headers);
    sanitize_te_header(headers);

    for &name in HOP_BY_HOP_HEADERS {
        if ws && (name == "connection" || name == "upgrade") {
            continue;
        }
        headers.remove(name);
    }

    if ws {
        headers.insert(
            hyper::header::CONNECTION,
            HeaderValue::from_static("upgrade"),
        );
        headers.insert(
            hyper::header::UPGRADE,
            HeaderValue::from_static("websocket"),
        );
    }
}

/// The header fields of one connection, next to the ones that `Connection` names (RFC 9110 section
/// 7.6.1).
const CONNECTION_HEADERS: [HeaderName; 6] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    TE,
    TRANSFER_ENCODING,
    UPGRADE,
];

/// True for header fields that an HTTP/3 message must not have: a field of one connection, or a
/// `TE` with another value than `trailers` (RFC 9114 section 4.2).
pub fn has_connection_headers(headers: &HeaderMap) -> bool {
    let mut te = headers.get_all(TE).iter();
    te.any(|value| !value.as_bytes().eq_ignore_ascii_case(b"trailers"))
        || headers
            .keys()
            .any(|name| *name != TE && CONNECTION_HEADERS.contains(name))
}

/// Removes the header fields that belong to the connection of the upstream server. An answer that
/// switches the protocol keeps them, because the upgraded connection goes on to the client. A `426`
/// keeps the protocols that it must name in `Upgrade` (RFC 9110 section 15.5.22).
fn remove_connection_headers<B>(res: &mut Response<B>) {
    if res.status() == StatusCode::SWITCHING_PROTOCOLS {
        return;
    }
    let protocols: Vec<HeaderValue> = if res.status() == StatusCode::UPGRADE_REQUIRED {
        res.headers().get_all(UPGRADE).iter().cloned().collect()
    } else {
        Vec::new()
    };
    let headers = res.headers_mut();
    drop_connection_headers(headers);
    if !protocols.is_empty() {
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        headers.extend(protocols.into_iter().map(|protocol| (UPGRADE, protocol)));
    }
}

/// Removes every header field of a connection. HTTP/3 allows none of them in a message (RFC 9114
/// section 4.2).
pub fn drop_connection_headers(headers: &mut HeaderMap) {
    remove_connection_named_headers(headers);
    for name in CONNECTION_HEADERS {
        headers.remove(name);
    }
}

#[derive(Default)]
pub struct RequestRewriterBuilder {
    inner: RequestRewriter,
}

impl RequestRewriterBuilder {
    pub fn set_via(mut self, via: HeaderValue) -> Self {
        self.inner.set_via = Some(via);
        self
    }

    pub fn build(self) -> RequestRewriter {
        self.inner
    }
}

fn forwarded_for_directive(addr: IpAddr) -> String {
    if addr.is_ipv6() {
        format!("for=\"[{addr}]\"")
    } else {
        format!("for={addr}")
    }
}

fn is_rfc7230_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            matches!(
                b,
                b'a'..=b'z'
                    | b'A'..=b'Z'
                    | b'0'..=b'9'
                    | b'!'
                    | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
        })
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn escape_quoted_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn forwarded_host_directive(host: &str) -> Option<String> {
    if host.is_empty() || has_control_chars(host) {
        return None;
    }
    if is_rfc7230_token(host) {
        Some(format!("host={host}"))
    } else {
        Some(format!("host=\"{}\"", escape_quoted_string(host)))
    }
}

fn forwarded_proto_directive(proto: &str) -> String {
    format!("proto={proto}")
}

#[derive(Default, Debug)]
pub struct ResponseRewriter {
    https_port: Option<u16>,
    quic_port: Option<u16>,
    /// Response header rules of the route and the variable values of the request.
    header_rules: Option<(Arc<CompiledHeaderRules>, HeaderVariables)>,
    compression: Option<ResponseCompression>,
    /// Language and theme of the error page.
    preferences: PagePreferences,
    /// The sticky cookie that the upstream request sets. It is added outside the cache, because
    /// the cache does not store a response with `Set-Cookie`.
    sticky_cookie: Option<CookieSlot>,
    error_pages: Arc<[CustomErrorPage]>,
    hide_branding: bool,
    grpc_web: Option<Option<String>>,
    variables: Option<HeaderVariables>,
    /// The id that the error page shows, also when the request ended before it got variables.
    request_id: String,
}

impl ResponseRewriter {
    pub fn builder() -> ResponseRewriterBuilder {
        Default::default()
    }

    pub fn map_response<B>(
        &self,
        res: Result<Response<B>, anyhow::Error>,
    ) -> Result<Response<BoxBody<Bytes, anyhow::Error>>, anyhow::Error>
    where
        B: Body<Data = Bytes, Error = anyhow::Error> + Send + Sync + 'static,
    {
        match res {
            Ok(mut res) => {
                remove_connection_headers(&mut res);
                if let Some(custom) = self
                    .error_pages
                    .iter()
                    .find(|p| p.status == res.status().as_u16())
                {
                    let variables = self.variables.as_ref();
                    let locale = self.preferences.locale;
                    let mut res = custom_response_body(custom, res, variables, locale);
                    self.apply_post_headers(res.headers_mut());
                    return Ok(res);
                }
                res.headers_mut().remove(ALT_SVC);
                if let Some(alt_svc) = self.alt_svc() {
                    res.headers_mut()
                        .insert(ALT_SVC, HeaderValue::from_str(&alt_svc)?);
                }
                self.apply_post_headers(res.headers_mut());
                let res = if let Some(origin) = &self.grpc_web {
                    super::grpc_web::transform_response(res, origin.as_deref())
                } else {
                    res.map(BoxBody::new)
                };
                Ok(match &self.compression {
                    Some(compression) => compression.apply(res),
                    None => res,
                })
            }
            Err(err) => {
                let mut res = error_response(
                    err,
                    self.preferences,
                    &self.error_pages,
                    self.variables.as_ref(),
                    self.hide_branding,
                    &self.request_id,
                )?;
                self.apply_post_headers(res.headers_mut());
                Ok(res)
            }
        }
    }

    fn apply_post_headers(&self, headers: &mut HeaderMap) {
        if let Some((rules, variables)) = &self.header_rules {
            rules.apply_response(headers, variables);
        }
        if let Some(cookie) = self.sticky_cookie_value() {
            headers.append(SET_COOKIE, cookie);
        }
    }

    fn sticky_cookie_value(&self) -> Option<HeaderValue> {
        self.sticky_cookie
            .as_ref()?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn alt_svc(&self) -> Option<String> {
        match (self.https_port, self.quic_port) {
            (Some(https), Some(quic)) => Some(format!(
                "h2=\":{}\", h3=\":{}\", h3-25=\":{}\"",
                https, quic, quic
            )),
            (Some(https), None) => Some(format!("h2=\":{}\"", https)),
            (None, Some(quic)) => Some(format!("h3=\":{}\", h3-25=\":{}\"", quic, quic)),
            _ => None,
        }
    }
}

fn is_html_body(body: &[u8], body_str: &str) -> bool {
    body.starts_with(b"<!DOCTYPE")
        || body.starts_with(b"<html")
        || body_str.contains("</html>")
        || body_str.contains("</div>")
        || body_str.contains("</p>")
        || body_str.contains("</h1>")
}

/// The `{{message}}` of a custom error page: the status phrase in the language of the visitor,
/// and `Error` for a status code that has no phrase.
fn page_message(code: StatusCode, locale: Locale) -> &'static str {
    match code.canonical_reason() {
        Some(_) => status_text(code, locale),
        None => "Error",
    }
}

fn custom_response_body<B>(
    custom: &CustomErrorPage,
    mut res: Response<B>,
    variables: Option<&HeaderVariables>,
    locale: Locale,
) -> Response<BoxBody<Bytes, anyhow::Error>> {
    let status = custom.status;
    let message = page_message(res.status(), locale);
    let (req_id, host, client_ip) = match variables {
        Some(v) => (
            v.request_id.as_str(),
            v.host.as_str(),
            v.client_ip.to_string(),
        ),
        None => ("-", "-", "-".to_string()),
    };
    let rendered = r3v3rs3_api::error_page_theme::substitute_error_page_variables(
        &custom.body,
        status,
        message,
        req_id,
        host,
        &client_ip,
    );
    let body = rendered.as_bytes().to_vec();
    let content_type = if is_html_body(&body, &rendered) {
        HeaderValue::from_static("text/html; charset=utf-8")
    } else {
        HeaderValue::from_static("text/plain; charset=utf-8")
    };
    res.headers_mut().insert(CONTENT_TYPE, content_type);
    res.headers_mut()
        .insert(hyper::header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    res.headers_mut().remove(hyper::header::CONTENT_ENCODING);
    res.headers_mut()
        .entry(X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    res.headers_mut()
        .entry(CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static("frame-ancestors 'none'"));
    res.map(|_| BoxBody::new(Full::new(Bytes::from(body)).map_err(Into::into)))
}

fn render_error_body(
    code: StatusCode,
    preferences: PagePreferences,
    error_pages: &[CustomErrorPage],
    variables: Option<&HeaderVariables>,
    req_id: &str,
    hide_branding: bool,
) -> Result<(Vec<u8>, HeaderValue), anyhow::Error> {
    if let Some(custom) = error_pages.iter().find(|p| p.status == code.as_u16()) {
        let status = custom.status;
        let message = page_message(code, preferences.locale);
        let (host, client_ip) = match variables {
            Some(v) => (v.host.as_str(), v.client_ip.to_string()),
            None => ("-", "-".to_string()),
        };
        let rendered = r3v3rs3_api::error_page_theme::substitute_error_page_variables(
            &custom.body,
            status,
            message,
            req_id,
            host,
            &client_ip,
        );
        let body = rendered.as_bytes().to_vec();
        let content_type = if is_html_body(&body, &rendered) {
            HeaderValue::from_static("text/html; charset=utf-8")
        } else {
            HeaderValue::from_static("text/plain; charset=utf-8")
        };
        Ok((body, content_type))
    } else {
        let body = ErrorTemplate {
            code: code.as_u16(),
            text: status_text(code, preferences.locale),
            preferences,
            request_id: Some(req_id),
            hide_branding,
        }
        .render_once()?;
        Ok((
            body.into_bytes(),
            HeaderValue::from_static("text/html; charset=utf-8"),
        ))
    }
}

fn error_response(
    err: anyhow::Error,
    preferences: PagePreferences,
    error_pages: &[CustomErrorPage],
    variables: Option<&HeaderVariables>,
    hide_branding: bool,
    request_id: &str,
) -> Result<Response<BoxBody<Bytes, anyhow::Error>>, anyhow::Error> {
    let headers = error_headers(&err);
    let code = map_error(err);
    let (body, content_type) = render_error_body(
        code,
        preferences,
        error_pages,
        variables,
        request_id,
        hide_branding,
    )?;
    let mut res = Response::new(BoxBody::new(
        Full::new(Bytes::from(body)).map_err(Into::into),
    ));
    *res.status_mut() = code;
    res.headers_mut().extend(headers);
    res.headers_mut().insert(CONTENT_TYPE, content_type);
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    res.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    if let Ok(val) = HeaderValue::from_str(request_id) {
        res.headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
    Ok(res)
}

#[derive(Default)]
pub struct ResponseRewriterBuilder {
    inner: ResponseRewriter,
}

impl ResponseRewriterBuilder {
    pub fn https_port(mut self, port: Option<u16>) -> Self {
        self.inner.https_port = port;
        self
    }

    pub fn quic_port(mut self, port: Option<u16>) -> Self {
        self.inner.quic_port = port;
        self
    }

    pub fn variables(mut self, variables: HeaderVariables) -> Self {
        self.inner.variables = Some(variables);
        self
    }

    pub fn header_rules(
        mut self,
        rules: Arc<CompiledHeaderRules>,
        variables: HeaderVariables,
    ) -> Self {
        self.inner.variables = Some(variables.clone());
        self.inner.header_rules = Some((rules, variables));
        self
    }

    pub fn compression(mut self, compression: Option<ResponseCompression>) -> Self {
        self.inner.compression = compression;
        self
    }

    pub fn preferences(mut self, preferences: PagePreferences) -> Self {
        self.inner.preferences = preferences;
        self
    }

    pub fn sticky_cookie(mut self, cookie: Option<CookieSlot>) -> Self {
        self.inner.sticky_cookie = cookie;
        self
    }

    pub fn error_pages(mut self, pages: Arc<[CustomErrorPage]>) -> Self {
        self.inner.error_pages = pages;
        self
    }

    pub fn hide_branding(mut self, hide: bool) -> Self {
        self.inner.hide_branding = hide;
        self
    }

    pub fn grpc_web(mut self, origin: Option<String>) -> Self {
        self.inner.grpc_web = Some(origin);
        self
    }

    pub fn request_id(mut self, request_id: String) -> Self {
        self.inner.request_id = request_id;
        self
    }

    pub fn build(self) -> ResponseRewriter {
        self.inner
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn trusted(peer: IpAddr, ip: &str) -> ClientAddr {
        ClientAddr {
            peer,
            ip: ip.parse().unwrap(),
            trusted_peer: true,
        }
    }

    #[test]
    fn the_error_page_is_never_stored() {
        let err = anyhow::Error::new(super::super::error::ProxyError::NoUpstreamServers);
        let res = error_response(err, PagePreferences::default(), &[], None, false, "id").unwrap();
        assert_eq!(res.status(), 502);
        assert_eq!(res.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(res.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(res.headers()[X_FRAME_OPTIONS], "DENY");
        assert_eq!(
            res.headers()[CONTENT_SECURITY_POLICY],
            "frame-ancestors 'none'"
        );
    }

    #[test]
    fn test_response_rewriter_applies_header_rules_on_error() {
        use r3v3rs3_api::header_rules::{HeaderRule, HeaderRules};
        let rules = Arc::new(CompiledHeaderRules::new(&HeaderRules {
            response: vec![HeaderRule::Set {
                name: "x-custom-security".to_string(),
                value: "error-protected".to_string(),
            }],
            ..Default::default()
        }));
        let vars = HeaderVariables {
            client_ip: "127.0.0.1".parse().unwrap(),
            host: "example.com".to_string(),
            scheme: "http",
            request_id: "req-test-123".to_string(),
            route: "/".to_string(),
            client_cert_subject: String::new(),
            client_cert_fingerprint: String::new(),
        };
        let rewriter = ResponseRewriter::builder()
            .header_rules(rules, vars)
            .build();

        let err: Result<Response<BoxBody<Bytes, anyhow::Error>>, _> = Err(anyhow::Error::new(
            super::super::error::ProxyError::NoUpstreamServers,
        ));
        let res = rewriter.map_response(err).unwrap();
        assert_eq!(res.status(), 502);
        assert_eq!(res.headers()["x-custom-security"], "error-protected");
        assert_eq!(res.headers()[X_FRAME_OPTIONS], "DENY");
        assert_eq!(
            res.headers()[CONTENT_SECURITY_POLICY],
            "frame-ancestors 'none'"
        );
    }

    #[test]
    fn custom_error_page_replaces_response_body() {
        let err = anyhow::Error::new(super::super::error::ProxyError::NoUpstreamServers);
        let pages = [r3v3rs3_api::proxy::CustomErrorPage {
            status: 502,
            body: "<h1>Custom 502 Bad Gateway</h1>".to_string(),
        }];
        let preferences = PagePreferences::default();
        let res = error_response(err, preferences, &pages, None, false, "id").unwrap();
        assert_eq!(res.status(), 502);
        assert_eq!(res.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(res.headers()[CONTENT_TYPE], "text/html; charset=utf-8");
    }

    #[tokio::test]
    async fn test_custom_error_page_substitutes_variables() {
        use http_body_util::BodyExt;
        let err = anyhow::Error::new(super::super::error::ProxyError::NoUpstreamServers);
        let pages = [r3v3rs3_api::proxy::CustomErrorPage {
            status: 502,
            body: "<title>{{status}} {{message}}</title><p>Req: {{request_id}} Host: {{host}} IP: {{client_ip}}</p>".to_string(),
        }];
        let vars = HeaderVariables {
            client_ip: "203.0.113.19".parse().unwrap(),
            host: "test.example.com".to_string(),
            scheme: "https",
            request_id: "req-abc-xyz".to_string(),
            route: "/api".to_string(),
            client_cert_subject: String::new(),
            client_cert_fingerprint: String::new(),
        };
        let preferences = PagePreferences::default();
        let id = &vars.request_id;
        let res = error_response(err, preferences, &pages, Some(&vars), false, id).unwrap();
        assert_eq!(res.status(), 502);
        let body_bytes = res.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body_str.contains("<title>502 Bad Gateway</title>"));
        assert!(body_str.contains("Req: req-abc-xyz"));
        assert!(body_str.contains("Host: test.example.com"));
        assert!(body_str.contains("IP: 203.0.113.19"));
    }

    /// The documentation says that the error pages show in the language of the visitor. The
    /// `{{message}}` of a custom page is the status phrase, so a Turkish visitor must not get
    /// the English phrase.
    #[tokio::test]
    async fn a_custom_error_page_names_the_status_in_the_language_of_the_visitor() {
        use http_body_util::BodyExt;
        let pages = [message_page(502)];
        let preferences = PagePreferences {
            locale: Locale::Tr,
            ..PagePreferences::default()
        };
        let phrase = Locale::Tr.t("error_page.502");
        assert_ne!(phrase, "Bad Gateway");

        let err = anyhow::Error::new(super::super::error::ProxyError::NoUpstreamServers);
        let res = error_response(err, preferences, &pages, None, false, "id").unwrap();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, format!("<h1>502 {phrase}</h1>"));
    }

    fn message_page(status: u16) -> r3v3rs3_api::proxy::CustomErrorPage {
        r3v3rs3_api::proxy::CustomErrorPage {
            status,
            body: "<h1>{{status}} {{message}}</h1>".to_string(),
        }
    }

    async fn replaced_body(status: u16, locale: Locale) -> Bytes {
        use http_body_util::BodyExt;
        let mut upstream = Response::new(Full::new(Bytes::new()));
        *upstream.status_mut() = StatusCode::from_u16(status).unwrap();
        let res = custom_response_body(&message_page(status), upstream, None, locale);
        res.into_body().collect().await.unwrap().to_bytes()
    }

    /// The custom page also replaces an error response of the upstream server, and the visitor
    /// reads that page in the same language. A status code without a phrase keeps `Error`, the
    /// text that such a page showed before.
    #[tokio::test]
    async fn a_replaced_upstream_error_names_the_status_in_the_language_of_the_visitor() {
        let phrase = Locale::Tr.t("error_page.502");
        assert_ne!(phrase, "Bad Gateway");
        let body = replaced_body(502, Locale::Tr).await;
        assert_eq!(body, format!("<h1>502 {phrase}</h1>"));
        assert_eq!(replaced_body(599, Locale::Tr).await, "<h1>599 Error</h1>");
    }

    #[test]
    fn test_header_rewriter_pre_process() {
        let forwarded_proto = "http";
        let localhost = Ipv4Addr::new(127, 0, 0, 1).into();

        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "192.168.0.1".parse().unwrap());
        headers.append("x-forwarded-host", "evil.example".parse().unwrap());
        headers.append("x-real-ip", "192.168.0.1".parse().unwrap());
        headers.append("cf-connecting-ip", "192.168.0.1".parse().unwrap());

        let rewriter = RequestRewriter::builder().build();
        rewriter.pre_process(
            &mut headers,
            &ClientAddr::direct(localhost),
            Some("example.com".into()),
            forwarded_proto,
        );
        assert_eq!(headers.get("x-forwarded-for").unwrap(), "127.0.0.1");
        assert_eq!(headers.get("x-real-ip"), None);
        assert_eq!(headers.get("cf-connecting-ip"), None);
        assert_eq!(headers.get("x-forwarded-proto").unwrap(), "http");
        assert_eq!(headers.get("x-forwarded-host").unwrap(), "example.com");

        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-host", "evil.example".parse().unwrap());
        rewriter.pre_process(
            &mut headers,
            &ClientAddr::direct(localhost),
            None,
            forwarded_proto,
        );
        assert_eq!(headers.get("x-forwarded-host"), None);

        // A Forwarded header behind a trusted proxy comes from the client, because a trusted
        // proxy writes only X-Forwarded-For; it never reaches the upstream server.
        let mut headers = HeaderMap::new();
        headers.append(FORWARDED, "for=192.168.0.1".parse().unwrap());

        let rewriter = RequestRewriter::builder().build();
        rewriter.pre_process(
            &mut headers,
            &trusted(localhost, "192.168.0.1"),
            Some("example.com".into()),
            forwarded_proto,
        );
        assert_eq!(
            headers.get(FORWARDED).unwrap(),
            "for=127.0.0.1;host=example.com;proto=http"
        );
        assert_eq!(headers.get("x-forwarded-for").unwrap(), "127.0.0.1");
        assert_eq!(headers.get("x-real-ip").unwrap(), "192.168.0.1");
        assert_eq!(headers.get("x-forwarded-proto").unwrap(), "http");
        assert_eq!(headers.get("x-forwarded-host").unwrap(), "example.com");

        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "192.168.0.1".parse().unwrap());

        let rewriter = RequestRewriter::builder().build();
        rewriter.pre_process(
            &mut headers,
            &trusted(localhost, "192.168.0.1"),
            Some("example.com".into()),
            forwarded_proto,
        );
        assert_eq!(
            headers.get("x-forwarded-for").unwrap(),
            "192.168.0.1, 127.0.0.1"
        );
        assert_eq!(headers.get("x-forwarded-proto").unwrap(), "http");
        assert_eq!(headers.get("x-forwarded-host").unwrap(), "example.com");

        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "192.168.0.1".parse().unwrap());

        let rewriter = RequestRewriter::builder().build();
        rewriter.pre_process(
            &mut headers,
            &trusted(Ipv6Addr::LOCALHOST.into(), "192.168.0.1"),
            Some("example.com".into()),
            forwarded_proto,
        );
        assert_eq!(
            headers.get(FORWARDED).unwrap(),
            "for=192.168.0.1, for=\"[::1]\";host=example.com;proto=http"
        );
        assert_eq!(headers.get("x-forwarded-for").unwrap(), "192.168.0.1, ::1");
        assert_eq!(headers.get("x-forwarded-proto").unwrap(), "http");
        assert_eq!(headers.get("x-forwarded-host").unwrap(), "example.com");
    }

    #[test]
    fn test_header_rewriter_post_process() {
        let mut headers = HeaderMap::new();
        let rewriter = RequestRewriter::builder()
            .set_via("r3v3rs3".parse().unwrap())
            .build();
        // Source: RFC 9110 section 7.6.3, `received-protocol RWS received-by` for each hop.
        rewriter.post_process(&mut headers, Version::HTTP_3);
        assert_eq!(headers.get("via").unwrap(), "3.0 r3v3rs3");
        rewriter.post_process(&mut headers, Version::HTTP_11);
        assert_eq!(headers.get("via").unwrap(), "3.0 r3v3rs3, 1.1 r3v3rs3");
    }

    #[test]
    fn removes_hop_by_hop_and_connection_named_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "connection",
            "close, X-Custom-Hop, X-Another".parse().unwrap(),
        );
        headers.insert("x-custom-hop", "drop-this".parse().unwrap());
        headers.insert("x-another", "also-drop".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert("proxy-connection", "keep-alive".parse().unwrap());
        headers.insert("proxy-authorization", "basic secret".parse().unwrap());
        headers.insert("te", "deflate".parse().unwrap());
        headers.insert("trailer", "x-checksum".parse().unwrap());
        headers.insert("upgrade", "h2c".parse().unwrap());
        headers.insert("http2-settings", "settings".parse().unwrap());
        headers.insert("x-survivor", "keep-me".parse().unwrap());

        remove_hop_by_hop_headers(&mut headers, &hyper::Method::GET);

        assert!(!headers.contains_key("connection"));
        assert!(!headers.contains_key("x-custom-hop"));
        assert!(!headers.contains_key("x-another"));
        assert!(!headers.contains_key("keep-alive"));
        assert!(!headers.contains_key("proxy-connection"));
        assert!(!headers.contains_key("proxy-authorization"));
        assert!(!headers.contains_key("te"));
        assert!(!headers.contains_key("trailer"));
        assert!(!headers.contains_key("upgrade"));
        assert!(!headers.contains_key("http2-settings"));
        assert_eq!(headers.get("x-survivor").unwrap(), "keep-me");
    }

    #[test]
    fn preserves_te_trailers() {
        let mut headers = HeaderMap::new();
        headers.insert("te", "trailers".parse().unwrap());
        remove_hop_by_hop_headers(&mut headers, &hyper::Method::GET);
        assert_eq!(headers.get("te").unwrap(), "trailers");
    }

    #[test]
    fn preserves_websocket_upgrade_on_get() {
        let mut headers = HeaderMap::new();
        headers.insert("upgrade", "websocket".parse().unwrap());
        headers.insert("connection", "Upgrade, X-Named".parse().unwrap());
        headers.insert("x-named", "drop".parse().unwrap());

        remove_hop_by_hop_headers(&mut headers, &hyper::Method::GET);

        assert_eq!(headers.get("upgrade").unwrap(), "websocket");
        assert_eq!(headers.get("connection").unwrap(), "upgrade");
        assert!(!headers.contains_key("x-named"));
    }

    #[test]
    fn drops_websocket_upgrade_on_post() {
        let mut headers = HeaderMap::new();
        headers.insert("upgrade", "websocket".parse().unwrap());
        headers.insert("connection", "Upgrade".parse().unwrap());

        remove_hop_by_hop_headers(&mut headers, &hyper::Method::POST);

        assert!(!headers.contains_key("upgrade"));
        assert!(!headers.contains_key("connection"));
    }

    #[test]
    fn forwarded_host_directive_token_unquoted() {
        assert_eq!(
            forwarded_host_directive("example.com"),
            Some("host=example.com".to_string())
        );
        assert_eq!(
            forwarded_host_directive("sub.domain-name.org"),
            Some("host=sub.domain-name.org".to_string())
        );
    }

    #[test]
    fn forwarded_host_directive_quotes_port_and_ipv6() {
        assert_eq!(
            forwarded_host_directive("example.com:8080"),
            Some("host=\"example.com:8080\"".to_string())
        );
        assert_eq!(
            forwarded_host_directive("[::1]:443"),
            Some("host=\"[::1]:443\"".to_string())
        );
    }

    #[test]
    fn forwarded_host_directive_escapes_and_contains_special_chars() {
        assert_eq!(
            forwarded_host_directive("evil.com;for=1.1.1.1"),
            Some("host=\"evil.com;for=1.1.1.1\"".to_string())
        );
        assert_eq!(
            forwarded_host_directive(r#"evil.com"nested\"#),
            Some(r#"host="evil.com\"nested\\""#.to_string())
        );
    }

    #[test]
    fn forwarded_host_directive_rejects_invalid() {
        assert_eq!(forwarded_host_directive(""), None);
        assert_eq!(forwarded_host_directive("evil.com\r\ninjected"), None);
        assert_eq!(forwarded_host_directive("evil.com\0"), None);
    }

    #[tokio::test]
    async fn error_response_attaches_request_id_and_renders_it() {
        let vars = HeaderVariables {
            client_ip: "127.0.0.1".parse().unwrap(),
            host: "example.com".to_string(),
            scheme: "http",
            request_id: "req-test-trace-id-12345".to_string(),
            route: "/".to_string(),
            client_cert_subject: String::new(),
            client_cert_fingerprint: String::new(),
        };
        let err = anyhow::anyhow!(crate::proxy::http::error::ProxyError::NoUpstreamServers);
        let preferences = PagePreferences::default();
        let resp = error_response(err, preferences, &[], Some(&vars), false, &vars.request_id)
            .expect("must generate error response");
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            resp.headers().get("x-request-id").unwrap(),
            "req-test-trace-id-12345"
        );
        let body_bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body_str.contains("req-test-trace-id-12345"));
        assert!(body_str.contains("Request ID"));
    }

    #[tokio::test]
    async fn error_response_respects_hide_branding() {
        use http_body_util::BodyExt;
        let err = anyhow::Error::new(super::super::error::ProxyError::NoUpstreamServers);
        let preferences = PagePreferences::default();
        let res_hidden = error_response(err, preferences, &[], None, true, "id").unwrap();
        let bytes = res_hidden.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!body_str.contains("Powered by r3v3rs3"));
        assert!(!body_str.contains("https://github.com/KilimcininKorOglu/r3v3rs3"));
    }
}
