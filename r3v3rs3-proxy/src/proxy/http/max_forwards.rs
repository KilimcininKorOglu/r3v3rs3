//! Limits the hops of an `OPTIONS` or `TRACE` request (RFC 9110 section 7.6.2).

use bytes::Bytes;
use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode,
    header::{HeaderMap, HeaderValue, MAX_FORWARDS},
};

/// Counts this server as one hop of the request. Returns the answer when the request may not go
/// further. Another method and an invalid value leave the request unchanged.
pub fn count_hop<B>(req: &mut Request<B>) -> Option<Response<Full<Bytes>>> {
    if ![Method::OPTIONS, Method::TRACE].contains(req.method()) {
        return None;
    }
    let hops = hops_left(req.headers())?;
    let Some(hops) = hops.checked_sub(1) else {
        return Some(last_answer(req.method()));
    };
    req.headers_mut()
        .insert(MAX_FORWARDS, HeaderValue::from(hops));
    None
}

/// `Max-Forwards = 1*DIGIT`. A number that is too large counts as the largest one.
fn hops_left(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(MAX_FORWARDS)?.to_str().ok()?;
    let is_number = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| value.parse().unwrap_or(u64::MAX))
}

/// The answer of the last recipient. A reflected `TRACE` request would show the credentials of the
/// visitor to a script, so r3v3rs3 does not implement that method.
fn last_answer(method: &Method) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::new()));
    if *method == Method::TRACE {
        *res.status_mut() = StatusCode::NOT_IMPLEMENTED;
    }
    res
}
