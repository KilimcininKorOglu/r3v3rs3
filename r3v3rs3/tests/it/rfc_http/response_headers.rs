//! RFC 9110 section 7.6.1: an intermediary removes the connection headers of a message, and every
//! header that `Connection` names, before it forwards the message. RFC 9111 section 3.1: a cache
//! does not store them.

use super::{cached_proxy, get, ok, proxy, raw, split, status, upstream, values, with_proxies};

const PRIVATE: [&str; 4] = ["x-hop", "keep-alive", "proxy-connection", "upgrade"];

fn reply(_: &str) -> String {
    ok(
        "Connection: X-Hop, Upgrade, close\r\n\
         X-Hop: private\r\n\
         Upgrade: h2c\r\n\
         Keep-Alive: timeout=5\r\n\
         Proxy-Connection: close\r\n\
         X-Kept: yes\r\n\
         Cache-Control: max-age=60\r\n",
        "ok",
    )
}

#[tokio::test]
async fn the_connection_headers_of_the_upstream_stay_on_its_connection() -> anyhow::Result<()> {
    let upstream = upstream(reply).await?;
    let proxies = vec![
        proxy("localhost", &upstream),
        cached_proxy("c.test", &upstream),
    ];
    with_proxies(proxies, |port| async move {
        for (host, cached) in [
            ("localhost", None),
            ("c.test", Some("MISS")),
            ("c.test", Some("HIT")),
        ] {
            let answer = raw(port.socket_addr(), &get(host, "")).await?;
            let (head, body) = split(&answer);
            assert_eq!((status(&answer), body), ("200", "ok"));
            assert_eq!(values(head, "x-cache").first().copied(), cached);
            assert_eq!(values(head, "x-kept"), ["yes"]);
            for name in PRIVATE {
                assert!(values(head, name).is_empty(), "{host} {cached:?}: {head}");
            }
            // r3v3rs3 closes its own connection, as the client asked for.
            assert_eq!(values(head, "connection"), ["close"]);
        }
        Ok(())
    })
    .await
}
