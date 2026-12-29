//! RFC 9110 section 9.3.2: a server must not send content in the response to `HEAD`. Section 8.6:
//! a `Content-Length` in it equals the length of the response to the same `GET`.

use super::{ok, proxy, upstream, with_http3, with_proxies};
use crate::common::{closed_tcp_port, quic::read_answer};
use hyper::http::Method;
use r3v3rs3_api::{
    fixed_response::{FixedResponse, FixedStatus},
    proxy::{CustomErrorPage, HttpProxy, Route},
};
use reqwest::{Client, ClientBuilder, header::CONTENT_LENGTH};
use std::net::SocketAddr;

const HOSTS: [(&str, u16); 3] = [
    ("custom.test", 404),
    ("fixed.test", 200),
    ("dead.test", 502),
];

fn not_found(_: &str) -> String {
    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
}

/// The pages that r3v3rs3 writes itself: a custom page, a fixed response and its error page.
fn proxies(missing: &str, served: &str) -> Vec<HttpProxy> {
    let custom = HttpProxy {
        error_pages: vec![CustomErrorPage {
            status: 404,
            body: "custom page".into(),
        }],
        ..proxy("custom.test", missing)
    };
    let fixed = HttpProxy {
        routes: vec![Route {
            path: "/".into(),
            response: Some(FixedResponse::Status(FixedStatus {
                status: 200,
                body: "fixed".into(),
            })),
            ..Default::default()
        }],
        ..proxy("fixed.test", served)
    };
    let dead = proxy("dead.test", closed_tcp_port().http_url("/").as_str());
    vec![custom, fixed, dead]
}

/// A client that reaches every host of the test at the port of the proxy.
fn client(builder: ClientBuilder, addr: SocketAddr) -> reqwest::Result<Client> {
    HOSTS
        .iter()
        .fold(builder, |builder, (host, _)| builder.resolve(host, addr))
        .build()
}

#[tokio::test]
async fn a_page_of_r3v3rs3_has_no_content_for_head() -> anyhow::Result<()> {
    let served = upstream(|_| ok("", "")).await?;
    let missing = upstream(not_found).await?;
    with_proxies(proxies(&missing, &served), |port| async move {
        let addr = port.socket_addr();
        for client in [
            client(Client::builder(), addr)?,
            client(Client::builder().http2_prior_knowledge(), addr)?,
        ] {
            for (host, expected) in HOSTS {
                check_head(&client, host, expected, addr.port()).await?;
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_http3_error_page_has_no_content_for_head() -> anyhow::Result<()> {
    let dead = closed_tcp_port().http_url("/").to_string();
    with_http3(&dead, |mut client, url| async move {
        let mut stream = client.get(&url, &[]).await?;
        let (status, page) = read_answer(&mut stream).await?;
        assert_eq!(status, 502);
        assert!(!page.is_empty());

        let mut stream = client.request(Method::HEAD, &url, &[]).await?;
        let response = stream.recv_response().await?;
        assert_eq!(response.status(), 502);
        let length = response.headers().get(CONTENT_LENGTH).cloned();
        assert_eq!(length, Some(page.len().into()));
        assert!(stream.recv_data().await?.is_none());
        Ok(())
    })
    .await
}

async fn check_head(client: &Client, host: &str, expected: u16, port: u16) -> anyhow::Result<()> {
    let url = format!("http://{host}:{port}/");
    let page = client.get(&url).send().await?.bytes().await?;
    assert!(!page.is_empty(), "{host}");
    let answer = client.head(&url).send().await?;
    assert_eq!(answer.status(), expected, "{host}");
    let length = answer.headers().get(CONTENT_LENGTH).cloned();
    assert_eq!(length, Some(page.len().into()), "{host}");
    let content = answer.bytes().await?;
    assert!(content.is_empty(), "{host}: {content:?}");
    Ok(())
}
