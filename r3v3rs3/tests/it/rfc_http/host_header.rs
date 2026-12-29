//! RFC 9112 section 3.2: a server answers 400 to an HTTP/1.1 request without `Host`, and to any
//! request with more than one `Host` line or an invalid value.

use super::{ok, proxy, raw, status, upstream, with_proxies};
use r3v3rs3_api::proxy::HttpProxy;

const REFUSED: [&str; 9] = [
    "GET / HTTP/1.1\r\n",
    "GET http://localhost/ HTTP/1.1\r\n",
    "GET / HTTP/1.1\r\nHost: localhost\r\nHost: b.test\r\n",
    "GET / HTTP/1.1\r\nHost: localhost\r\nHost: localhost\r\n",
    "GET / HTTP/1.0\r\nHost: localhost\r\nHost: b.test\r\n",
    "GET / HTTP/1.1\r\nHost: local host/x\r\n",
    "GET / HTTP/1.1\r\nHost: localhost:80x\r\n",
    "GET / HTTP/1.1\r\nHost: user@localhost\r\n",
    "GET / HTTP/1.1\r\nHost: [::1\r\n",
];

/// The grammar of the field is `uri-host [ ":" port ]` (RFC 9110 section 7.2), and the port may
/// be empty (RFC 3986 section 3.2.3). HTTP/1.0 has no rule that requires the field.
const ACCEPTED: [&str; 5] = [
    "GET / HTTP/1.0\r\n",
    "GET / HTTP/1.1\r\nHost: localhost\r\n",
    "GET / HTTP/1.1\r\nHost: my_app.test:8080\r\n",
    "GET / HTTP/1.1\r\nHost: localhost:\r\n",
    "GET / HTTP/1.1\r\nHost: [::1]:8080\r\n",
];

#[tokio::test]
async fn a_request_needs_one_valid_host_header() -> anyhow::Result<()> {
    let upstream = upstream(|_| ok("", "served")).await?;
    // A proxy without a virtual host takes every host, so only the check can refuse a request.
    let any_host = HttpProxy {
        vhosts: vec![],
        ..proxy("localhost", &upstream)
    };
    with_proxies(vec![any_host], |port| async move {
        let refused = REFUSED.map(|head| (head, "400")).into_iter();
        let accepted = ACCEPTED.map(|head| (head, "200"));
        for (head, expected) in refused.chain(accepted) {
            let request = format!("{head}Connection: close\r\n\r\n");
            let answer = raw(port.socket_addr(), &request).await?;
            assert_eq!(status(&answer), expected, "{head:?}: {answer}");
        }
        Ok(())
    })
    .await
}
