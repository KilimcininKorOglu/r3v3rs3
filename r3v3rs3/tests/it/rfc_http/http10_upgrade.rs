//! RFC 9110 section 7.8: a server ignores `Upgrade` in an HTTP/1.0 request.

use super::{echo, proxy, raw, split, upstream, values, with_proxies};

#[tokio::test]
async fn an_http10_request_is_no_upgrade() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        for (version, expected) in [("1.0", vec![]), ("1.1", vec!["websocket"])] {
            let request = format!(
                "GET / HTTP/{version}\r\n\
                 Host: localhost\r\n\
                 Connection: Upgrade, close\r\n\
                 Upgrade: websocket\r\n\r\n"
            );
            let answer = raw(port.socket_addr(), &request).await?;
            let (_, received) = split(&answer);
            assert!(received.starts_with("GET / "), "{answer}");
            assert_eq!(values(received, "upgrade"), expected, "HTTP/{version}");
        }
        Ok(())
    })
    .await
}
