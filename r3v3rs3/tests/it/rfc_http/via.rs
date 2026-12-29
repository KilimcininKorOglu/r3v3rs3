//! RFC 9110 section 7.6.3: a gateway sends `Via` with the protocol version that it received, and
//! appends its own member to the members of the message.

use super::{
    echo, get, http2_client, proxy, raw, split, upstream, values, with_http3, with_proxies,
};
use crate::common::quic::read_answer;

/// RFC 9110 section 2.5: a major version without minor versions implies the minor version 0.
#[tokio::test]
async fn via_names_http3() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_http3(&upstream, |mut client, url| async move {
        let mut stream = client.get(&url, &[("via", "1.1 edge")]).await?;
        let (_, received) = read_answer(&mut stream).await?;
        assert_eq!(values(&received, "via").join(", "), "1.1 edge, 3.0 r3v3rs3");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn via_names_the_received_protocol_and_keeps_the_earlier_hops() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        let old = "GET / HTTP/1.0\r\nHost: localhost\r\n\r\n".to_string();
        let edge = "Via: 1.1 edge\r\n";
        for (request, expected) in [
            (get("localhost", ""), "1.1 r3v3rs3"),
            (get("localhost", edge), "1.1 edge, 1.1 r3v3rs3"),
            (old, "1.0 r3v3rs3"),
        ] {
            let answer = raw(port.socket_addr(), &request).await?;
            let (_, received) = split(&answer);
            assert_eq!(values(received, "via").join(", "), expected);
        }
        // RFC 9113 section 8.3.1: HTTP/2 has the protocol version "2.0".
        let request = http2_client()?.get(port.http_url("/"));
        let received = request.send().await?.text().await?;
        assert_eq!(values(&received, "via"), ["2.0 r3v3rs3"]);
        Ok(())
    })
    .await
}
