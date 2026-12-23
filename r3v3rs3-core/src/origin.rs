//! The same-origin check of a request that comes from a browser page.

use hyper::http::uri::Authority;
use url::Url;

/// Whether the origin has the host and the port of a `Host` header. A host without a port has the
/// default port of the scheme of the origin.
pub fn matches_origin_host(origin: &Url, host: &str) -> bool {
    let Ok(host) = host.parse::<Authority>() else {
        return false;
    };
    let default_port = match origin.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    origin
        .host_str()
        .is_some_and(|name| name.eq_ignore_ascii_case(host.host()))
        && origin.port_or_known_default() == host.port_u16().or(default_port)
}
