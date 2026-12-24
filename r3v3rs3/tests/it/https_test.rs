use axum::{Router, routing::get};
use axum_server::tls_rustls::RustlsConfig;
use r3v3rs3::certs::Cert;
use r3v3rs3_api::{
    port::{Port, PortEntry, PortOptions},
    proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Route},
    tls::TlsTermination,
};
use reqwest::redirect::Policy;
use std::sync::Arc;

use crate::common;
use common::{TestPort, TestStorage, alloc_tcp_port, with_server};

#[tokio::test]
async fn https_proxy() -> anyhow::Result<()> {
    let listen_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;

    let root = Arc::new(Cert::new_ca().unwrap());
    let cert = Arc::new(Cert::new_self_signed(&["localhost".parse().unwrap()], &root).unwrap());

    let config = RustlsConfig::from_pem(
        cert.pem_chain.to_vec(),
        cert.pem_key.as_ref().unwrap().to_vec(),
    )
    .await
    .unwrap();

    async fn handler() -> &'static str {
        "Hello"
    }
    let app = Router::new().route("/hello", get(handler));

    let addr = listen_port.socket_addr();
    tokio::spawn(axum_server::bind_rustls(addr, config).serve(app.into_make_service()));

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_https(),
                opts: PortOptions {
                    tls_termination: Some(TlsTermination {
                        server_names: vec!["localhost".into()],
                        ..Default::default()
                    }),
                    proxy_protocol: None,
                    http2_limits: None,
                    http3_limits: None,
                    stream_priority: None,
                    transparent: false,
                },
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["test".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![Route {
                        servers: vec![r3v3rs3_api::proxy::Server::new(
                            listen_port.https_url("/").try_into().unwrap(),
                        )],
                        ..Default::default()
                    }],
                    upgrade_insecure: false,
                    client_ip: Default::default(),
                    ip_filter: Default::default(),
                    rate_limit: Default::default(),
                    concurrency_limit: Default::default(),
                    auth: Default::default(),
                    headers: Default::default(),
                    compression: Default::default(),
                    cache: Default::default(),
                    h2c: false,
                    timeouts: Default::default(),
                    load_balancing: Default::default(),
                    health_check: Default::default(),
                    circuit_breaker: Default::default(),
                    retry: Default::default(),
                    sticky: Default::default(),
                    access_list: None,
                    max_body_size: 0,
                    redirects: Vec::new(),
                    canonical_domain: None,
                    client_cert: None,
                    maintenance: Default::default(),
                    error_page_theme: None,
                    error_pages: Vec::new(),
                    bot_blocker: false,
                    grpc_web: false,
                    preserve_host: false,
                    stream_priority: Default::default(),
                    hide_branding: false,
                })),
                ..Default::default()
            },
        }])
        .certs(
            [(root.id, root.clone()), (cert.id, cert.clone())]
                .into_iter()
                .collect(),
        )
        .build();

    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    with_server(config, |_| check_https_clients(proxy_port, ca)).await
}

/// Builds a client from `builder` and returns the body of `/hello` on the HTTPS port.
async fn fetch_hello(
    builder: reqwest::ClientBuilder,
    proxy_port: &TestPort,
) -> anyhow::Result<String> {
    let client = builder.build()?;
    Ok(client
        .get(proxy_port.https_url("/hello"))
        .send()
        .await?
        .text()
        .await?)
}

/// Checks that a default client, an HTTP/1.1 only client and an HTTP/2 prior knowledge client
/// all receive "Hello" through the HTTPS port.
async fn check_https_clients(proxy_port: TestPort, ca: reqwest::Certificate) -> anyhow::Result<()> {
    let builder = reqwest::Client::builder().add_root_certificate(ca.clone());
    let resp = fetch_hello(builder, &proxy_port).await?;
    assert_eq!(resp, "Hello");

    let builder = reqwest::Client::builder()
        .http1_only()
        .add_root_certificate(ca.clone());
    let resp = fetch_hello(builder, &proxy_port).await?;
    assert_eq!(resp, "Hello");

    let builder = reqwest::Client::builder()
        .http2_prior_knowledge()
        .add_root_certificate(ca);
    let resp = fetch_hello(builder, &proxy_port).await?;
    assert_eq!(resp, "Hello");

    Ok(())
}

#[tokio::test]
async fn https_proxy_invalid_cert() -> anyhow::Result<()> {
    let listen_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;

    let root = Arc::new(Cert::new_ca().unwrap());
    let cert = Arc::new(Cert::new_self_signed(&["localhost".parse().unwrap()], &root).unwrap());

    let config = RustlsConfig::from_pem(
        cert.pem_chain.to_vec(),
        cert.pem_key.as_ref().unwrap().to_vec(),
    )
    .await
    .unwrap();

    async fn handler() -> &'static str {
        "Hello"
    }
    let app = Router::new().route("/hello", get(handler));

    let addr = listen_port.socket_addr();
    tokio::spawn(axum_server::bind_rustls(addr, config).serve(app.into_make_service()));

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_https(),
                opts: PortOptions {
                    tls_termination: Some(TlsTermination {
                        server_names: vec!["localhost".into()],
                        ..Default::default()
                    }),
                    proxy_protocol: None,
                    http2_limits: None,
                    http3_limits: None,
                    stream_priority: None,
                    transparent: false,
                },
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["test".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![Route {
                        servers: vec![r3v3rs3_api::proxy::Server::new(
                            listen_port.https_url("/").try_into().unwrap(),
                        )],
                        ..Default::default()
                    }],
                    upgrade_insecure: false,
                    client_ip: Default::default(),
                    ip_filter: Default::default(),
                    rate_limit: Default::default(),
                    concurrency_limit: Default::default(),
                    auth: Default::default(),
                    headers: Default::default(),
                    compression: Default::default(),
                    cache: Default::default(),
                    h2c: false,
                    timeouts: Default::default(),
                    load_balancing: Default::default(),
                    health_check: Default::default(),
                    circuit_breaker: Default::default(),
                    retry: Default::default(),
                    sticky: Default::default(),
                    access_list: None,
                    max_body_size: 0,
                    redirects: Vec::new(),
                    canonical_domain: None,
                    client_cert: None,
                    maintenance: Default::default(),
                    error_page_theme: None,
                    error_pages: Vec::new(),
                    bot_blocker: false,
                    grpc_web: false,
                    preserve_host: false,
                    stream_priority: Default::default(),
                    hide_branding: false,
                })),
                ..Default::default()
            },
        }])
        .certs([(cert.id, cert.clone())].into_iter().collect())
        .build();

    // The proxy does not hold the CA of the upstream certificate, so it must not trust the
    // upstream: RFC 9110 §15.6.3 answers an invalid upstream with 502 Bad Gateway.
    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    with_server(config, |_| async move {
        let client = reqwest::Client::builder()
            .add_root_certificate(ca.clone())
            .build()?;
        let resp = client.get(proxy_port.https_url("/hello")).send().await?;
        assert_eq!(resp.status(), 502);

        let client = reqwest::Client::builder()
            .http1_only()
            .add_root_certificate(ca.clone())
            .build()?;
        let resp = client.get(proxy_port.https_url("/hello")).send().await?;
        assert_eq!(resp.status(), 502);

        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .add_root_certificate(ca)
            .build()?;
        let resp = client.get(proxy_port.https_url("/hello")).send().await?;
        assert_eq!(resp.status(), 502);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn https_proxy_automatic_upgrade() -> anyhow::Result<()> {
    let listen_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;

    let root = Arc::new(Cert::new_ca().unwrap());
    let cert = Arc::new(Cert::new_self_signed(&["localhost".parse().unwrap()], &root).unwrap());

    let config = RustlsConfig::from_pem(
        cert.pem_chain.to_vec(),
        cert.pem_key.as_ref().unwrap().to_vec(),
    )
    .await
    .unwrap();

    async fn handler() -> &'static str {
        "Hello"
    }
    let app = Router::new().route("/hello", get(handler));

    let addr = listen_port.socket_addr();
    tokio::spawn(axum_server::bind_rustls(addr, config).serve(app.into_make_service()));

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_https(),
                opts: PortOptions {
                    tls_termination: Some(TlsTermination {
                        server_names: vec!["localhost".into()],
                        ..Default::default()
                    }),
                    proxy_protocol: None,
                    http2_limits: None,
                    http3_limits: None,
                    stream_priority: None,
                    transparent: false,
                },
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["test".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![Route {
                        servers: vec![r3v3rs3_api::proxy::Server::new(
                            listen_port.https_url("/").try_into().unwrap(),
                        )],
                        ..Default::default()
                    }],
                    upgrade_insecure: false,
                    client_ip: Default::default(),
                    ip_filter: Default::default(),
                    rate_limit: Default::default(),
                    concurrency_limit: Default::default(),
                    auth: Default::default(),
                    headers: Default::default(),
                    compression: Default::default(),
                    cache: Default::default(),
                    h2c: false,
                    timeouts: Default::default(),
                    load_balancing: Default::default(),
                    health_check: Default::default(),
                    circuit_breaker: Default::default(),
                    retry: Default::default(),
                    sticky: Default::default(),
                    access_list: None,
                    max_body_size: 0,
                    redirects: Vec::new(),
                    canonical_domain: None,
                    client_cert: None,
                    maintenance: Default::default(),
                    error_page_theme: None,
                    error_pages: Vec::new(),
                    bot_blocker: false,
                    grpc_web: false,
                    preserve_host: false,
                    stream_priority: Default::default(),
                    hide_branding: false,
                })),
                ..Default::default()
            },
        }])
        .certs([(cert.id, cert.clone())].into_iter().collect())
        .build();

    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    with_server(config, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .add_root_certificate(ca.clone())
            .build()?;
        redirects_to_https(&client, &proxy_port).await?;

        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .http1_only()
            .add_root_certificate(ca.clone())
            .build()?;
        redirects_to_https(&client, &proxy_port).await?;
        refuses_userinfo_in_host(&client, proxy_port.http_url("/hello")).await?;

        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .http2_prior_knowledge()
            .add_root_certificate(ca)
            .build()?;
        redirects_to_https(&client, &proxy_port).await
    })
    .await
}

/// A plain HTTP request on the TLS port gets `308` to the same path over HTTPS.
async fn redirects_to_https(client: &reqwest::Client, port: &TestPort) -> anyhow::Result<()> {
    let resp = client.get(port.http_url("/hello")).send().await?;
    assert_eq!(resp.status(), 308);
    assert_eq!(
        resp.headers().get("Location").unwrap().to_str().unwrap(),
        port.https_url("/hello").to_string()
    );
    Ok(())
}

/// A forged `Host` with userinfo: the part before `@` is an address that the redirect accepts,
/// and a browser goes to the name after it. RFC 9110 section 7.2 allows no userinfo in `Host`,
/// so the request gets 400 and no redirect.
async fn refuses_userinfo_in_host(
    client: &reqwest::Client,
    url: reqwest::Url,
) -> anyhow::Result<()> {
    let resp = client
        .get(url)
        .header("Host", "127.0.0.1:443@evil.example")
        .send()
        .await?;
    assert_eq!(resp.status(), 400);
    assert!(resp.headers().get("Location").is_none());
    Ok(())
}

#[tokio::test]
async fn https_proxy_domain_fronting() -> anyhow::Result<()> {
    let listen_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;

    let root = Arc::new(Cert::new_ca().unwrap());
    let cert = Arc::new(Cert::new_self_signed(&["localhost".parse().unwrap()], &root).unwrap());

    let config = RustlsConfig::from_pem(
        cert.pem_chain.to_vec(),
        cert.pem_key.as_ref().unwrap().to_vec(),
    )
    .await
    .unwrap();

    async fn handler() -> &'static str {
        "Hello"
    }
    let app = Router::new().route("/hello", get(handler));

    let addr = listen_port.socket_addr();
    tokio::spawn(axum_server::bind_rustls(addr, config).serve(app.into_make_service()));

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_https(),
                opts: PortOptions {
                    tls_termination: Some(TlsTermination {
                        server_names: vec!["localhost".into()],
                        ..Default::default()
                    }),
                    proxy_protocol: None,
                    http2_limits: None,
                    http3_limits: None,
                    stream_priority: None,
                    transparent: false,
                },
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["test".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![Route {
                        servers: vec![r3v3rs3_api::proxy::Server::new(
                            listen_port.https_url("/").try_into().unwrap(),
                        )],
                        ..Default::default()
                    }],
                    upgrade_insecure: false,
                    client_ip: Default::default(),
                    ip_filter: Default::default(),
                    rate_limit: Default::default(),
                    concurrency_limit: Default::default(),
                    auth: Default::default(),
                    headers: Default::default(),
                    compression: Default::default(),
                    cache: Default::default(),
                    h2c: false,
                    timeouts: Default::default(),
                    load_balancing: Default::default(),
                    health_check: Default::default(),
                    circuit_breaker: Default::default(),
                    retry: Default::default(),
                    sticky: Default::default(),
                    access_list: None,
                    max_body_size: 0,
                    redirects: Vec::new(),
                    canonical_domain: None,
                    client_cert: None,
                    maintenance: Default::default(),
                    error_page_theme: None,
                    error_pages: Vec::new(),
                    bot_blocker: false,
                    grpc_web: false,
                    preserve_host: false,
                    stream_priority: Default::default(),
                    hide_branding: false,
                })),
                ..Default::default()
            },
        }])
        .certs(
            [(root.id, root.clone()), (cert.id, cert.clone())]
                .into_iter()
                .collect(),
        )
        .build();

    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    with_server(config, |_| async move {
        let client = reqwest::Client::builder()
            .add_root_certificate(ca.clone())
            .build()?;
        let resp = client
            .get(proxy_port.https_url("/hello"))
            .header("Host", "example.com")
            .send()
            .await?;
        assert_eq!(resp.status(), 421);

        let client = reqwest::Client::builder()
            .http1_only()
            .add_root_certificate(ca.clone())
            .build()?;
        let resp = client
            .get(proxy_port.https_url("/hello"))
            .header("Host", "example.com")
            .send()
            .await?;
        assert_eq!(resp.status(), 421);

        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .add_root_certificate(ca)
            .build()?;
        let resp = client
            .get(proxy_port.https_url("/hello"))
            .header("Host", "example.com")
            .send()
            .await?;
        assert_eq!(resp.status(), 421);

        Ok(())
    })
    .await
}
