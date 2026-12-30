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

fn switch(_: &str) -> String {
    "HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n".into()
}

fn upgrade_required(_: &str) -> String {
    "HTTP/1.1 426 Upgrade Required\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
     Content-Length: 0\r\n\r\n"
        .into()
}

/// RFC 9110 section 7.8: a server must not switch to a protocol that the client did not name, and
/// RFC 9113 section 8.6: HTTP/2 has no `101`. Such an answer of the upstream server is invalid, so
/// the gateway answers `502` (RFC 9110 section 15.6.3).
#[tokio::test]
async fn a_switch_that_the_client_did_not_ask_for_is_a_bad_gateway() -> anyhow::Result<()> {
    let upstream = upstream(switch).await?;
    with_proxies(vec![proxy("localhost", &upstream)], |port| async move {
        let answer = raw(port.socket_addr(), &get("localhost", "")).await?;
        assert_eq!(status(&answer), "502", "HTTP/1.1: {answer}");
        let http2 = http2_client()?.get(port.http_url("/")).send().await?;
        assert_eq!(http2.status().as_u16(), 502, "HTTP/2");
        Ok(())
    })
    .await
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

/// The head that the upstream server received and all bytes after it.
type Received = JoinHandle<anyhow::Result<(String, String)>>;

/// An upstream server that switches the protocol of one connection.
async fn tunnel_upstream() -> anyhow::Result<(SocketAddr, Received)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let head = read_head(&mut stream).await?.unwrap_or_default();
        stream.write_all(switch("").as_bytes()).await?;
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).await?;
        Ok((head, String::from_utf8(rest)?))
    });
    Ok((addr, task))
}

/// Sends an upgrade request with the content `hello` and waits for the switch of the protocol.
async fn open_tunnel(addr: SocketAddr) -> anyhow::Result<TcpStream> {
    let mut client = TcpStream::connect(addr).await?;
    let request = "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\n\
                   Upgrade: websocket\r\nContent-Length: 5\r\n\r\nhello";
    client.write_all(request.as_bytes()).await?;
    let head = tokio::time::timeout(ANSWER_TIMEOUT, read_head(&mut client)).await??;
    assert_eq!(status(&head.unwrap_or_default()), "101");
    Ok(client)
}

/// RFC 9110 section 7.8: a client sends the whole content of the request before it uses the new
/// protocol, so the upstream server reads the content first and the tunnel bytes after it. A
/// gateway that promises a content and does not send it makes the server read the first tunnel
/// bytes as content (request smuggling, RFC 9112 section 11.2).
#[tokio::test]
async fn the_content_of_an_upgrade_request_reaches_the_upstream() -> anyhow::Result<()> {
    let (addr, upstream) = tunnel_upstream().await?;
    let url = format!("http://{addr}/");
    with_proxies(vec![proxy("localhost", &url)], |port| async move {
        let mut client = open_tunnel(port.socket_addr()).await?;
        client.write_all(b"TUNNEL").await?;
        client.shutdown().await?;
        let (head, rest) = tokio::time::timeout(ANSWER_TIMEOUT, upstream).await???;
        assert_eq!(values(&head, "content-length"), ["5"], "{head}");
        assert_eq!(rest, "helloTUNNEL", "{head}");
        Ok(())
    })
    .await
}
