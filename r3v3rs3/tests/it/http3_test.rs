use anyhow::Context as _;
use axum::{Router, routing::get};
use h3::error::{Code, StreamError};
use h3_quinn::quinn;
use r3v3rs3::certs::Cert;
use r3v3rs3::server::{ServerChannels, rpc::ports::ResetPort};
use r3v3rs3_api::{
    header_rules::{HeaderRule, HeaderRules},
    port::PortEntry,
    proxy::HttpProxy,
    tls::ClientAuthMode,
};
use reqwest::{StatusCode, header::HeaderMap};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::Notify,
    task::JoinHandle,
};
use tokio_rustls::rustls::{
    client::{ClientSessionMemoryCache, ClientSessionStore, Resumption},
    pki_types::ServerName,
};
use url::Url;

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, alloc_udp_port, http_proxy_entry, http_route,
    pki::{Pki, foreign_client_cert, start_echo_upstream, tls_port},
    quic::{
        H3Client, H3Stream, client_tls, h3_get, quic_endpoint, quic_endpoint_with, read_answer,
        wait_for_quic,
    },
    serve_http_upstream, with_server,
};

/// The longest wait for an event that comes at once, less than the QUIC idle timeout of 30 s,
/// which also closes a connection.
const LIMIT: Duration = Duration::from_secs(5);

/// A QUIC port with an HTTP proxy that copies the client certificate into request headers.
fn h3_storage(
    pki: &Pki,
    mode: ClientAuthMode,
    proxy_port: &TestPort,
    upstream: &TestPort,
) -> TestStorage {
    let roots = match mode {
        ClientAuthMode::Off => vec![],
        _ => vec![pki.root.id],
    };
    let entry = tls_port("h3", proxy_port.multiaddr_quic_https(), mode, roots);
    h3_storage_with(pki, entry, upstream.http_url("/").as_str())
}

/// The proxy of [`h3_storage`] on the port `h3` that `entry` describes.
fn h3_storage_with(pki: &Pki, entry: PortEntry, upstream: &str) -> TestStorage {
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        headers: HeaderRules {
            request: vec![
                HeaderRule::parse_line("set X-Client-Cert: {client_cert_subject}").unwrap(),
                HeaderRule::parse_line("set X-Client-Cert-Fingerprint: {client_cert_fingerprint}")
                    .unwrap(),
            ],
            response: vec![],
        },
        ..Default::default()
    };
    TestStorage::builder()
        .ports(vec![entry])
        .proxies(vec![http_proxy_entry("proxy", "h3", proxy)])
        .certs(pki.certs())
        .build()
}

/// Starts a QUIC port in the mode and checks it with a client without a certificate, a client with
/// a certificate of another root and a client with a valid certificate. The client sends a forged
/// `X-Client-Cert` header, which the header rule must replace.
async fn check_h3_client_auth(mode: ClientAuthMode) -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let proxy_port = alloc_udp_port().await?;
    let addr = proxy_port.socket_addr();
    let storage = h3_storage(&pki, mode, &proxy_port, &upstream);
    let url = proxy_port.https_url("/").to_string();
    let expected = format!("CN=client.example.com|{}", pki.client.fingerprint);

    with_server(storage, |_| async move {
        let get = async |identity: Option<&Cert>| {
            let endpoint = quic_endpoint(&pki.root, identity)?;
            let (status, body) = h3_get(
                &endpoint,
                addr,
                "localhost",
                &url,
                &[("x-client-cert", "CN=forged")],
            )
            .await?;
            anyhow::Ok((status, body))
        };

        // The valid client also proves the port listens, so it runs first.
        let valid = quic_endpoint(&pki.root, Some(&pki.client))?;
        wait_for_quic(&valid, addr, "localhost").await?;
        let (status, body) = get(Some(&pki.client)).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, expected);

        let anonymous = get(None).await;
        match mode {
            ClientAuthMode::Required => assert!(anonymous.is_err(), "{anonymous:?}"),
            _ => assert_eq!(anonymous?.1, "|"),
        }

        // Both modes reject a certificate that the selected root certificates do not verify.
        let foreign = foreign_client_cert();
        let result = get(Some(&foreign)).await;
        assert!(result.is_err(), "a certificate of another root: {result:?}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http3_serves_a_request() -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let proxy_port = alloc_udp_port().await?;
    let addr = proxy_port.socket_addr();
    let storage = h3_storage(&pki, ClientAuthMode::Off, &proxy_port, &upstream);
    let url = proxy_port.https_url("/").to_string();

    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let (status, body) = h3_get(&endpoint, addr, "localhost", &url, &[]).await?;
        assert_eq!(status, StatusCode::OK);
        // No client certificate, so both header rules write an empty value.
        assert_eq!(body, "|");
        Ok(())
    })
    .await
}

/// An HTTP/3 port with a cache in front of an upstream server that answers with the number of its
/// requests.
async fn cached_h3_storage(pki: &Pki, port: &TestPort) -> anyhow::Result<TestStorage> {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().fallback(move || {
        let number = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        async move { ([("cache-control", "max-age=60")], number.to_string()) }
    });
    let upstream = serve_http_upstream(app).await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        cache: r3v3rs3_api::cache::CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let listen = port.multiaddr_quic_https();
    Ok(TestStorage::builder()
        .ports(vec![tls_port("h3", listen, ClientAuthMode::Off, vec![])])
        .proxies(vec![http_proxy_entry("proxy", "h3", proxy)])
        .certs(pki.certs())
        .build())
}

/// Source: RFC 9114 section 4.1. An HTTP/3 request can carry content that no header announces, so
/// only the stream tells whether a GET has a body. A plain GET uses the cache, and a GET with a
/// body does not, because the cache key does not hold the body.
#[tokio::test]
async fn an_http3_get_uses_the_cache_only_without_a_body() -> anyhow::Result<()> {
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let storage = cached_h3_storage(&pki, &port).await?;
    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let mut client = H3Client::connect(&endpoint, addr, "localhost").await?;
        let url = port.https_url("/").to_string();
        for (with_body, expected) in [(false, "1"), (false, "1"), (true, "2"), (false, "1")] {
            let answer = get_maybe_with_body(&mut client, &url, with_body).await?;
            assert_eq!(answer, (StatusCode::OK, expected.to_string()));
        }
        Ok(())
    })
    .await
}

async fn get_maybe_with_body(
    client: &mut H3Client,
    url: &str,
    with_body: bool,
) -> anyhow::Result<(StatusCode, String)> {
    let mut stream = if with_body {
        client.get_with_body(url, b"evil").await?
    } else {
        client.get(url, &[]).await?
    };
    read_answer(&mut stream).await
}

/// Waits until the client holds a session ticket of the server, which 0-RTT needs. The ticket
/// arrives after the handshake.
async fn wait_for_ticket(tickets: &ClientSessionMemoryCache) -> anyhow::Result<()> {
    let name = ServerName::try_from("localhost")?;
    for _ in 0..50 {
        if let Some(ticket) = tickets.take_tls13_ticket(&name) {
            tickets.insert_tls13_ticket(name, ticket);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the server sent no session ticket")
}

/// Connects with the session ticket of the client and returns whether the server took the early
/// data.
async fn resume_with_early_data(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
) -> anyhow::Result<bool> {
    match endpoint.connect(addr, "localhost")?.into_0rtt() {
        Ok((_conn, accepted)) => Ok(accepted.await),
        // The ticket of the server allows no early data.
        Err(connecting) => {
            connecting.await?;
            Ok(false)
        }
    }
}

/// Gets a session ticket from the port, resumes the session with 0-RTT on and returns whether the
/// server took the early data. A request must succeed after that in both cases.
async fn port_takes_early_data(root: &Cert, addr: SocketAddr, url: &str) -> anyhow::Result<bool> {
    let tickets = Arc::new(ClientSessionMemoryCache::new(8));
    let mut tls = client_tls(root, None)?;
    tls.enable_early_data = true;
    tls.resumption = Resumption::store(tickets.clone());
    let endpoint = quic_endpoint_with(tls)?;
    wait_for_quic(&endpoint, addr, "localhost").await?;
    // The ticket arrives after the handshake, so the first connection stays open until then.
    let first = endpoint.connect(addr, "localhost")?.await?;
    wait_for_ticket(&tickets).await?;
    drop(first);

    let taken = resume_with_early_data(&endpoint, addr).await?;
    let (status, _) = h3_get(&endpoint, addr, "localhost", url, &[]).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(taken)
}

/// Starts an HTTP/3 port with the `early_data` setting and returns whether it took early data.
async fn server_takes_early_data(early_data: bool) -> anyhow::Result<bool> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let port = alloc_udp_port().await?;
    let addr = port.socket_addr();
    let url = port.https_url("/").to_string();
    let listen = port.multiaddr_quic_https();
    let mut entry = tls_port("h3", listen, ClientAuthMode::Off, vec![]);
    if let Some(tls) = &mut entry.port.opts.tls_termination {
        tls.early_data = early_data;
    }
    let storage = h3_storage_with(&pki, entry, upstream.http_url("/").as_str());
    let (send, recv) = tokio::sync::oneshot::channel();

    with_server(storage, |_| async move {
        send.send(port_takes_early_data(&pki.root, addr, &url).await?)
            .map_err(|_| anyhow::anyhow!("the test ended before the server"))
    })
    .await?;
    Ok(recv.await?)
}

/// An attacker can replay early data (RFC 8446 section 8). A server that cannot tell the early
/// requests apart cannot refuse the unsafe ones (RFC 8470 section 5.2), so it must take no early
/// data. The HTTP/3 stack does not report which requests were early.
#[tokio::test]
async fn an_http3_port_takes_no_early_data() -> anyhow::Result<()> {
    assert!(!server_takes_early_data(false).await?);
    assert!(!server_takes_early_data(true).await?);
    Ok(())
}

/// Signals when it is dropped, so a test sees the end of a request handler.
struct SignalOnDrop(Arc<Notify>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// An upstream server that answers `ok` to `/fast` and never answers a request of `/slow`.
struct SlowUpstream {
    url: Url,
    started: Arc<Notify>,
    /// The upstream server saw the end of the request.
    ended: Arc<Notify>,
}

impl SlowUpstream {
    async fn start() -> anyhow::Result<Self> {
        let (started, ended) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (on_start, on_end) = (started.clone(), ended.clone());
        let slow = move || {
            let guard = SignalOnDrop(on_end.clone());
            on_start.notify_one();
            async move {
                let _guard = guard;
                std::future::pending::<&'static str>().await
            }
        };
        let app = Router::new()
            .route("/fast", get(|| async { "ok" }))
            .route("/slow", get(slow));
        Ok(Self {
            url: serve_http_upstream(app).await?,
            started,
            ended,
        })
    }

    /// Sends a request of `/slow` through the port and returns once the upstream server has it.
    async fn begin_request(
        &self,
        endpoint: &quinn::Endpoint,
        port: &TestPort,
    ) -> anyhow::Result<(H3Client, H3Stream)> {
        let addr = port.socket_addr();
        wait_for_quic(endpoint, addr, "localhost").await?;
        let mut client = H3Client::connect(endpoint, addr, "localhost").await?;
        let request = client.get(port.https_url("/slow").as_str(), &[]).await?;
        tokio::time::timeout(LIMIT, self.started.notified())
            .await
            .context("the request did not reach the upstream server")?;
        Ok((client, request))
    }
}

/// The storage of an HTTP/3 port without client authentication.
fn open_h3_storage(pki: &Pki, port: &TestPort, upstream: &Url) -> TestStorage {
    let listen = port.multiaddr_quic_https();
    let entry = tls_port("h3", listen, ClientAuthMode::Off, vec![]);
    h3_storage_with(pki, entry, upstream.as_str())
}

/// A client must not hold an upstream server with requests that it left: it could open and close
/// connections until the upstream server has no capacity for the other clients. So the end of the
/// connection ends its requests.
#[tokio::test]
async fn a_closed_http3_connection_ends_its_upstream_requests() -> anyhow::Result<()> {
    let upstream = SlowUpstream::start().await?;
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let storage = open_h3_storage(&pki, &port, &upstream.url);

    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let (client, _running) = upstream.begin_request(&endpoint, &port).await?;

        client.quic.close(0u32.into(), b"");
        tokio::time::timeout(LIMIT, upstream.ended.notified())
            .await
            .context("the upstream request goes on without its client")?;
        Ok(())
    })
    .await
}

async fn reset_port(channels: &mut ServerChannels, id: &str) -> anyhow::Result<()> {
    common::call(channels, ResetPort { id: id.parse()? }).await??;
    Ok(())
}

/// The requirement: a port reset ends the open connections of the port at once, as on a TCP port,
/// so no client goes on with the old settings. The port itself keeps serving.
#[tokio::test]
async fn a_port_reset_closes_the_http3_connections() -> anyhow::Result<()> {
    let upstream = SlowUpstream::start().await?;
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let storage = open_h3_storage(&pki, &port, &upstream.url);

    with_server(storage, |mut channels| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let (client, _running) = upstream.begin_request(&endpoint, &port).await?;

        reset_port(&mut channels, "h3").await?;
        tokio::time::timeout(LIMIT, client.quic.closed())
            .await
            .context("the reset left the connection open")?;
        tokio::time::timeout(LIMIT, upstream.ended.notified())
            .await
            .context("the reset left the upstream request open")?;
        let url = port.https_url("/fast").to_string();
        let answer = h3_get(&endpoint, port.socket_addr(), "localhost", &url, &[]).await?;
        assert_eq!(answer, (StatusCode::OK, "ok".to_string()));
        Ok(())
    })
    .await
}

/// Starts an upstream server that closes its first connection after a part of a chunked body.
async fn start_cutting_upstream() -> anyhow::Result<(Url, JoinHandle<anyhow::Result<()>>)> {
    let port = alloc_tcp_port().await?;
    let listener = tokio::net::TcpListener::bind(port.socket_addr()).await?;
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut request = [0u8; 4096];
        let received = stream.read(&mut request).await?;
        anyhow::ensure!(received > 0, "the proxy sent no request");
        let part = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n6\r\nhello \r\n";
        stream.write_all(part.as_bytes()).await?;
        Ok(())
    });
    Ok((port.http_url("/"), server))
}

/// A chunked body without its last chunk is an incomplete message (RFC 9112 section 8). A regular
/// end of the HTTP/3 stream tells the client that the response is complete (RFC 9114 section 4.1),
/// so the proxy must reset the stream, with the code of an abandoned response (section 4.1.1).
#[tokio::test]
async fn http3_resets_a_response_that_the_upstream_cuts() -> anyhow::Result<()> {
    let (upstream, cut_response) = start_cutting_upstream().await?;
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let storage = open_h3_storage(&pki, &port, &upstream);

    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let url = port.https_url("/").to_string();
        let request = h3_get(&endpoint, addr, "localhost", &url, &[]);
        let answer = tokio::time::timeout(LIMIT, request).await?;
        tokio::time::timeout(LIMIT, cut_response).await???;
        let err = answer.expect_err("the client got the cut response as a complete one");
        let Some(StreamError::RemoteTerminate { code, .. }) = err.downcast_ref() else {
            anyhow::bail!("the proxy did not reset the stream: {err:?}");
        };
        assert_eq!(*code, Code::H3_REQUEST_CANCELLED);
        Ok(())
    })
    .await
}

/// `proto` of `Forwarded` is the URI scheme of the request (RFC 7239 section 5.4), and HTTP/3 serves
/// `https` addresses (RFC 9114 section 3.1). An application that reads another value takes the
/// client for one without TLS.
#[tokio::test]
async fn http3_tells_the_upstream_that_the_client_uses_https() -> anyhow::Result<()> {
    let echo = |headers: HeaderMap| async move {
        let value = |name: &str| {
            let value = headers.get(name).and_then(|value| value.to_str().ok());
            value.unwrap_or_default().to_string()
        };
        let forwarded = value("forwarded");
        let proto = forwarded.rsplit(';').next().unwrap_or_default();
        format!("{}|{proto}", value("x-forwarded-proto"))
    };
    let upstream = serve_http_upstream(Router::new().route("/", get(echo))).await?;
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let storage = open_h3_storage(&pki, &port, &upstream);

    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let url = port.https_url("/").to_string();
        let answer = h3_get(&endpoint, addr, "localhost", &url, &[]).await?;
        assert_eq!(answer, (StatusCode::OK, "https|proto=https".to_string()));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http3_required_client_auth() -> anyhow::Result<()> {
    check_h3_client_auth(ClientAuthMode::Required).await
}

#[tokio::test]
async fn http3_optional_client_auth() -> anyhow::Result<()> {
    check_h3_client_auth(ClientAuthMode::Optional).await
}
