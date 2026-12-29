//! RFC 9110 section 13.2.1: a server ignores the preconditions of a request when its response
//! without them has a status other than 2xx or 412.

use super::{cached_proxy, get, raw, split, status, upstream, values, with_proxies};

const VALIDATORS: &str = "ETag: \"v1\"\r\nCache-Control: max-age=60\r\nContent-Length: 4";

fn missing(_: &str) -> String {
    format!("HTTP/1.1 404 Not Found\r\n{VALIDATORS}\r\n\r\nbody")
}

fn found(_: &str) -> String {
    format!("HTTP/1.1 200 OK\r\n{VALIDATORS}\r\n\r\nbody")
}

#[tokio::test]
async fn a_stored_error_ignores_the_validators_of_the_client() -> anyhow::Result<()> {
    let proxies = vec![
        cached_proxy("missing.test", &upstream(missing).await?),
        cached_proxy("found.test", &upstream(found).await?),
    ];
    with_proxies(proxies, |port| async move {
        for (host, first, second, body) in [
            ("missing.test", "404", "404", "body"),
            ("found.test", "200", "304", ""),
        ] {
            let answer = raw(port.socket_addr(), &get(host, "")).await?;
            assert_eq!(status(&answer), first);
            let request = get(host, "If-None-Match: \"v1\"\r\n");
            let answer = raw(port.socket_addr(), &request).await?;
            assert_eq!(values(&answer, "x-cache"), ["HIT"], "{answer}");
            assert_eq!((status(&answer), split(&answer).1), (second, body));
        }
        Ok(())
    })
    .await
}
