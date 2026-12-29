//! The request target names the host of a request, not the `Host` header (RFC 9112 section 3.2.2
//! and RFC 9113 section 8.3.1).

use super::{echo, http2_client, ok, proxy, raw, split, status, upstream, values, with_proxies};
use r3v3rs3_api::proxy::HttpProxy;
use reqwest::header::HOST;

/// RFC 9112 section 3.2.2: a server ignores the received `Host` of a request in absolute form
/// and uses the host of the target instead. A forwarded request carries that host too.
#[tokio::test]
async fn the_absolute_form_wins_over_the_host_header() -> anyhow::Result<()> {
    let first = upstream(|_| ok("", "first")).await?;
    let second = upstream(echo).await?;
    let second = HttpProxy {
        preserve_host: true,
        ..proxy("b.test", &second)
    };
    with_proxies(
        vec![proxy("localhost", &first), second],
        |port| async move {
            let request =
                "GET http://b.test/who HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
            let answer = raw(port.socket_addr(), request).await?;
            let (_, received) = split(&answer);
            assert_eq!(values(received, "host"), ["b.test"], "{answer}");
            assert_eq!(values(received, "x-forwarded-host"), ["b.test"]);
            Ok(())
        },
    )
    .await
}

/// The same rule for a host that no proxy serves: the proxy of the `Host` header does not answer.
#[tokio::test]
async fn the_absolute_form_of_an_unknown_host_reaches_no_proxy() -> anyhow::Result<()> {
    let first = upstream(|_| ok("", "first")).await?;
    with_proxies(vec![proxy("localhost", &first)], |port| async move {
        let request =
            "GET http://other.test/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        let answer = raw(port.socket_addr(), request).await?;
        assert_ne!(status(&answer), "200", "{answer}");
        assert!(!answer.contains("first"), "{answer}");
        Ok(())
    })
    .await
}

/// RFC 9113 section 8.3.1: a request whose `Host` names another entity than `:authority` is
/// malformed. The two are compared after the normalization of the host.
#[tokio::test]
async fn an_http2_request_with_two_hosts_is_refused() -> anyhow::Result<()> {
    let first = upstream(|_| ok("", "first")).await?;
    let second = upstream(|_| ok("", "second")).await?;
    let proxies = vec![proxy("localhost", &first), proxy("b.test", &second)];
    with_proxies(proxies, |port| async move {
        let client = http2_client()?;
        let number = port.socket_addr().port();
        for (host, expected) in [
            (format!("LOCALHOST:{number}"), 200),
            (format!("b.test:{number}"), 400),
            ("localhost:1".to_string(), 400),
        ] {
            let request = client.get(port.http_url("/")).header(HOST, &host);
            assert_eq!(request.send().await?.status(), expected, "{host}");
        }
        let request = client.get(port.http_url("/"));
        assert_eq!(request.send().await?.text().await?, "first");
        Ok(())
    })
    .await
}
