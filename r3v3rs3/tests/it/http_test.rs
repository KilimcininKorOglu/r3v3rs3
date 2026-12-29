use hyper::header::ALT_SVC;
use r3v3rs3_api::{
    port::{Port, PortEntry, PortOptions},
    proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Route},
    redirect::RedirectRule,
    tls::TlsTermination,
};
use reqwest::{Body, header::HOST, redirect::Policy};
use serde_json::json;

use crate::common;
use common::{TestPort, TestStorage, alloc_tcp_port, with_server};

#[tokio::test]
async fn http_proxy() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let mut server = mockito::Server::new_async().await;

    let mock_get = server
        .mock("GET", "/hello?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("accept-encoding", "gzip,br")
        .with_header(ALT_SVC, "h2=\":443\"")
        .with_body("Hello")
        .create_async()
        .await;

    let mock_get_host = server
        .mock("GET", "/hello?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("x-forwarded-host", "sphinx.of.black.quartz.judge.my.vow")
        .match_header("accept-encoding", "gzip,br")
        .with_header(ALT_SVC, "h2=\":443\"")
        .with_body("Hello")
        .create_async()
        .await;

    let mock_get_with_path = server
        .mock("GET", "/bye/Hello?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("accept-encoding", "gzip,br")
        .with_header(ALT_SVC, "h2=\":443\"")
        .with_body("Bye")
        .create_async()
        .await;

    let mock_get_trailing_slash = server
        .mock("GET", "/hello/?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("accept-encoding", "gzip,br")
        .with_header(ALT_SVC, "h2=\":443\"")
        .with_body("Hello")
        .create_async()
        .await;

    let mock_post = server
        .mock("POST", "/hello?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("accept-encoding", "gzip,br")
        .match_header("content-type", "application/json")
        .with_header(ALT_SVC, "h2=\":443\"")
        .match_body(mockito::Matcher::Json(json!({"hello": "world"})))
        .with_body("Hello")
        .create_async()
        .await;

    let chunks = vec!["hello"; 1024];
    let mock_stream = server
        .mock("POST", "/hello?world=1")
        .match_header("via", "1.1 r3v3rs3")
        .match_header("x-real-ip", mockito::Matcher::Missing)
        .match_header("x-forwarded-proto", "http")
        .match_header("accept-encoding", "gzip,br")
        .match_header("transfer-encoding", "chunked")
        .with_header(ALT_SVC, "h2=\":443\"")
        .match_body(chunks.concat().as_str())
        .with_body("Hello")
        .create_async()
        .await;

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_http(),
                opts: Default::default(),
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
                    vhosts: vec![
                        "localhost".parse().unwrap(),
                        "^([a-z]+\\.)+my\\.vow$".parse().unwrap(),
                    ],
                    routes: vec![
                        Route {
                            path: "/was/ist/passiert".into(),
                            servers: vec![r3v3rs3_api::proxy::Server::new(
                                format!("{}/bye", server.url()).parse().unwrap(),
                            )],
                            ..Default::default()
                        },
                        Route {
                            servers: vec![r3v3rs3_api::proxy::Server::new(
                                server.url().parse().unwrap(),
                            )],
                            ..Default::default()
                        },
                    ],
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
        .build();

    with_server(config, |_| check_http_routes(proxy_port, chunks)).await?;

    mock_get.assert_async().await;
    mock_get_host.assert_async().await;
    mock_get_with_path.assert_async().await;
    mock_get_trailing_slash.assert_async().await;
    mock_post.assert_async().await;
    mock_stream.assert_async().await;
    Ok(())
}

/// Adds spoofed `x-forwarded-for` and `x-real-ip` headers that the proxy must not pass on.
fn spoofed(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("x-forwarded-for", "0.0.0.0")
        .header("x-real-ip", "0.0.0.0")
}

/// Sends the request and checks that the proxy answers 200 with `expected` and without the
/// `alt-svc` header of the upstream.
async fn check_proxied(request: reqwest::RequestBuilder, expected: &str) -> anyhow::Result<()> {
    let resp = request.send().await?;

    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get(ALT_SVC).is_none());
    let resp = resp.text().await?;
    assert_eq!(resp, expected);
    Ok(())
}

/// Sends GET, path route, trailing slash, JSON POST, streamed POST and regex vhost requests
/// through the proxy.
async fn check_http_routes(proxy_port: TestPort, chunks: Vec<&'static str>) -> anyhow::Result<()> {
    let client = reqwest::Client::builder().build()?;
    check_proxied(
        spoofed(client.get(proxy_port.http_url("/hello?world=1"))),
        "Hello",
    )
    .await?;

    check_proxied(
        spoofed(client.get(proxy_port.http_url("/was/ist/passiert/Hello?world=1"))),
        "Bye",
    )
    .await?;

    check_proxied(
        spoofed(client.get(proxy_port.http_url("/hello/?world=1"))),
        "Hello",
    )
    .await?;

    check_proxied(
        spoofed(client.post(proxy_port.http_url("/hello?world=1")))
            .json(&json!({"hello": "world"})),
        "Hello",
    )
    .await?;

    let stream = tokio_stream::iter(chunks.into_iter().map(Ok::<_, ::std::io::Error>));
    let body = Body::wrap_stream(stream);

    check_proxied(
        spoofed(client.post(proxy_port.http_url("/hello?world=1"))).body(body),
        "Hello",
    )
    .await?;

    let client = reqwest::Client::builder().build()?;
    check_proxied(
        spoofed(client.get(proxy_port.http_url("/hello?world=1")))
            .header(HOST, "sphinx.of.black.quartz.judge.my.vow"),
        "Hello",
    )
    .await?;

    Ok(())
}

#[tokio::test]
async fn http_proxy_upgrade_insecure() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let proxy_port2 = alloc_tcp_port().await?;

    let config = TestStorage::builder()
        .ports(vec![
            PortEntry {
                id: "test".parse().unwrap(),
                port: Port {
                    active: true,
                    name: String::new(),
                    listen: proxy_port.multiaddr_http(),
                    opts: Default::default(),
                },
                status: None,
            },
            PortEntry {
                id: "secure".parse().unwrap(),
                port: Port {
                    active: true,
                    name: String::new(),
                    listen: proxy_port2.multiaddr_https(),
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
            },
        ])
        .proxies(vec![ProxyEntry {
            id: "test2".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["test".parse().unwrap(), "secure".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![Route {
                        servers: vec![r3v3rs3_api::proxy::Server::new(
                            "https://httpbin.org/".parse().unwrap(),
                        )],
                        ..Default::default()
                    }],
                    upgrade_insecure: true,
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
                    // The HTTPS redirect runs before this rule, which matches every request.
                    redirects: vec![
                        RedirectRule::parse_line("302 .* https://other.test/").unwrap(),
                    ],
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
        .build();

    with_server(config, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let url = proxy_port.http_url("/hello");
        let resp = client
            .get(url.clone())
            .header(HOST, url.host_str().unwrap())
            .send()
            .await?;
        assert_eq!(resp.status(), 301);
        assert_eq!(
            resp.headers()
                .get("alt-svc")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
            format!("h2=\":{}\"", proxy_port2.socket_addr().port())
        );
        assert_eq!(
            resp.headers()
                .get("location")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string(),
            proxy_port2.https_url("/hello").to_string()
        );

        // RFC 9110 section 7.2 allows no userinfo in `Host`, and RFC 9112 section 3.2 answers
        // an invalid `Host` with 400. A browser would follow a redirect built from this value
        // to the name after `@`.
        let forged = client
            .get(url)
            .header(HOST, "localhost@evil.example")
            .send()
            .await?;
        assert_eq!(forged.status(), 400);
        assert!(forged.headers().get("location").is_none());
        Ok(())
    })
    .await?;

    Ok(())
}

#[tokio::test]
async fn http_proxy_dns_error() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;

    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "test".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_http(),
                opts: Default::default(),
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
                            "https://example.nodomain/".parse().unwrap(),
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
        .build();

    with_server(config, |_| async move {
        let client = reqwest::Client::builder().build()?;
        let resp = client.get(proxy_port.http_url("/hello")).send().await?;
        assert_eq!(resp.status(), 502);
        Ok(())
    })
    .await?;

    Ok(())
}

#[tokio::test]
async fn dot_segments_in_path_match_protected_route() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let mut server = mockito::Server::new_async().await;

    let mock_admin = server
        .mock("GET", "/admin_upstream")
        .with_status(200)
        .with_body("admin_protected")
        .expect(4)
        .create_async()
        .await;

    let admin_url = format!("{}/admin_upstream", server.url()).parse().unwrap();
    let public_url = format!("{}/public_upstream", server.url()).parse().unwrap();
    let config = TestStorage::builder()
        .ports(vec![PortEntry {
            id: "port".parse().unwrap(),
            port: Port {
                active: true,
                name: String::new(),
                listen: proxy_port.multiaddr_http(),
                opts: Default::default(),
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "proxy".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                ports: vec!["port".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    vhosts: vec!["localhost".parse().unwrap()],
                    routes: vec![
                        Route {
                            path: "/admin".into(),
                            servers: vec![r3v3rs3_api::proxy::Server::new(admin_url)],
                            ..Default::default()
                        },
                        Route {
                            path: "/".into(),
                            servers: vec![r3v3rs3_api::proxy::Server::new(public_url)],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                })),
                ..Default::default()
            },
        }])
        .build();

    // RFC 3986 section 5.2.4 removes the dot segments, and section 6.2.2.2 makes `%2E` equal to
    // `.`; every form names /admin, so none of them may reach the route of `/`.
    let paths = [
        "/./admin",
        "/public/../admin",
        "/%2e/admin",
        "/public/%2e%2e/admin",
    ];
    with_server(config, |_| async move {
        for path in paths {
            let response = raw_get(proxy_port.socket_addr(), path).await?;
            assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
            assert!(response.contains("admin_protected"), "{path}: {response}");
        }
        Ok(())
    })
    .await?;
    mock_admin.assert_async().await;
    Ok(())
}

/// Sends a GET request with the path exactly as written, because an HTTP client library removes
/// the dot segments before it sends the request. Returns the whole response.
async fn raw_get(addr: std::net::SocketAddr, path: &str) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}
