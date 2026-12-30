//! The mandatory rules of RFC 9110, 9111, 9112, 9113 and 9114 for a gateway (RFC 9110 section
//! 3.7), one file per rule. Each test names the section that its expected values come from.
//!
//! The client and the upstream server write raw bytes where a library would correct the message.

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, alloc_udp_port, http_port_entry, http_proxy_entry,
    http_route,
    pki::{Pki, tls_port},
    quic::{H3Client, quic_endpoint, wait_for_quic},
    with_server,
};
use r3v3rs3_api::{cache::CacheConfig, proxy::HttpProxy, tls::ClientAuthMode};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

mod cached_error;
mod challenge;
mod connection_reuse;
mod error_page_body;
mod head;
mod host_header;
mod http10_upgrade;
mod http3_date;
mod http3_malformed;
mod max_forwards;
mod options_asterisk;
mod response_delay;
mod response_headers;
mod revalidation_age;
mod target;
mod te;
mod upgrade;
mod vary;
mod via;

/// The longest time that one answer may take.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds the whole answer of the upstream server from the request head.
type Reply = fn(&str) -> String;

/// A `200` answer with the body and further header lines, each with its line end.
fn ok(headers: &str, body: &str) -> String {
    let len = body.len();
    format!("HTTP/1.1 200 OK\r\n{headers}Content-Length: {len}\r\n\r\n{body}")
}

/// Answers with the request head that the upstream server received.
fn echo(head: &str) -> String {
    ok("", head)
}

async fn read_head(stream: &mut TcpStream) -> anyhow::Result<Option<String>> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        if stream.read(&mut byte).await? == 0 {
            return Ok(None);
        }
        head.push(byte[0]);
    }
    Ok(Some(String::from_utf8(head)?))
}

async fn serve(mut stream: TcpStream, delay: Duration, reply: Reply) -> anyhow::Result<()> {
    if let Some(head) = read_head(&mut stream).await? {
        tokio::time::sleep(delay).await;
        stream.write_all(reply(&head).as_bytes()).await?;
        stream.shutdown().await?;
    }
    Ok(())
}

/// Starts an upstream server that answers one request per connection, and returns its URL.
async fn slow_upstream(delay: Duration, reply: Reply) -> anyhow::Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Err(err) = serve(stream, delay, reply).await {
                    eprintln!("the upstream server failed: {err:#}");
                }
            });
        }
    });
    Ok(format!("http://{addr}/"))
}

async fn upstream(reply: Reply) -> anyhow::Result<String> {
    slow_upstream(Duration::ZERO, reply).await
}

/// A proxy for one host with one server.
fn proxy(host: &str, upstream: &str) -> HttpProxy {
    HttpProxy {
        vhosts: vec![host.parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        upgrade_insecure: false,
        ..Default::default()
    }
}

fn cached_proxy(host: &str, upstream: &str) -> HttpProxy {
    HttpProxy {
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..proxy(host, upstream)
    }
}

/// Runs the test against a server with the proxies on one plain HTTP port.
async fn with_proxies<F, O>(proxies: Vec<HttpProxy>, test: F) -> anyhow::Result<()>
where
    F: FnOnce(TestPort) -> O,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let port = alloc_tcp_port().await?;
    let proxies = proxies.into_iter().enumerate();
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("rfc", &port)])
        .proxies(
            proxies
                .map(|(index, proxy)| http_proxy_entry(&format!("p{index}"), "rfc", proxy))
                .collect(),
        )
        .build();
    with_server(config, |_| test(port)).await
}

/// Runs the test with an HTTP/3 connection to a proxy for `localhost`.
async fn with_http3<F, O>(upstream: &str, test: F) -> anyhow::Result<()>
where
    F: FnOnce(H3Client, String) -> O + Send + 'static,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let listen = port.multiaddr_quic_https();
    let config = TestStorage::builder()
        .ports(vec![tls_port("h3", listen, ClientAuthMode::Off, vec![])])
        .proxies(vec![http_proxy_entry(
            "p",
            "h3",
            proxy("localhost", upstream),
        )])
        .certs(pki.certs())
        .build();
    with_server(config, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let client = H3Client::connect(&endpoint, addr, "localhost").await?;
        test(client, port.https_url("/").to_string()).await
    })
    .await
}

/// Sends the bytes and reads the answer until the server closes the connection.
async fn raw(addr: SocketAddr, request: &str) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut answer = Vec::new();
    tokio::time::timeout(ANSWER_TIMEOUT, stream.read_to_end(&mut answer)).await??;
    Ok(String::from_utf8(answer)?)
}

/// An HTTP/1.1 `GET` that closes the connection, with further header lines.
fn get(host: &str, headers: &str) -> String {
    format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n")
}

/// The status code of a raw answer.
fn status(answer: &str) -> &str {
    answer.split(' ').nth(1).unwrap_or_default()
}

/// The head and the body of a raw answer.
fn split(answer: &str) -> (&str, &str) {
    answer.split_once("\r\n\r\n").unwrap_or((answer, ""))
}

/// The values of a header field in a raw message head, one for each line.
fn values<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(field, _)| field.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
        .collect()
}

fn http2_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder().http2_prior_knowledge().build()
}
