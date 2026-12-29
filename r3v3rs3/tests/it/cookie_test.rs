//! The `Cookie` lines that a server behind the proxy receives.
//!
//! Source: RFC 9113 section 8.2.3 and RFC 9114 section 4.2.1. A client may split its cookies into
//! several `cookie` lines, and they must be joined with `"; "` into one value before they pass
//! into a context that is not HTTP/2 or HTTP/3. RFC 6265 section 5.4 allows an HTTP/1.1 client only
//! one line.

use axum::Router;
use r3v3rs3_api::{
    policy::{AuthPolicy, ForwardAuth},
    proxy::HttpProxy,
    tls::ClientAuthMode,
};
use reqwest::{
    StatusCode,
    header::{COOKIE, HeaderMap, HeaderValue},
};
use std::time::Duration;

use crate::common;
use common::{
    TestStorage, alloc_tcp_port, alloc_udp_port, http_port_entry, http_proxy_entry, http_route,
    pki::{Pki, tls_port},
    quic::{h3_get, quic_endpoint, wait_for_quic},
    serve_http_upstream, with_server,
};

const AUTH_COOKIES: &str = "x-auth-cookies";

/// The `Cookie` lines of a request with `|` between two lines.
fn cookie_lines(headers: &HeaderMap) -> String {
    let lines = headers.get_all(COOKIE).iter();
    lines
        .map(|line| line.as_bytes().escape_ascii().to_string())
        .collect::<Vec<_>>()
        .join("|")
}

/// Answers with the `Cookie` lines in the body and in a header.
fn cookie_echo() -> Router {
    Router::new().fallback(async |headers: HeaderMap| {
        let lines = cookie_lines(&headers);
        ([(AUTH_COOKIES, lines.clone())], lines)
    })
}

fn proxy(upstream: &str) -> HttpProxy {
    HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        upgrade_insecure: false,
        ..Default::default()
    }
}

/// The lines that the client sends, and the lines that the server must receive.
const CASES: [(&[&[u8]], &str); 4] = [
    (&[b"a=1", b"b=2"], "a=1; b=2"),
    (&[b"a=1; b=2", b"c=\xe4", b"d=4"], "a=1; b=2; c=\\xe4; d=4"),
    (&[b"a=1;b=2"], "a=1;b=2"),
    (&[], ""),
];

#[tokio::test]
async fn an_http1_upstream_receives_one_cookie_line() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let upstream = serve_http_upstream(cookie_echo()).await?;
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("cookie", &port)])
        .proxies(vec![http_proxy_entry(
            "cookiep",
            "cookie",
            proxy(upstream.as_str()),
        )])
        .build();
    with_server(config, |_| async move {
        let http1 = reqwest::Client::new();
        let http2 = reqwest::Client::builder().http2_prior_knowledge().build()?;
        for client in [&http2, &http1] {
            for (sent, expected) in CASES {
                let mut req = client.get(port.http_url("/"));
                for line in sent {
                    req = req.header(COOKIE, HeaderValue::from_bytes(line)?);
                }
                assert_eq!(req.send().await?.text().await?, expected);
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_cookie_lines_of_an_http3_request_are_joined() -> anyhow::Result<()> {
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let upstream = serve_http_upstream(cookie_echo()).await?;
    let listen = port.multiaddr_quic_https();
    let config = TestStorage::builder()
        .ports(vec![tls_port("h3", listen, ClientAuthMode::Off, vec![])])
        .proxies(vec![http_proxy_entry(
            "proxy",
            "h3",
            proxy(upstream.as_str()),
        )])
        .certs(pki.certs())
        .build();
    with_server(config, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let url = port.https_url("/").to_string();
        let cookies = [("cookie", "a=1"), ("cookie", "b=2")];
        let answer = h3_get(&endpoint, addr, "localhost", &url, &cookies).await?;
        assert_eq!(answer, (StatusCode::OK, "a=1; b=2".to_string()));
        Ok(())
    })
    .await
}

/// The proxy sends the cookies of the client to the auth service over a connection of its own.
#[tokio::test]
async fn a_forward_auth_service_receives_one_cookie_line() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let auth = serve_http_upstream(cookie_echo()).await?;
    let app = Router::new().fallback(async |headers: HeaderMap| {
        String::from_utf8_lossy(headers[AUTH_COOKIES].as_bytes()).into_owned()
    });
    let upstream = serve_http_upstream(app).await?;
    let proxy = HttpProxy {
        auth: AuthPolicy::Forward(Box::new(ForwardAuth {
            url: auth.as_str().parse()?,
            response_headers: vec![AUTH_COOKIES.into()],
            timeout: Duration::from_secs(5),
        })),
        ..proxy(upstream.as_str())
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("fwd", &port)])
        .proxies(vec![http_proxy_entry("fwdp", "fwd", proxy)])
        .build();
    with_server(config, |_| async move {
        let client = reqwest::Client::builder().http2_prior_knowledge().build()?;
        let req = client.get(port.http_url("/"));
        let res = req.header(COOKIE, "a=1").header(COOKIE, "b=2").send();
        assert_eq!(res.await?.text().await?, "a=1; b=2");
        Ok(())
    })
    .await
}
