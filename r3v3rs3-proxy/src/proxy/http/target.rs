//! The host that a request asks for. After the check the `Host` header names it, whatever form the
//! request target had.

use hyper::{
    Request, Version,
    header::{HOST, HeaderValue},
    http::uri::Authority,
};

/// The request does not name one valid host, so its answer is `400`.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidHost;

/// Writes the authority of the request target into the `Host` header, so every reader of the
/// header sees the host that the client asks for. The authority wins over the header (RFC 9112
/// section 3.2.2), and an HTTP/2 request with two different hosts is malformed (RFC 9113 section
/// 8.3.1). An error leaves the request unchanged.
pub fn normalize_host<B>(req: &mut Request<B>) -> Result<(), InvalidHost> {
    let Some(authority) = req.uri().authority() else {
        return Ok(());
    };
    if req.version() == Version::HTTP_2 && names_another_host(req, authority) {
        return Err(InvalidHost);
    }
    let host = HeaderValue::from_str(authority.as_str()).map_err(|_| InvalidHost)?;
    req.headers_mut().insert(HOST, host);
    Ok(())
}

fn names_another_host<B>(req: &Request<B>, authority: &Authority) -> bool {
    let default_port = match req.uri().scheme_str() {
        Some("https") => 443,
        _ => 80,
    };
    let expected = host_and_port(authority, default_port);
    req.headers().get_all(HOST).iter().any(|host| {
        let host = Authority::try_from(host.as_bytes());
        !host.is_ok_and(|host| host_and_port(&host, default_port) == expected)
    })
}

/// The parts that name the server, without the differences that mean nothing (RFC 9110 section
/// 4.2.3): the case of the host and a missing default port.
fn host_and_port(authority: &Authority, default_port: u16) -> (String, u16) {
    (
        authority.host().to_ascii_lowercase(),
        authority.port_u16().unwrap_or(default_port),
    )
}
