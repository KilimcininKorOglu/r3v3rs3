//! RFC 9111 section 4.1: a stored response with `Vary` answers only a request whose named fields
//! match. Several lines of a field match one line with the same values in the same order.

use super::{cached_proxy, get, ok, raw, upstream, values, with_proxies};

fn reply(_: &str) -> String {
    ok("Vary: X-Lang\r\nCache-Control: max-age=60\r\n", "ok")
}

#[tokio::test]
async fn every_line_of_a_varying_header_selects_the_response() -> anyhow::Result<()> {
    let upstream = upstream(reply).await?;
    with_proxies(
        vec![cached_proxy("localhost", &upstream)],
        |port| async move {
            for (headers, expected) in [
                ("X-Lang: en\r\nX-Lang: tr\r\n", "MISS"),
                ("X-Lang: en\r\nX-Lang: tr\r\n", "HIT"),
                ("X-Lang: en, tr\r\n", "HIT"),
                ("X-Lang: en\r\nX-Lang: de\r\n", "MISS"),
            ] {
                let answer = raw(port.socket_addr(), &get("localhost", headers)).await?;
                assert_eq!(values(&answer, "x-cache"), [expected], "{headers:?}");
            }
            Ok(())
        },
    )
    .await
}
