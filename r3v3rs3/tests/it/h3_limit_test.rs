use futures::FutureExt;
use h3_quinn::quinn;
use r3v3rs3::certs::Cert;
use r3v3rs3_api::app::{AppConfig, Http3Limits};
use r3v3rs3_api::proxy::HttpProxy;
use r3v3rs3_api::tls::ClientAuthMode;
use reqwest::StatusCode;
use std::{net::SocketAddr, time::Duration};

use crate::common;
use common::{
    TestPort, TestStorage, alloc_udp_port, http_proxy_entry, http_route,
    pki::{Pki, start_echo_upstream, tls_port},
    quic::{h3_get, quic_endpoint, wait_for_quic},
    with_server,
};

/// More streams than any limit of these tests, so a missing limit ends the count.
const MANY: usize = 200;

/// The settings of the server and one QUIC port, whose options hold `limits`.
fn limited_storage(
    pki: &Pki,
    port: &TestPort,
    upstream: &TestPort,
    global: Http3Limits,
    limits: Option<Http3Limits>,
) -> TestStorage {
    let mut entry = tls_port(
        "h3",
        port.multiaddr_quic_https(),
        ClientAuthMode::Off,
        vec![],
    );
    entry.port.opts.http3_limits = limits;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream.http_url("/").as_str(), None)],
        ..Default::default()
    };
    TestStorage::builder()
        .config(AppConfig {
            http3: global,
            ..Default::default()
        })
        .ports(vec![entry])
        .proxies(vec![http_proxy_entry("proxy", "h3", proxy)])
        .certs(pki.certs())
        .build()
}

/// The request streams and the control streams that the server lets a client hold open at once.
/// quinn gives a stream at the first poll while the peer allows one more.
fn stream_budget(conn: &quinn::Connection) -> anyhow::Result<(usize, usize)> {
    let (mut bidi, mut uni) = (Vec::new(), Vec::new());
    while bidi.len() < MANY {
        let Some(stream) = conn.open_bi().now_or_never() else {
            break;
        };
        bidi.push(stream?);
    }
    while uni.len() < MANY {
        let Some(stream) = conn.open_uni().now_or_never() else {
            break;
        };
        uni.push(stream?);
    }
    Ok((bidi.len(), uni.len()))
}

/// Returns the stream budget of a new connection to the port. An HTTP/3 request must succeed with
/// the same limits.
async fn budget_of_port(
    root: &Cert,
    addr: SocketAddr,
    url: &str,
) -> anyhow::Result<(usize, usize)> {
    let endpoint = quic_endpoint(root, None)?;
    wait_for_quic(&endpoint, addr, "localhost").await?;
    let conn = endpoint.connect(addr, "localhost")?.await?;
    let budget = stream_budget(&conn)?;
    let request = h3_get(&endpoint, addr, "localhost", url, &[]);
    let (status, _) = tokio::time::timeout(Duration::from_secs(10), request).await??;
    assert_eq!(status, StatusCode::OK);
    Ok(budget)
}

/// Starts the server with the limits and returns the stream budget of a connection.
async fn budget_with(
    global: Http3Limits,
    limits: Option<Http3Limits>,
) -> anyhow::Result<(usize, usize)> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let port = alloc_udp_port().await?;
    let addr = port.socket_addr();
    let url = port.https_url("/").to_string();
    let storage = limited_storage(&pki, &port, &upstream, global, limits);
    let (send, recv) = tokio::sync::oneshot::channel();

    with_server(storage, |_| async move {
        send.send(budget_of_port(&pki.root, addr, &url).await?)
            .map_err(|_| anyhow::anyhow!("the test ended before the server"))
    })
    .await?;
    Ok(recv.await?)
}

fn limits(bidi: u32, uni: u32) -> Http3Limits {
    Http3Limits {
        max_concurrent_bidi_streams: bidi,
        max_concurrent_uni_streams: uni,
    }
}

/// The limit bounds the streams that a client holds open (RFC 9000 section 4.6), so a flood of
/// open streams stops at the value that the administrator set for the server.
#[tokio::test]
async fn the_http3_limits_of_the_server_bound_the_streams_of_a_client() -> anyhow::Result<()> {
    assert_eq!(budget_with(limits(7, 5), None).await?, (7, 5));
    Ok(())
}

/// The limits of a port replace the limits of the server, also when they allow more.
#[tokio::test]
async fn the_http3_limits_of_a_port_replace_the_limits_of_the_server() -> anyhow::Result<()> {
    let budget = budget_with(limits(7, 5), Some(limits(11, 6))).await?;
    assert_eq!(budget, (11, 6));
    Ok(())
}

/// A server must let the client create at least three unidirectional streams (RFC 9114 section
/// 6.2), so a lower setting must not stop HTTP/3.
#[tokio::test]
async fn http3_works_with_the_lowest_stream_limits() -> anyhow::Result<()> {
    assert_eq!(budget_with(limits(1, 1), None).await?, (1, 3));
    Ok(())
}
