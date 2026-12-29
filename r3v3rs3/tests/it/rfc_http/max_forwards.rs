//! RFC 9110 section 7.6.2: an intermediary answers an `OPTIONS` or `TRACE` request with
//! `Max-Forwards: 0` itself, and forwards any other value less one.

use super::{echo, http2_client, proxy, raw, split, status, upstream, values, with_proxies};
use hyper::http::Method;

fn request(method: &str, value: &str) -> String {
    format!(
        "{method} / HTTP/1.1\r\n\
         Host: localhost\r\n\
         Connection: close\r\n\
         Max-Forwards: {value}\r\n\r\n"
    )
}

#[tokio::test]
async fn max_forwards_limits_the_hops_of_a_request() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        let addr = port.socket_addr();
        for method in ["OPTIONS", "TRACE"] {
            for (sent, expected) in [("5", "4"), ("1", "0")] {
                let answer = raw(addr, &request(method, sent)).await?;
                let (_, received) = split(&answer);
                assert_eq!(values(received, "max-forwards"), [expected], "{method}");
            }
        }
        // The upstream server sends every request head back, so an empty body means that the
        // request did not reach it. r3v3rs3 does not reflect a TRACE request, because the
        // reflection would show the credentials of a visitor to a script. RFC 9110 section 9.1:
        // 501 is the answer to a method that the server does not implement.
        for (method, expected) in [("OPTIONS", "200"), ("TRACE", "501")] {
            let answer = raw(addr, &request(method, "0")).await?;
            assert_eq!((status(&answer), split(&answer).1), (expected, ""));
        }
        // Any other method ignores the field.
        let answer = raw(addr, &request("GET", "0")).await?;
        let (_, received) = split(&answer);
        assert_eq!(values(received, "max-forwards"), ["0"], "{answer}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn max_forwards_limits_the_hops_of_an_http2_request() -> anyhow::Result<()> {
    let upstream = upstream(echo).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        let options = http2_client()?.request(Method::OPTIONS, port.http_url("/"));
        let answer = options.header("max-forwards", "0").send().await?;
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.text().await?, "");
        Ok(())
    })
    .await
}
