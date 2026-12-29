//! A QUIC client that speaks HTTP/3, so a test can drive a `/quic/https` port of the server.
//!
//! The quinn of `h3_quinn` is the one the server uses, so the client and the server always share
//! one quinn version.

use bytes::{Buf, Bytes};
use h3_quinn::quinn::{self, crypto::rustls::QuicClientConfig};
use hyper::http::{Method, Request, StatusCode};
use r3v3rs3::certs::Cert;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

/// Builds a client endpoint that trusts `root`. `identity` sends a client certificate.
pub fn quic_endpoint(root: &Cert, identity: Option<&Cert>) -> anyhow::Result<quinn::Endpoint> {
    quic_endpoint_with(client_tls(root, identity)?)
}

/// Builds a client endpoint with the TLS config.
pub fn quic_endpoint_with(tls: ClientConfig) -> anyhow::Result<quinn::Endpoint> {
    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls)?,
    )));
    Ok(endpoint)
}

/// The HTTP/3 TLS client config that trusts `root` and sends `identity` when it is set.
pub fn client_tls(root: &Cert, identity: Option<&Cert>) -> anyhow::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for der in root.certificates()? {
        roots.add(der)?;
    }
    let builder = ClientConfig::builder().with_root_certificates(roots);
    let mut tls = match identity {
        Some(cert) => {
            builder.with_client_auth_cert(cert.certificates()?, cert.private_key_der()?)?
        }
        None => builder.with_no_client_auth(),
    };
    tls.alpn_protocols = vec![b"h3".to_vec()];
    Ok(tls)
}

/// The stream of one request that the client sent completely.
pub type H3Stream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

/// An HTTP/3 connection that stays open until the test drops it.
pub struct H3Client {
    /// The QUIC connection below HTTP/3.
    pub quic: quinn::Connection,
    requests: h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>,
    /// Reads the control stream of the server, which carries the GOAWAY frame.
    driver: JoinHandle<()>,
    /// Stops the reads of the driver.
    pause: Arc<Notify>,
}

impl H3Client {
    pub async fn connect(
        endpoint: &quinn::Endpoint,
        addr: SocketAddr,
        server_name: &str,
    ) -> anyhow::Result<Self> {
        let quic = endpoint.connect(addr, server_name)?.await?;
        let (mut driver, requests) =
            h3::client::new(h3_quinn::Connection::new(quic.clone())).await?;
        let pause = Arc::new(Notify::new());
        let paused = pause.clone();
        let driver = tokio::spawn(async move {
            tokio::select! {
                biased;
                // The driver owns the control stream of the client, and its close ends the
                // connection (RFC 9114 section 6.2.1). So a paused driver stays alive.
                () = paused.notified() => std::future::pending().await,
                _ = std::future::poll_fn(|cx| driver.poll_close(cx)) => {}
            }
        });
        Ok(Self {
            quic,
            requests,
            driver,
            pause,
        })
    }

    /// Sends a GET request. The caller reads the response from the stream.
    pub async fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> anyhow::Result<H3Stream> {
        self.request(Method::GET, url, headers).await
    }

    /// Sends a request without a body. The caller reads the response from the stream.
    pub async fn request(
        &mut self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
    ) -> anyhow::Result<H3Stream> {
        let mut builder = Request::builder().method(method).uri(url);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut stream = self.requests.send_request(builder.body(())?).await?;
        stream.finish().await?;
        Ok(stream)
    }

    /// Sends a GET request with a body. No header announces the body.
    pub async fn get_with_body(&mut self, url: &str, body: &[u8]) -> anyhow::Result<H3Stream> {
        let request = Request::get(url).body(())?;
        let mut stream = self.requests.send_request(request).await?;
        stream.send_data(Bytes::copy_from_slice(body)).await?;
        stream.finish().await?;
        Ok(stream)
    }

    /// Stops reading the control stream, so the client does not learn that the server stops.
    pub fn ignore_goaway(&self) {
        self.pause.notify_one();
    }
}

impl Drop for H3Client {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// Sends one HTTP/3 GET request and returns the status and the body.
pub async fn h3_get(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    server_name: &str,
    url: &str,
    headers: &[(&str, &str)],
) -> anyhow::Result<(StatusCode, String)> {
    let mut client = H3Client::connect(endpoint, addr, server_name).await?;
    let mut stream = client.get(url, headers).await?;
    read_answer(&mut stream).await
}

/// Reads the status and the whole body of the response.
pub async fn read_answer(stream: &mut H3Stream) -> anyhow::Result<(StatusCode, String)> {
    let response = stream.recv_response().await?;
    let mut body = Vec::new();
    while let Some(mut chunk) = stream.recv_data().await? {
        body.extend_from_slice(chunk.copy_to_bytes(chunk.remaining()).as_ref());
    }
    Ok((response.status(), String::from_utf8(body)?))
}

/// Waits until the QUIC port of the server accepts a connection. `wait_for_listener` only knows
/// TCP, so this retries a real handshake instead.
pub async fn wait_for_quic(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    server_name: &str,
) -> anyhow::Result<()> {
    for _ in 0..100 {
        if endpoint.connect(addr, server_name)?.await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the quic port of {addr} did not accept a connection")
}
