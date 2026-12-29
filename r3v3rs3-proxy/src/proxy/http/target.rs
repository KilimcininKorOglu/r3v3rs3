//! The host that a request asks for. After the check the `Host` header names it, whatever form the
//! request target had.

use hyper::{
    HeaderMap, Method, Request, Uri, Version,
    header::{HOST, HeaderValue},
    http::uri::{Authority, PathAndQuery},
};

/// The request does not name one valid host, so its answer is `400`.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidHost;

/// Checks the host of the request (RFC 9112 section 3.2) and writes the authority of the request
/// target into the `Host` header, so every reader of the header sees the host that the client
/// asks for. The authority wins over the header (RFC 9112 section 3.2.2), and an HTTP/2 request
/// with two different hosts is malformed (RFC 9113 section 8.3.1). An error leaves the request
/// unchanged.
pub fn normalize_host<B>(req: &mut Request<B>) -> Result<(), InvalidHost> {
    let header = host_header(req.headers())?;
    if header.is_none() && !may_omit_host(req) {
        return Err(InvalidHost);
    }
    let Some(authority) = req.uri().authority() else {
        return Ok(());
    };
    let differs = header.is_some_and(|header| names_another_host(req, authority, &header));
    if !is_host_and_port(authority) || (req.version() == Version::HTTP_2 && differs) {
        return Err(InvalidHost);
    }
    let host = HeaderValue::from_str(authority.as_str()).map_err(|_| InvalidHost)?;
    req.headers_mut().insert(HOST, host);
    Ok(())
}

/// HTTP/1.1 requires the header in every request, and HTTP/1.0 does not know it. A later version
/// may name the host in the request target alone.
fn may_omit_host<B>(req: &Request<B>) -> bool {
    match req.version() {
        Version::HTTP_11 => false,
        version => version < Version::HTTP_11 || req.uri().authority().is_some(),
    }
}

/// The value of the only `Host` line, or `None` without one.
fn host_header(headers: &HeaderMap) -> Result<Option<Authority>, InvalidHost> {
    let mut lines = headers.get_all(HOST).iter();
    let Some(line) = lines.next() else {
        return Ok(None);
    };
    let host = Authority::try_from(line.as_bytes()).map_err(|_| InvalidHost)?;
    if lines.next().is_some() || !is_host_and_port(&host) {
        return Err(InvalidHost);
    }
    Ok(Some(host))
}

/// True for `uri-host [ ":" port ]` (RFC 9110 section 7.2), where the port may be empty (RFC 3986
/// section 3.2.3). A client reads the part after `@` as the host, so a redirect built from
/// `example.com@evil.example` would leave the proxy.
fn is_host_and_port(authority: &Authority) -> bool {
    let host = authority.host();
    let Some(port) = authority.as_str().strip_prefix(host) else {
        return false;
    };
    let digits = port.strip_prefix(':').unwrap_or(port);
    let is_port = digits.bytes().all(|byte| byte.is_ascii_digit());
    !host.is_empty() && is_port && (port.is_empty() || port.starts_with(':'))
}

fn names_another_host<B>(req: &Request<B>, authority: &Authority, header: &Authority) -> bool {
    let default_port = match req.uri().scheme_str() {
        Some("https") => 443,
        _ => 80,
    };
    host_and_port(authority, default_port) != host_and_port(header, default_port)
}

/// The parts that name the server, without the differences that mean nothing (RFC 9110 section
/// 4.2.3): the case of the host and a missing default port.
fn host_and_port(authority: &Authority, default_port: u16) -> (String, u16) {
    (
        authority.host().to_ascii_lowercase(),
        authority.port_u16().unwrap_or(default_port),
    )
}

/// True for an `OPTIONS` request with the asterisk form `*`, which asks for the options of the whole
/// server (RFC 9112 section 3.2.4).
pub fn is_whole_server<B>(req: &Request<B>) -> bool {
    *req.method() == Method::OPTIONS && req.uri().path() == "*"
}

/// The path and the query of the request for a `Location` on another origin. The asterisk form has
/// no path, so it gives `/`.
pub fn location_path(uri: &Uri) -> PathAndQuery {
    uri.path_and_query()
        .filter(|path| path.as_str().starts_with('/'))
        .cloned()
        .unwrap_or_else(|| PathAndQuery::from_static("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 9110 section 7.2: `Host = uri-host [ ":" port ]`, so userinfo is never valid. The
    /// forged values are the ones that passed the host check of a redirect: the name before
    /// `@` is a virtual host or an IP address, and the client goes to the name after it.
    #[test]
    fn a_host_with_userinfo_is_invalid() {
        let with_host = |host: &str| {
            let mut req = Request::builder().header(HOST, host).body(()).unwrap();
            normalize_host(&mut req)
        };
        assert_eq!(with_host("example.com@evil.example"), Err(InvalidHost));
        assert_eq!(with_host("127.0.0.1:443@evil.example"), Err(InvalidHost));
        assert_eq!(with_host("user:secret@example.com"), Err(InvalidHost));
        assert_eq!(with_host("example.com"), Ok(()));
        assert_eq!(with_host("example.com:8443"), Ok(()));
        assert_eq!(with_host("[::1]:8443"), Ok(()));
        // RFC 3986 section 3.2.2 allows each of these names, and section 3.2.3 an empty port.
        for host in [
            "EXAMPLE.com",
            "example.com.",
            "my_app.example.com",
            "xn--bcher-kva.example",
            "192.0.2.1:80",
            "[2001:db8::1]",
            "example.com:",
        ] {
            assert_eq!(with_host(host), Ok(()), "{host}");
        }
        for host in ["", ":80", "example.com:80a", "example.com:80:81", "[::1]x"] {
            assert_eq!(with_host(host), Err(InvalidHost), "{host}");
        }
        // The authority of an HTTP/2 request or of an absolute request target.
        let with_uri = |uri: &str| {
            let request = Request::builder().version(Version::HTTP_2).uri(uri);
            normalize_host(&mut request.body(()).unwrap())
        };
        assert_eq!(
            with_uri("https://example.com@evil.example/"),
            Err(InvalidHost)
        );
        assert_eq!(with_uri("https://example.com:8443/a@b"), Ok(()));
    }
}
