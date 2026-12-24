use axum::{Router, routing::get};
use axum_server::tls_rustls::RustlsConfig;
use r3v3rs3::{
    admin::start_admin, certs::Cert, config::new_appinfo, log::DatabaseLayer,
    server::ServerChannels,
};
use r3v3rs3_api::{
    app::AppInfo,
    header_rules::{HeaderRule, HeaderRules},
    id::ShortId,
    multiaddr::Multiaddr,
    port::{Port, UpstreamServer},
    proxy::{HttpProxy, ProxyEntry, ProxyKind, TcpProxy},
    tls::ClientAuthMode,
};
use reqwest::{
    StatusCode,
    header::{COOKIE, HOST},
};
use std::{collections::HashMap, sync::Arc};
use tokio_rustls::rustls::{RootCertStore, ServerConfig, server::WebPkiClientVerifier};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{
    TestPort, TestStorage, admin_session_cookie, alloc_tcp_port, http_port_entry, http_proxy_entry,
    http_route,
    pki::{Pki, foreign_client_cert, start_echo_upstream, tls_port},
    port_entry, proxy_entry, wait_for_listener, with_server,
};

/// Starts an HTTPS upstream server that requires a client certificate of the root certificate.
async fn start_mtls_upstream(pki: &Pki) -> anyhow::Result<TestPort> {
    let mut roots = RootCertStore::empty();
    for der in pki.root.certificates()? {
        roots.add(der)?;
    }
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
    let config = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(pki.server.certificates()?, pki.server.private_key_der()?)?;
    let port = alloc_tcp_port().await?;
    let app = Router::new().route("/hello", get(|| async { "Hello" }));
    tokio::spawn(
        axum_server::bind_rustls(
            port.socket_addr(),
            RustlsConfig::from_config(Arc::new(config)),
        )
        .serve(app.into_make_service()),
    );
    Ok(port)
}

fn tls_upstream_addr(upstream: &TestPort) -> Multiaddr {
    format!("/dns/localhost/tcp/{}/tls", upstream.socket_addr().port())
        .parse()
        .unwrap()
}

fn tcp_proxy_entry(
    id: &str,
    port_id: &str,
    addr: Multiaddr,
    client_cert: Option<ShortId>,
) -> ProxyEntry {
    let tcp = TcpProxy {
        client_cert,
        upstream_servers: vec![UpstreamServer::new(addr)],
        ..Default::default()
    };
    proxy_entry(id, port_id, ProxyKind::Tcp(tcp))
}

fn https_storage(
    pki: &Pki,
    mode: ClientAuthMode,
    proxy_port: &TestPort,
    upstream: &TestPort,
) -> TestStorage {
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream.http_url("/").as_str(), None)],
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
        .ports(vec![tls_port(
            "mtls",
            proxy_port.multiaddr_https(),
            mode,
            vec![pki.root.id],
        )])
        .proxies(vec![http_proxy_entry("proxy", "mtls", proxy)])
        .certs(pki.certs())
        .build()
}

/// Starts an HTTPS port in the mode and checks it with a client without a certificate, a client
/// with a certificate of another root and a client with a valid certificate. The client sends a
/// forged `X-Client-Cert` header, which the header rule must replace.
async fn check_https_client_auth(mode: ClientAuthMode) -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;
    let storage = https_storage(&pki, mode, &proxy_port, &upstream);
    let url = proxy_port.https_url("/");
    let expected = format!("CN=client.example.com|{}", pki.client.fingerprint);

    with_server(storage, |_| async move {
        let get = |identity: Option<&Cert>| {
            let client = pki.client(identity);
            let url = url.clone();
            async move {
                let resp = client?
                    .get(url)
                    .header("x-client-cert", "CN=forged")
                    .send()
                    .await?;
                anyhow::Ok(resp.text().await?)
            }
        };

        let anonymous = get(None).await;
        match mode {
            ClientAuthMode::Required => assert!(anonymous.is_err(), "{anonymous:?}"),
            _ => assert_eq!(anonymous?, "|"),
        }

        // Both modes reject a certificate that the selected root certificates do not verify.
        let foreign = foreign_client_cert();
        let result = get(Some(&foreign)).await;
        assert!(result.is_err(), "a certificate of another root: {result:?}");

        assert_eq!(get(Some(&pki.client)).await?, expected);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn https_required_client_auth() -> anyhow::Result<()> {
    check_https_client_auth(ClientAuthMode::Required).await
}

#[tokio::test]
async fn https_optional_client_auth() -> anyhow::Result<()> {
    check_https_client_auth(ClientAuthMode::Optional).await
}

#[tokio::test]
async fn tls_required_client_auth() -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;

    let config = RustlsConfig::from_pem(
        pki.server.pem_chain.clone(),
        pki.server.pem_key.clone().unwrap(),
    )
    .await?;
    let app = Router::new().route("/hello", get(|| async { "Hello" }));
    tokio::spawn(
        axum_server::bind_rustls(upstream.socket_addr(), config).serve(app.into_make_service()),
    );

    let proxy = tcp_proxy_entry("proxy", "mtls", tls_upstream_addr(&upstream), None);
    let storage = TestStorage::builder()
        .ports(vec![tls_port(
            "mtls",
            proxy_port.multiaddr_tls(),
            ClientAuthMode::Required,
            vec![pki.root.id],
        )])
        .proxies(vec![proxy])
        .certs(pki.certs())
        .build();
    let url = proxy_port.https_url("/hello");

    with_server(storage, |_| async move {
        let result = pki.client(None)?.get(url.clone()).send().await;
        assert!(
            result.is_err(),
            "a client without a certificate: {result:?}"
        );

        let resp = pki.client(Some(&pki.client))?.get(url).send().await?;
        assert_eq!(resp.text().await?, "Hello");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_upstream_client_cert() -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_mtls_upstream(&pki).await?;
    let plain_upstream = start_echo_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;

    let https_url = format!("https://localhost:{}/", upstream.socket_addr().port());
    let proxy = |vhost: &str, url: &str, client_cert: Option<ShortId>| HttpProxy {
        vhosts: vec![vhost.parse().unwrap()],
        routes: vec![http_route("/", url, None)],
        client_cert,
        ..Default::default()
    };
    // An invalid certificate must not fall back to the connections without a certificate, so
    // this proxy returns 502 even though its upstream server needs no certificate.
    let plain_url = plain_upstream.http_url("/");
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("http", &proxy_port)])
        .proxies(vec![
            http_proxy_entry(
                "withcert",
                "http",
                proxy("withcert.localhost", &https_url, Some(pki.client.id)),
            ),
            http_proxy_entry(
                "nocert",
                "http",
                proxy("nocert.localhost", &https_url, None),
            ),
            http_proxy_entry(
                "badcert",
                "http",
                proxy("badcert.localhost", plain_url.as_str(), Some(pki.server.id)),
            ),
        ])
        .certs(pki.certs())
        .build();
    let url = proxy_port.http_url("/hello");

    with_server(storage, |_| async move {
        let client = reqwest::Client::new();
        let get = |vhost: &'static str| client.get(url.clone()).header(HOST, vhost).send();
        // The upstream refuses the TLS handshake without a client certificate: 502 Bad Gateway
        // (RFC 9110 §15.6.3).
        for (vhost, status) in [
            ("nocert.localhost", StatusCode::BAD_GATEWAY),
            ("withcert.localhost", StatusCode::OK),
            ("nocert.localhost", StatusCode::BAD_GATEWAY),
            ("badcert.localhost", StatusCode::BAD_GATEWAY),
        ] {
            assert_eq!(get(vhost).await?.status(), status, "{vhost}");
        }
        assert_eq!(get("withcert.localhost").await?.text().await?, "Hello");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn tcp_upstream_client_cert() -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_mtls_upstream(&pki).await?;
    let with_cert = alloc_tcp_port().await?;
    let without_cert = alloc_tcp_port().await?;
    let addr = tls_upstream_addr(&upstream);

    let storage = TestStorage::builder()
        .ports(vec![
            port_entry("withcert", with_cert.multiaddr_tcp()),
            port_entry("nocert", without_cert.multiaddr_tcp()),
        ])
        .proxies(vec![
            tcp_proxy_entry("withcert", "withcert", addr.clone(), Some(pki.client.id)),
            tcp_proxy_entry("nocert", "nocert", addr, None),
        ])
        .certs(pki.certs())
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::new();
        let resp = client.get(with_cert.http_url("/hello")).send().await?;
        assert_eq!(resp.text().await?, "Hello");

        let result = client.get(without_cert.http_url("/hello")).send().await;
        assert!(result.is_err(), "a proxy without a certificate: {result:?}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn admin_api_checks_certificates() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-mtls-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let pki = Pki::new();
    let addr = alloc_tcp_port().await?.socket_addr();
    let listen = alloc_tcp_port().await?.multiaddr_https();
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .certs(pki.certs())
        .build();

    let app_info = new_appinfo(&dir, &dir);
    let root_id = pki.root.id;
    let server_id = pki.server.id;
    let client_id = pki.client.id;
    with_server(storage, |channels| async move {
        let admin = AdminSession::start(channels, app_info, addr).await?;
        admin.check_port_roots(listen, root_id, server_id).await?;
        admin.check_proxy_client_cert(server_id, client_id).await?;
        admin
            .check_cert_deletes(root_id, server_id, client_id)
            .await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// A signed-in session on the admin API.
struct AdminSession {
    client: reqwest::Client,
    addr: std::net::SocketAddr,
    cookie: String,
}

impl AdminSession {
    /// Starts the admin API on `addr` and signs in as the admin.
    async fn start(
        channels: ServerChannels,
        app_info: AppInfo,
        addr: std::net::SocketAddr,
    ) -> anyhow::Result<Self> {
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(addr).await?;
        Ok(Self {
            cookie: admin_session_cookie(addr).await?,
            client: reqwest::Client::new(),
            addr,
        })
    }

    /// Checks that a port with client authentication needs a root certificate as its client CA.
    async fn check_port_roots(
        &self,
        listen: Multiaddr,
        root_id: ShortId,
        server_id: ShortId,
    ) -> anyhow::Result<()> {
        let add_port = |roots: Vec<ShortId>| {
            let port: Port =
                tls_port("unused", listen.clone(), ClientAuthMode::Required, roots).port;
            self.client
                .post(format!("http://{}/api/ports", self.addr))
                .header(COOKIE, &self.cookie)
                .json(&port)
                .send()
        };

        for (roots, error) in [
            (vec![], "client_ca_certs_missing"),
            (vec![server_id], "invalid_client_ca_cert"),
        ] {
            let resp = add_port(roots).await?;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = resp.text().await?;
            assert!(body.contains(error), "{body}");
        }

        add_port(vec![root_id]).await?.error_for_status()?;
        Ok(())
    }

    /// Checks that a proxy client certificate must be a client certificate.
    async fn check_proxy_client_cert(
        &self,
        server_id: ShortId,
        client_id: ShortId,
    ) -> anyhow::Result<()> {
        let add_proxy = |client_cert: ShortId| {
            let upstream = "/dns/localhost/tcp/1/tls".parse().unwrap();
            let proxy = tcp_proxy_entry("unused", "unused", upstream, Some(client_cert)).proxy;
            self.client
                .post(format!("http://{}/api/proxies", self.addr))
                .header(COOKIE, &self.cookie)
                .json(&proxy)
                .send()
        };
        let resp = add_proxy(server_id).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.text().await?;
        assert!(body.contains("invalid_client_cert"), "{body}");
        add_proxy(client_id).await?.error_for_status()?;
        Ok(())
    }

    /// Checks that a certificate in use by a port or a proxy is not deleted, and that an unused
    /// one is.
    async fn check_cert_deletes(
        &self,
        root_id: ShortId,
        server_id: ShortId,
        client_id: ShortId,
    ) -> anyhow::Result<()> {
        let delete_cert = |id: ShortId| {
            self.client
                .delete(format!("http://{}/api/certs/{id}", self.addr))
                .header(COOKIE, &self.cookie)
                .send()
        };
        // The port uses the root certificate and the proxy uses the client certificate. The request
        // conflicts with that state (RFC 9110 section 15.5.10).
        for id in [root_id, client_id] {
            let resp = delete_cert(id).await?;
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = resp.text().await?;
            assert!(body.contains("certificate_in_use"), "{id}: {body}");
        }
        delete_cert(server_id).await?.error_for_status()?;
        Ok(())
    }
}

#[tokio::test]
async fn route_level_client_certificate_requirement() -> anyhow::Result<()> {
    let pki = Pki::new();
    let upstream = start_echo_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;

    let mut public_route = http_route("/public", upstream.http_url("/").as_str(), None);
    public_route.require_client_cert = false;

    let mut secure_route = http_route("/secure", upstream.http_url("/").as_str(), None);
    secure_route.require_client_cert = true;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![public_route, secure_route],
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .ports(vec![tls_port(
            "mtls",
            proxy_port.multiaddr_https(),
            ClientAuthMode::Optional,
            vec![pki.root.id],
        )])
        .proxies(vec![http_proxy_entry("proxy", "mtls", proxy)])
        .certs(pki.certs())
        .build();

    with_server(storage, |_| async move {
        // 1. Anonymous client (no client cert presented)
        let anon_client = pki.client(None)?;
        let res_public = anon_client
            .get(proxy_port.https_url("/public"))
            .send()
            .await?;
        assert_eq!(res_public.status(), StatusCode::OK);

        let res_secure = anon_client
            .get(proxy_port.https_url("/secure"))
            .send()
            .await?;
        assert_eq!(res_secure.status(), StatusCode::FORBIDDEN);

        // 2. Client with verified certificate
        let cert_client = pki.client(Some(&pki.client))?;
        let res_public_cert = cert_client
            .get(proxy_port.https_url("/public"))
            .send()
            .await?;
        assert_eq!(res_public_cert.status(), StatusCode::OK);

        let res_secure_cert = cert_client
            .get(proxy_port.https_url("/secure"))
            .send()
            .await?;
        assert_eq!(res_secure_cert.status(), StatusCode::OK);

        Ok(())
    })
    .await
}
