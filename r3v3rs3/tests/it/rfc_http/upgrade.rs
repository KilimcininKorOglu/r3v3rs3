//! RFC 9110 sections 7.8 and 15.5.22 and RFC 9113 section 8.6: the change of the protocol of a
//! connection.

use super::{
    ANSWER_TIMEOUT, get, http2_client, proxy, raw, read_head, split, status, upstream, values,
    with_http3, with_proxies,
};
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

fn upgrade_required(_: &str) -> String {
    "HTTP/1.1 426 Upgrade Required\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
     Content-Length: 0\r\n\r\n"
        .into()
}

/// RFC 9110 section 15.5.22: a `426` must name the protocols in `Upgrade`, and section 7.8: the
/// sender of `Upgrade` also names it in `Connection`.
#[tokio::test]
async fn an_upgrade_required_answer_names_the_protocol() -> anyhow::Result<()> {
    let upstream = upstream(upgrade_required).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        // HTTP/2 has no connection fields (RFC 9113 section 8.2.2).
        let http2 = http2_client()?.get(port.http_url("/")).send().await?;
        assert_eq!(http2.status().as_u16(), 426);
        assert!(!http2.headers().contains_key("upgrade"), "{http2:?}");

        let answer = raw(port.socket_addr(), &get("localhost", "")).await?;
        assert_eq!(status(&answer), "426", "{answer}");
        let (head, _) = split(&answer);
        assert_eq!(values(head, "upgrade"), ["websocket"], "{answer}");
        let connection = values(head, "connection").join(",").to_ascii_lowercase();
        assert!(connection.contains("upgrade"), "{answer}");
        Ok(())
    })
    .await
}

/// RFC 9114 section 4.2: an HTTP/3 message has no connection fields.
#[tokio::test]
async fn an_upgrade_required_answer_over_http3_has_no_connection_fields() -> anyhow::Result<()> {
    let upstream = upstream(upgrade_required).await?;
    with_http3(&upstream, |mut client, url| async move {
        let mut stream = client.get(&url, &[]).await?;
        let response = stream.recv_response().await?;
        assert_eq!(response.status(), 426);
        let headers = response.headers();
        assert!(!headers.contains_key("upgrade"), "{headers:?}");
        assert!(!headers.contains_key("connection"), "{headers:?}");
        Ok(())
    })
    .await
}
