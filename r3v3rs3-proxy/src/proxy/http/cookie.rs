//! Reads and removes the cookies of a request that only r3v3rs3 uses.

use hyper::header::{COOKIE, HeaderMap, HeaderValue};
use r3v3rs3_api::proxy::is_route_path_byte;
use std::borrow::Cow;

/// The value of the `Path` attribute of a cookie for a route path, `/` for the root route. A byte
/// that a route path must not hold is percent-encoded, so a path that an older release stored
/// cannot end the attribute or add another one.
pub fn path_attribute(base_path: &str) -> Cow<'_, str> {
    if base_path.is_empty() {
        return Cow::Borrowed("/");
    }
    if base_path.bytes().all(is_route_path_byte) {
        return Cow::Borrowed(base_path);
    }
    let encode = |byte: u8| match is_route_path_byte(byte) {
        true => char::from(byte).to_string(),
        false => format!("%{byte:02X}"),
    };
    Cow::Owned(base_path.bytes().map(encode).collect())
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < bytes.len() && (bytes[start] == b' ' || bytes[start] == b'\t') {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        end -= 1;
    }
    &bytes[start..end]
}

fn split_cookie_pair(pair: &[u8]) -> Option<(&[u8], &[u8])> {
    let trimmed = trim_ascii(pair);
    let eq_pos = trimmed.iter().position(|&b| b == b'=')?;
    Some((&trimmed[..eq_pos], &trimmed[eq_pos + 1..]))
}

/// The values of the cookie in the `Cookie` headers, in header order.
pub fn cookie_values<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    let name_bytes = name.as_bytes();
    headers
        .get_all(COOKIE)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&b| b == b';'))
        .filter_map(split_cookie_pair)
        .filter(move |(pair_name, _)| *pair_name == name_bytes)
        .filter_map(|(_, value)| std::str::from_utf8(value).ok())
}

/// Joins the `Cookie` headers into one header in their order. An HTTP/2 or HTTP/3 client may split
/// its cookies into several headers, and a server that reads HTTP/1.1 expects one (RFC 9113 section
/// 8.2.3, RFC 9114 section 4.2.1).
pub fn join_cookie_headers(headers: &mut HeaderMap) {
    let lines = headers.get_all(COOKIE).iter().map(HeaderValue::as_bytes);
    let lines = lines.collect::<Vec<_>>();
    if lines.len() < 2 {
        return;
    }
    // The parts are valid header values, so the joined value is valid too.
    if let Ok(joined) = HeaderValue::from_bytes(&join_cookie_parts(&lines)) {
        headers.insert(COOKIE, joined);
    }
}

/// Removes the cookie from the `Cookie` headers, so the upstream server does not receive it.
pub fn remove_cookie(headers: &mut HeaderMap, name: &str) {
    let values = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| without_cookie(value, name))
        .collect::<Vec<_>>();
    headers.remove(COOKIE);
    for value in values {
        headers.append(COOKIE, value);
    }
}

fn join_cookie_parts(parts: &[&[u8]]) -> Vec<u8> {
    let mut joined = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            joined.extend_from_slice(b"; ");
        }
        joined.extend_from_slice(part);
    }
    joined
}

/// Returns the `Cookie` header value without the cookie, or `None` when no cookie is left. A value
/// that does not hold the cookie stays unchanged. A header with non-ASCII bytes in other cookies
/// keeps those cookies intact.
fn without_cookie(value: &HeaderValue, name: &str) -> Option<HeaderValue> {
    let is_named = |part: &&[u8]| {
        split_cookie_pair(part).is_some_and(|(pair_name, _)| pair_name == name.as_bytes())
    };
    let parts = || value.as_bytes().split(|&b| b == b';');
    if !parts().any(|part| is_named(&part)) {
        return Some(value.clone());
    }
    let remaining = parts()
        .filter(|part| !is_named(part))
        .map(trim_ascii)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if remaining.is_empty() {
        return None;
    }
    HeaderValue::from_bytes(&join_cookie_parts(&remaining)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The attack: a route path that a release without the path check stored holds
    /// `;Domain=example.com`, and the cookie of the route goes to the parent domain.
    /// Source: RFC 6265 section 4.1.1, the path value holds no `;` and no control character.
    #[test]
    fn a_stored_route_path_cannot_add_a_cookie_attribute() {
        assert_eq!(path_attribute(""), "/");
        assert_eq!(path_attribute("/api/v1"), "/api/v1");
        assert_eq!(
            path_attribute("/a;Domain=example.com"),
            "/a%3BDomain=example.com"
        );
        assert_eq!(path_attribute("/a b\r\n"), "/a%20b%0D%0A");
    }

    #[test]
    fn a_cookie_is_found_in_every_header_and_removed() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_static("theme=dark; id=abc; flag"));
        headers.append(COOKIE, HeaderValue::from_static("id=def"));
        headers.append(COOKIE, HeaderValue::from_static("lang=tr"));
        let values = cookie_values(&headers, "id").collect::<Vec<_>>();
        assert_eq!(values, ["abc", "def"]);

        remove_cookie(&mut headers, "id");
        assert_eq!(
            headers.get_all(COOKIE).iter().collect::<Vec<_>>(),
            ["theme=dark; flag", "lang=tr"]
        );
        assert_eq!(cookie_values(&headers, "id").next(), None);
    }

    #[test]
    fn non_ascii_cookie_does_not_hide_proxy_cookies() {
        let mut headers = HeaderMap::new();
        let raw = b"user=\xe4\xb8\xad; id=secret-123; flag=\xff";
        headers.append(COOKIE, HeaderValue::from_bytes(raw).unwrap());

        let values = cookie_values(&headers, "id").collect::<Vec<_>>();
        assert_eq!(values, ["secret-123"]);

        remove_cookie(&mut headers, "id");
        let remaining = headers.get(COOKIE).unwrap().as_bytes();
        assert_eq!(remaining, b"user=\xe4\xb8\xad; flag=\xff");
        assert_eq!(cookie_values(&headers, "id").next(), None);
    }
}
