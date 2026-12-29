//! RFC 9113 section 9.1.1: a client may reuse an HTTP/2 connection for another host when the
//! certificate of the connection is valid for that host. The server answers any other host with
//! `421 Misdirected Request` (RFC 9110 section 15.5.20), so a client cannot name one site in the
//! TLS handshake and reach another one.

use super::{ok, proxy, upstream};
use crate::common::{
    TestStorage, alloc_tcp_port, http_proxy_entry,
    pki::{Pki, tls_port},
    quic::client_tls,
    wait_for_listener, with_server,
};
use bytes::Bytes;
use http_body_util::Empty;
use hyper::{Request, client::conn::http2::SendRequest};
use hyper_util::rt::{TokioExecutor, TokioIo};
use r3v3rs3::certs::Cert;
use r3v3rs3_api::tls::ClientAuthMode;
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Opens an HTTP/2 connection whose TLS handshake names `sni`.
async fn connect(
    root: &Cert,
    addr: SocketAddr,
    sni: &str,
) -> anyhow::Result<SendRequest<Empty<Bytes>>> {
    let mut tls = client_tls(root, None)?;
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let stream = TcpStream::connect(addr).await?;
    let connector = TlsConnector::from(Arc::new(tls));
    let stream = connector
        .connect(sni.to_string().try_into()?, stream)
        .await?;
    let (requests, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    Ok(requests)
}

fn server_cert(root: &Cert, names: &[&str]) -> anyhow::Result<Arc<Cert>> {
    let names = names.iter().map(|name| name.parse());
    let names = names.collect::<Result<Vec<_>, _>>()?;
    Ok(Arc::new(Cert::new_self_signed(&names, root)?))
}

/// The status of a request for `host` over a new connection whose TLS handshake names `sni`.
async fn status_of(root: &Cert, addr: SocketAddr, sni: &str, host: &str) -> anyhow::Result<u16> {
    let mut requests = connect(root, addr, sni).await?;
    let uri = format!("https://{host}:{}/", addr.port());
    let request = Request::get(uri).body(Empty::new())?;
    Ok(requests.send_request(request).await?.status().as_u16())
}

#[tokio::test]
async fn an_http2_connection_serves_only_the_hosts_of_its_certificate() -> anyhow::Result<()> {
    let pki = Pki::new();
    let shared = server_cert(&pki.root, &["a.test", "b.test", "*.wild.test"])?;
    let other = server_cert(&pki.root, &["other.test"])?;
    let mut certs = pki.certs();
    certs.extend([shared, other].map(|cert| (cert.id, cert)));

    let upstream = upstream(|_| ok("", "ok")).await?;
    let port = alloc_tcp_port().await?;
    let hosts = ["a.test", "b.test", "x.wild.test", "other.test"];
    let proxies = hosts
        .iter()
        .enumerate()
        .map(|(index, host)| http_proxy_entry(&format!("p{index}"), "tls", proxy(host, &upstream)));
    let listen = port.multiaddr_https();
    let config = TestStorage::builder()
        .ports(vec![tls_port("tls", listen, ClientAuthMode::Off, vec![])])
        .proxies(proxies.collect())
        .certs(certs)
        .build();
    with_server(config, |_| async move {
        let addr = port.socket_addr();
        wait_for_listener(addr).await?;
        for (sni, host, expected) in [
            ("a.test", "a.test", 200),
            ("a.test", "b.test", 200),
            ("a.test", "B.TEST", 200),
            ("a.test", "x.wild.test", 200),
            ("x.wild.test", "a.test", 200),
            ("a.test", "other.test", 421),
            ("other.test", "a.test", 421),
            ("other.test", "other.test", 200),
        ] {
            let status = status_of(&pki.root, addr, sni, host).await?;
            assert_eq!(status, expected, "{sni} -> {host}");
        }
        Ok(())
    })
    .await
}
