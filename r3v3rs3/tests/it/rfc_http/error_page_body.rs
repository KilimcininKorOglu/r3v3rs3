//! RFC 9112 section 6.2: a sender must not send `Content-Length` in a message that contains
//! `Transfer-Encoding`. A custom error page replaces a chunked body by one with a known length.

use super::{get, proxy, raw, split, upstream, values, with_proxies};
use r3v3rs3_api::proxy::{CustomErrorPage, HttpProxy};

fn chunked_not_found(_: &str) -> String {
    "HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ngone\r\n0\r\n\r\n".into()
}

#[tokio::test]
async fn an_error_page_replaces_a_chunked_answer() -> anyhow::Result<()> {
    const PAGE: &str = "custom page";
    let upstream = upstream(chunked_not_found).await?;
    let pages = HttpProxy {
        error_pages: vec![CustomErrorPage {
            status: 404,
            body: PAGE.into(),
        }],
        ..proxy("localhost", &upstream)
    };
    with_proxies(vec![pages], |port| async move {
        let answer = raw(port.socket_addr(), &get("localhost", "")).await?;
        let (head, body) = split(&answer);
        assert_eq!(body, PAGE, "{answer}");
        assert_eq!(values(head, "content-length"), [PAGE.len().to_string()]);
        assert!(values(head, "transfer-encoding").is_empty(), "{head}");
        Ok(())
    })
    .await
}
