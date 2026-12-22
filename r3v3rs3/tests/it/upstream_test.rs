use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};
use r3v3rs3::server::{ServerChannels, rpc::proxies::GetProxyStatus};
use r3v3rs3_api::{
    cache::CacheConfig,
    client_ip::ClientIpConfig,
    multiaddr::Multiaddr,
    port::UpstreamServer,
    proxy::{CustomErrorPage, HttpProxy, ProxyKind, Route, Server, TcpProxy, UdpProxy},
    traffic::AccessLogQuery,
    upstream::{
        CircuitBreaker, HealthCheck, LoadBalancing, RetryOn, RetryPolicy, StickyCookie,
        UpstreamTimeouts,
    },
};
use std::{
    collections::HashMap,
    future::{Future, IntoFuture},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream, UdpSocket},
    time::timeout,
};
use url::Url;

use crate::common;
use common::{TestPort, TestStorage, serve_http_upstream};
use common::{alloc_tcp_port, alloc_udp_port, http_route, port_entry, proxy_entry, with_server};
use common::{call, closed_tcp_port};

/// Starts a listener that accepts TCP connections and never sends a byte, so a TLS handshake
/// with it does not finish.
async fn start_silent_upstream() -> anyhow::Result<TestPort> {
    let port = alloc_tcp_port().await?;
    let listener = TcpListener::bind(port.socket_addr()).await?;
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
        }
    });
    Ok(port)
}

/// Starts an HTTP upstream server that answers every request with its name. The response can be
/// cached for a minute.
async fn start_named_upstream(name: &'static str) -> anyhow::Result<Url> {
    serve_http_upstream(
        Router::new().fallback(move || async move { ([("cache-control", "max-age=60")], name) }),
    )
    .await
}

/// Starts an HTTP upstream server that answers `/health` with 500 and every other request with
/// its name.
async fn start_failing_health_upstream(name: &'static str) -> anyhow::Result<Url> {
    let unhealthy = get(|| async { StatusCode::INTERNAL_SERVER_ERROR });
    serve_http_upstream(
        Router::new()
            .route("/health", unhealthy)
            .fallback(move || async move { name }),
    )
    .await
}

/// Starts a TCP upstream server that sends its name and closes each connection.
async fn start_named_tcp_upstream(name: &'static str) -> anyhow::Result<TestPort> {
    let port = alloc_tcp_port().await?;
    let listener = TcpListener::bind(port.socket_addr()).await?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.write_all(name.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Ok(port)
}

/// Starts a TCP upstream server that writes its name and keeps the connection open until closed.
async fn start_held_tcp_upstream(name: &'static str) -> anyhow::Result<TestPort> {
    let port = alloc_tcp_port().await?;
    let listener = TcpListener::bind(port.socket_addr()).await?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.write_all(name.as_bytes()).await;
                let mut buf = [0u8; 1];
                let _ = stream.read(&mut buf).await;
            });
        }
    });
    Ok(port)
}

/// Starts a UDP upstream server that answers each packet with its name.
async fn start_named_udp_upstream(name: &'static str) -> anyhow::Result<TestPort> {
    let port = alloc_udp_port().await?;
    let socket = UdpSocket::bind(port.socket_addr()).await?;
    tokio::spawn(async move {
        let mut buf = [0; 64];
        while let Ok((_, addr)) = socket.recv_from(&mut buf).await {
            let _ = socket.send_to(name.as_bytes(), addr).await;
        }
    });
    Ok(port)
}

fn timeouts(connect: Duration, request: Duration) -> UpstreamTimeouts {
    UpstreamTimeouts { connect, request }
}

fn no_passive_check() -> HealthCheck {
    HealthCheck {
        max_fails: 0,
        ..Default::default()
    }
}

/// Builds a storage with one port and one proxy for each `(id, listen, kind)`. The id of the
/// port is the id of the proxy with a `p` suffix.
fn storage(proxies: Vec<(&str, Multiaddr, ProxyKind)>) -> TestStorage {
    let ports = proxies
        .iter()
        .map(|(id, listen, _)| port_entry(&format!("{id}p"), listen.clone()))
        .collect();
    let proxies = proxies
        .into_iter()
        .map(|(id, _, kind)| proxy_entry(id, &format!("{id}p"), kind))
        .collect();
    TestStorage::builder().ports(ports).proxies(proxies).build()
}

fn http(proxy: HttpProxy) -> ProxyKind {
    ProxyKind::Http(Box::new(proxy))
}

/// An HTTP proxy for `localhost` with one route to the servers.
fn balanced_http(
    urls: &[Url],
    load_balancing: LoadBalancing,
    health_check: HealthCheck,
) -> ProxyKind {
    let servers = urls
        .iter()
        .map(|url| Server::new(url.as_str().parse().unwrap()))
        .collect();
    http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers,
            ..http_route("/", urls[0].as_str(), None)
        }],
        load_balancing,
        health_check,
        ..Default::default()
    })
}

fn tcp_servers(ports: &[&TestPort]) -> Vec<UpstreamServer> {
    ports
        .iter()
        .map(|port| UpstreamServer::new(port.multiaddr_tcp()))
        .collect()
}

async fn get_body(url: Url) -> anyhow::Result<String> {
    Ok(reqwest::get(url).await?.error_for_status()?.text().await?)
}

async fn read_name(addr: SocketAddr) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    let mut name = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut name)).await??;
    Ok(name)
}

/// Waits until the server listens on every port. The server binds its ports in a spawned task,
/// so a request sent at once can find no listener yet.
async fn wait_for_ports(ports: &[&TestPort]) -> anyhow::Result<()> {
    for port in ports {
        common::wait_for_listener(port.socket_addr()).await?;
    }
    Ok(())
}

/// Reads a server name `times` times, and counts the answers of each server.
async fn count_names<F, Fut>(times: usize, read: F) -> anyhow::Result<HashMap<String, usize>>
where
    F: Fn() -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    let mut counts = HashMap::new();
    for _ in 0..times {
        *counts.entry(read().await?).or_default() += 1;
    }
    Ok(counts)
}

fn counts(pairs: &[(&str, usize)]) -> HashMap<String, usize> {
    pairs
        .iter()
        .map(|(name, count)| (name.to_string(), *count))
        .collect()
}

#[tokio::test]
async fn http_request_timeout_returns_gateway_timeout() -> anyhow::Result<()> {
    let upstream_port = alloc_tcp_port().await?;
    let proxy_port = alloc_tcp_port().await?;
    let app = Router::new().route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            "slow"
        }),
    );
    let listener = TcpListener::bind(upstream_port.socket_addr()).await?;
    tokio::spawn(axum::serve(listener, app).into_future());

    let upstream = upstream_port.http_url("/");
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![
            Route {
                timeouts: Some(timeouts(Duration::from_secs(10), Duration::from_secs(5))),
                ..http_route("/patient", upstream.as_str(), None)
            },
            http_route("/", upstream.as_str(), None),
        ],
        timeouts: timeouts(Duration::from_secs(10), Duration::from_millis(200)),
        ..Default::default()
    };
    let config = storage(vec![("reqtime", proxy_port.multiaddr_http(), http(proxy))]);

    with_server(config, |_| async move {
        let started = Instant::now();
        let resp = reqwest::get(proxy_port.http_url("/slow")).await?;
        assert_eq!(resp.status(), 504);
        assert!(started.elapsed() < Duration::from_secs(1));

        let resp = reqwest::get(proxy_port.http_url("/patient/slow")).await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.text().await?, "slow");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_connect_timeout_covers_the_tls_handshake() -> anyhow::Result<()> {
    let upstream_port = start_silent_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;

    let upstream = format!("https://localhost:{}/", upstream_port.socket_addr().port());
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream, None)],
        // The request timeout is disabled, so only the connect timeout can end the request.
        timeouts: timeouts(Duration::from_millis(300), Duration::ZERO),
        ..Default::default()
    };
    let config = storage(vec![("connto", proxy_port.multiaddr_http(), http(proxy))]);

    with_server(config, |_| async move {
        let request = reqwest::get(proxy_port.http_url("/"));
        let resp = timeout(Duration::from_secs(5), request).await??;
        assert_eq!(resp.status(), 504);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn tcp_connect_timeout_closes_the_client_connection() -> anyhow::Result<()> {
    let upstream_port = start_silent_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;

    let tcp = TcpProxy {
        upstream_servers: vec![UpstreamServer::new(
            format!(
                "/dns/localhost/tcp/{}/tls",
                upstream_port.socket_addr().port()
            )
            .parse()
            .unwrap(),
        )],
        connect_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let config = storage(vec![(
        "tcptime",
        proxy_port.multiaddr_tcp(),
        ProxyKind::Tcp(tcp),
    )]);

    with_server(config, |_| async move {
        let mut client = TcpStream::connect(proxy_port.socket_addr()).await?;
        let mut buf = [0; 16];
        let read = timeout(Duration::from_secs(5), client.read(&mut buf)).await?;
        assert_eq!(read.unwrap_or(0), 0);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_load_balancing_policies() -> anyhow::Result<()> {
    let urls = [
        start_named_upstream("a").await?,
        start_named_upstream("b").await?,
    ];
    let round_robin_port = alloc_tcp_port().await?;
    let first_port = alloc_tcp_port().await?;
    let config = storage(vec![
        (
            "httprr",
            round_robin_port.multiaddr_http(),
            balanced_http(&urls, LoadBalancing::RoundRobin, HealthCheck::default()),
        ),
        (
            "httpfst",
            first_port.multiaddr_http(),
            balanced_http(&urls, LoadBalancing::First, HealthCheck::default()),
        ),
    ]);

    with_server(config, |_| async move {
        wait_for_ports(&[&round_robin_port, &first_port]).await?;
        let round_robin = count_names(4, || get_body(round_robin_port.http_url("/"))).await?;
        assert_eq!(round_robin, counts(&[("a", 2), ("b", 2)]));

        let first = count_names(3, || get_body(first_port.http_url("/"))).await?;
        assert_eq!(first, counts(&[("a", 3)]));
        Ok(())
    })
    .await
}

/// The first server refuses the connection, so a request without a body goes to the next
/// server. A request with a body is not sent again.
async fn check_retry_without_body(port: &TestPort) -> anyhow::Result<()> {
    let retried = count_names(2, || get_body(port.http_url("/"))).await?;
    assert_eq!(retried, counts(&[("live", 2)]));
    let resp = reqwest::Client::new()
        .post(port.http_url("/"))
        .body("data")
        .send()
        .await?;
    assert_eq!(resp.status(), 502);
    Ok(())
}

/// After one failure, the passive health check moves the first server behind the second
/// server, so the next request with a body reaches the second server.
async fn check_passive_reorder(port: &TestPort) -> anyhow::Result<()> {
    assert_eq!(get_body(port.http_url("/")).await?, "live");
    let resp = reqwest::Client::new()
        .post(port.http_url("/"))
        .body("data")
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await?, "live");
    Ok(())
}

#[tokio::test]
async fn http_failover_and_passive_health_check() -> anyhow::Result<()> {
    let urls = [
        closed_tcp_port().http_url("/"),
        start_named_upstream("live").await?,
    ];
    let retry_port = alloc_tcp_port().await?;
    let passive_port = alloc_tcp_port().await?;
    let config = storage(vec![
        (
            "retry",
            retry_port.multiaddr_http(),
            balanced_http(&urls, LoadBalancing::First, no_passive_check()),
        ),
        (
            "passive",
            passive_port.multiaddr_http(),
            balanced_http(&urls, LoadBalancing::First, HealthCheck::default()),
        ),
    ]);

    with_server(config, |_| async move {
        check_retry_without_body(&retry_port).await?;
        check_passive_reorder(&passive_port).await
    })
    .await
}

/// Requests the URL until the answer is `expected`, for up to five seconds.
async fn wait_for_body(url: Url, expected: &str) -> anyhow::Result<()> {
    let mut body = String::new();
    for _ in 0..50 {
        body = get_body(url.clone()).await?;
        if body == expected {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the last answer was {body:?}, not {expected:?}")
}

/// The address, the health and the last error of each upstream server of a proxy.
async fn upstream_health(
    channels: &mut ServerChannels,
    id: &str,
) -> anyhow::Result<Vec<(String, bool, Option<String>)>> {
    let status = call(channels, GetProxyStatus { id: id.parse()? }).await??;
    Ok(status
        .upstreams
        .into_iter()
        .map(|server| (server.addr, server.healthy, server.last_error))
        .collect())
}

#[tokio::test]
async fn active_health_check_marks_a_failing_server_unhealthy() -> anyhow::Result<()> {
    let urls = [
        start_failing_health_upstream("sick").await?,
        start_named_upstream("live").await?,
    ];
    let proxy_port = alloc_tcp_port().await?;
    // The passive check is disabled, so only the active check can move the first server.
    let health_check = HealthCheck {
        max_fails: 0,
        interval: Duration::from_millis(200),
        timeout: Duration::from_secs(1),
        path: "/health".into(),
        ..Default::default()
    };
    let config = storage(vec![(
        "active",
        proxy_port.multiaddr_http(),
        balanced_http(&urls, LoadBalancing::First, health_check),
    )]);

    // The failing server is unhealthy and its last error names the status it answered; the
    // healthy server has no error.
    with_server(config, |mut channels| async move {
        wait_for_body(proxy_port.http_url("/"), "live").await?;
        let health = upstream_health(&mut channels, "active").await?;
        let [(sick_addr, sick, sick_error), live] = health.as_slice() else {
            anyhow::bail!("expected two servers: {health:?}");
        };
        assert_eq!((sick_addr.as_str(), *sick), (urls[0].as_str(), false));
        let sick_error = sick_error.as_deref().unwrap_or_default();
        assert!(sick_error.contains("500"), "{sick_error}");
        assert_eq!(live, &(urls[1].to_string(), true, None));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn cache_key_does_not_depend_on_the_upstream_server() -> anyhow::Result<()> {
    let urls = [
        start_named_upstream("a").await?,
        start_named_upstream("b").await?,
    ];
    let proxy_port = alloc_tcp_port().await?;
    let ProxyKind::Http(mut proxy) =
        balanced_http(&urls, LoadBalancing::RoundRobin, HealthCheck::default())
    else {
        unreachable!();
    };
    proxy.cache = CacheConfig {
        enabled: true,
        ..Default::default()
    };
    let config = storage(vec![(
        "cachelb",
        proxy_port.multiaddr_http(),
        ProxyKind::Http(proxy),
    )]);

    with_server(config, |_| async move {
        let x_cache = |resp: &reqwest::Response| resp.headers().get("x-cache").cloned();
        let first = reqwest::get(proxy_port.http_url("/page")).await?;
        assert_eq!(
            x_cache(&first).as_ref().map(|v| v.as_bytes()),
            Some(&b"MISS"[..])
        );
        let body = first.text().await?;

        let second = reqwest::get(proxy_port.http_url("/page")).await?;
        assert_eq!(
            x_cache(&second).as_ref().map(|v| v.as_bytes()),
            Some(&b"HIT"[..])
        );
        assert_eq!(second.text().await?, body);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn tcp_load_balancing_and_failover() -> anyhow::Result<()> {
    let a = start_named_tcp_upstream("a").await?;
    let b = start_named_tcp_upstream("b").await?;
    let closed = closed_tcp_port();
    let round_robin_port = alloc_tcp_port().await?;
    let failover_port = alloc_tcp_port().await?;
    let round_robin = TcpProxy {
        upstream_servers: tcp_servers(&[&a, &b]),
        ..Default::default()
    };
    let failover = TcpProxy {
        upstream_servers: tcp_servers(&[&closed, &a]),
        load_balancing: LoadBalancing::First,
        health_check: no_passive_check(),
        ..Default::default()
    };
    let config = storage(vec![
        (
            "tcprr",
            round_robin_port.multiaddr_tcp(),
            ProxyKind::Tcp(round_robin),
        ),
        (
            "tcpfo",
            failover_port.multiaddr_tcp(),
            ProxyKind::Tcp(failover),
        ),
    ]);

    with_server(config, |_| async move {
        let round_robin = count_names(4, || read_name(round_robin_port.socket_addr())).await?;
        assert_eq!(round_robin, counts(&[("a", 2), ("b", 2)]));

        let failover = count_names(2, || read_name(failover_port.socket_addr())).await?;
        assert_eq!(failover, counts(&[("a", 2)]));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn udp_sessions_use_the_servers_in_turn() -> anyhow::Result<()> {
    let servers = [
        start_named_udp_upstream("a").await?,
        start_named_udp_upstream("b").await?,
    ];
    let proxy_port = alloc_udp_port().await?;
    let udp = UdpProxy {
        upstream_servers: servers
            .iter()
            .map(|port| UpstreamServer::new(port.multiaddr_udp()))
            .collect(),
        ..Default::default()
    };
    let config = storage(vec![(
        "udprr",
        proxy_port.multiaddr_udp(),
        ProxyKind::Udp(udp),
    )]);

    with_server(config, |_| async move {
        let proxy = proxy_port.socket_addr();
        let mut names = Vec::new();
        for _ in 0..2 {
            let client = UdpSocket::bind(SocketAddr::new(proxy.ip(), 0)).await?;
            // A session keeps its server, so both packets of a client reach the same server.
            for _ in 0..2 {
                client.send_to(b"ping", proxy).await?;
                let mut buf = [0; 64];
                let (size, _) =
                    timeout(Duration::from_secs(5), client.recv_from(&mut buf)).await??;
                names.push(String::from_utf8_lossy(&buf[..size]).to_string());
            }
        }
        assert_eq!(names[0], names[1]);
        assert_eq!(names[2], names[3]);
        assert_ne!(names[0], names[2]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_weights_split_requests() -> anyhow::Result<()> {
    let a = start_named_upstream("a").await?;
    let b = start_named_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let servers = vec![
        Server {
            weight: 3,
            ..Server::new(a.as_str().parse()?)
        },
        Server::new(b.as_str().parse()?),
    ];
    let proxy = http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers,
            ..Default::default()
        }],
        ..Default::default()
    });
    let config = storage(vec![("httpwt", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let names = count_names(8, || get_body(proxy_port.http_url("/"))).await?;
        assert_eq!(names, counts(&[("a", 6), ("b", 2)]));
        Ok(())
    })
    .await
}

/// The servers with the weight of the first set to zero.
fn drained_first(mut servers: Vec<UpstreamServer>) -> Vec<UpstreamServer> {
    if let Some(first) = servers.first_mut() {
        first.weight = 0;
    }
    servers
}

/// A TCP and a UDP proxy, each with the servers `a` and `b`, where `a` has the weight zero.
async fn drained_proxies() -> anyhow::Result<(TestStorage, TestPort, TestPort)> {
    let tcp_a = start_named_tcp_upstream("a").await?;
    let tcp_b = start_named_tcp_upstream("b").await?;
    let udp_a = start_named_udp_upstream("a").await?;
    let udp_b = start_named_udp_upstream("b").await?;
    let tcp_port = alloc_tcp_port().await?;
    let udp_port = alloc_udp_port().await?;
    let tcp = TcpProxy {
        upstream_servers: drained_first(tcp_servers(&[&tcp_a, &tcp_b])),
        ..Default::default()
    };
    let udp = UdpProxy {
        upstream_servers: drained_first(vec![
            UpstreamServer::new(udp_a.multiaddr_udp()),
            UpstreamServer::new(udp_b.multiaddr_udp()),
        ]),
        ..Default::default()
    };
    let config = storage(vec![
        ("tcpdrn", tcp_port.multiaddr_tcp(), ProxyKind::Tcp(tcp)),
        ("udpdrn", udp_port.multiaddr_udp(), ProxyKind::Udp(udp)),
    ]);
    Ok((config, tcp_port, udp_port))
}

#[tokio::test]
async fn tcp_and_udp_servers_with_weight_zero_get_no_traffic() -> anyhow::Result<()> {
    let (config, tcp_port, udp_port) = drained_proxies().await?;
    with_server(config, |_| async move {
        let names = count_names(4, || read_name(tcp_port.socket_addr())).await?;
        assert_eq!(names, counts(&[("b", 4)]));
        let names = count_names(3, || read_udp_name(udp_port.socket_addr())).await?;
        assert_eq!(names, counts(&[("b", 3)]));
        Ok(())
    })
    .await
}

/// Sends one datagram from a new socket and reads the name that answers.
async fn read_udp_name(proxy: SocketAddr) -> anyhow::Result<String> {
    let client = UdpSocket::bind(SocketAddr::new(proxy.ip(), 0)).await?;
    client.send_to(b"ping", proxy).await?;
    let mut buf = [0; 64];
    let (size, _) = timeout(Duration::from_secs(5), client.recv_from(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf[..size]).into_owned())
}

/// Starts an HTTP upstream server that answers 503 while `failing` is true, and its name
/// otherwise.
async fn start_switchable_upstream(
    name: &'static str,
    failing: Arc<AtomicBool>,
) -> anyhow::Result<Url> {
    serve_http_upstream(Router::new().fallback(move || {
        let failing = failing.clone();
        async move {
            if failing.load(Ordering::SeqCst) {
                (StatusCode::SERVICE_UNAVAILABLE, "down").into_response()
            } else {
                name.into_response()
            }
        }
    }))
    .await
}

/// The status and the body of a GET request.
async fn status_and_body(url: Url) -> anyhow::Result<(u16, String)> {
    let res = reqwest::get(url).await?;
    Ok((res.status().as_u16(), res.text().await?))
}

/// Two answers of 503 from `a` open the circuit of each route: the first route then answers
/// from `b`, and the route with `a` alone answers without contacting it.
async fn check_open_circuits(port: &TestPort) -> anyhow::Result<()> {
    for path in ["/", "/", "/solo", "/solo"] {
        let answer = status_and_body(port.http_url(path)).await?;
        assert_eq!(answer, (503, "down".to_string()), "{path}");
    }
    let answer = status_and_body(port.http_url("/")).await?;
    assert_eq!(answer, (200, "b".to_string()));
    let (status, body) = status_and_body(port.http_url("/solo")).await?;
    assert_eq!(status, 503);
    assert_ne!(body, "down", "the proxy answers without contacting a");
    Ok(())
}

/// The proxy with two routes and a circuit breaker that opens for one second.
fn breaker_proxy(a: &Url, b: &Url) -> anyhow::Result<ProxyKind> {
    Ok(http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![
            Route {
                servers: vec![
                    Server::new(a.as_str().parse()?),
                    Server::new(b.as_str().parse()?),
                ],
                ..Default::default()
            },
            Route {
                path: "/solo".into(),
                servers: vec![Server::new(a.as_str().parse()?)],
                ..Default::default()
            },
        ],
        load_balancing: LoadBalancing::First,
        health_check: no_passive_check(),
        circuit_breaker: CircuitBreaker {
            enabled: true,
            failure_ratio: 50,
            min_requests: 2,
            window: Duration::from_secs(10),
            open_duration: Duration::from_secs(1),
        },
        ..Default::default()
    }))
}

#[tokio::test]
async fn http_circuit_breaker_opens_and_recovers() -> anyhow::Result<()> {
    let failing = Arc::new(AtomicBool::new(true));
    let a = start_switchable_upstream("a", failing.clone()).await?;
    let b = start_named_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = breaker_proxy(&a, &b)?;
    let config = storage(vec![("breaker", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        // Each route has its own circuit.
        check_open_circuits(&proxy_port).await?;

        // After the open duration, a trial request reaches a and closes the circuit.
        failing.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let names = count_names(2, || get_body(proxy_port.http_url("/"))).await?;
        assert_eq!(names, counts(&[("a", 2)]));
        Ok(())
    })
    .await
}

/// Starts an HTTP upstream server that answers every request with the request body.
async fn start_echo_upstream() -> anyhow::Result<Url> {
    serve_http_upstream(Router::new().fallback(|body: String| async move { body })).await
}

fn retry(attempts: u8, retry_on: &[RetryOn], replay_body_limit: u64) -> RetryPolicy {
    RetryPolicy {
        attempts,
        retry_on: retry_on.to_vec(),
        replay_body_limit,
    }
}

/// An HTTP proxy for `localhost` with one route to the servers, the first server policy, no
/// passive health check and the retry policy.
fn retrying_http(urls: &[Url], retry: RetryPolicy) -> ProxyKind {
    let servers = urls
        .iter()
        .map(|url| Server::new(url.as_str().parse().unwrap()))
        .collect();
    http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers,
            ..Default::default()
        }],
        load_balancing: LoadBalancing::First,
        health_check: no_passive_check(),
        retry,
        ..Default::default()
    })
}

#[tokio::test]
async fn http_retries_503_only_for_idempotent_requests() -> anyhow::Result<()> {
    let down = start_switchable_upstream("a", Arc::new(AtomicBool::new(true))).await?;
    let live = start_named_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = retrying_http(&[down, live], retry(2, &[RetryOn::Http503], 0));
    let config = storage(vec![("rtry503", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        assert_eq!(get_body(proxy_port.http_url("/")).await?, "b");

        let client = reqwest::Client::new();
        let resp = client.post(proxy_port.http_url("/")).send().await?;
        assert_eq!(resp.status(), 503);
        assert_eq!(resp.text().await?, "down");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_replays_a_body_up_to_the_limit() -> anyhow::Result<()> {
    let closed = closed_tcp_port();
    let refused = closed.http_url("/");
    let echo = start_echo_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = retrying_http(&[refused, echo], retry(2, &[RetryOn::Connect], 8));
    let config = storage(vec![("replay", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let client = reqwest::Client::new();
        let small = client
            .post(proxy_port.http_url("/"))
            .body("12345678")
            .send()
            .await?;
        assert_eq!(small.status(), 200);
        assert_eq!(small.text().await?, "12345678");

        let large = client
            .post(proxy_port.http_url("/"))
            .body("123456789")
            .send()
            .await?;
        assert_eq!(large.status(), 502);
        Ok(())
    })
    .await
}

/// Starts an HTTP upstream server that answers every request with its name and the `Cookie`
/// header of the request, or `-` without the header.
async fn start_cookie_upstream(name: &'static str) -> anyhow::Result<Url> {
    serve_http_upstream(
        Router::new().fallback(move |headers: axum::http::HeaderMap| async move {
            let cookie = headers
                .get("cookie")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("-")
                .to_string();
            format!("{name} {cookie}")
        }),
    )
    .await
}

/// An HTTP proxy for `localhost` with one route to the servers, sticky sessions, no passive
/// health check and the circuit breaker.
fn sticky_http(
    urls: &[Url],
    load_balancing: LoadBalancing,
    circuit_breaker: CircuitBreaker,
) -> ProxyKind {
    let ProxyKind::Http(proxy) = balanced_http(urls, load_balancing, no_passive_check()) else {
        unreachable!();
    };
    http(HttpProxy {
        circuit_breaker,
        sticky: StickyCookie {
            enabled: true,
            ..Default::default()
        },
        ..*proxy
    })
}

/// Sends `GET` with the `Cookie` header, and returns the status, the body and the `name=value`
/// part of the `Set-Cookie` header.
async fn get_with_cookie(
    url: Url,
    cookie: Option<&str>,
) -> anyhow::Result<(u16, String, Option<String>)> {
    let mut request = reqwest::Client::new().get(url);
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    let res = request.send().await?;
    let set_cookie = res
        .headers()
        .get("set-cookie")
        .map(|value| value.to_str())
        .transpose()?
        .and_then(|value| value.split(';').next())
        .map(str::to_string);
    Ok((res.status().as_u16(), res.text().await?, set_cookie))
}

#[tokio::test]
async fn sticky_cookie_pins_the_client() -> anyhow::Result<()> {
    let urls = [
        start_cookie_upstream("a").await?,
        start_cookie_upstream("b").await?,
    ];
    let proxy_port = alloc_tcp_port().await?;
    let proxy = sticky_http(&urls, LoadBalancing::RoundRobin, CircuitBreaker::default());
    let config = storage(vec![("sticky", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let url = || proxy_port.http_url("/");
        let (status, body, cookie) = get_with_cookie(url(), None).await?;
        assert_eq!(status, 200);
        let (server, received) = body.split_once(' ').unwrap();
        assert_eq!(received, "-");
        let cookie = cookie.unwrap();
        assert!(cookie.starts_with("r3v3rs3_affinity="), "{cookie}");

        // Round robin alone would alternate the servers. The upstream server receives only the
        // other cookies, and a client that keeps its server gets no new cookie.
        let header = format!("theme=dark; {cookie}");
        for _ in 0..4 {
            let answer = get_with_cookie(url(), Some(&header)).await?;
            assert_eq!(answer, (200, format!("{server} theme=dark"), None));
        }

        let (_, body, cookie) = get_with_cookie(url(), Some("r3v3rs3_affinity=forged")).await?;
        assert!(body.ends_with(" -"), "{body}");
        assert!(cookie.is_some());
        Ok(())
    })
    .await
}

#[tokio::test]
async fn sticky_cookie_moves_when_the_circuit_opens() -> anyhow::Result<()> {
    let failing = Arc::new(AtomicBool::new(false));
    let a = start_switchable_upstream("a", failing.clone()).await?;
    let b = start_named_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let circuit_breaker = CircuitBreaker {
        enabled: true,
        failure_ratio: 50,
        min_requests: 1,
        window: Duration::from_secs(10),
        open_duration: Duration::from_secs(60),
    };
    let proxy = sticky_http(&[a, b], LoadBalancing::First, circuit_breaker);
    let config = storage(vec![("stkmove", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let url = || proxy_port.http_url("/");
        let (_, body, first) = get_with_cookie(url(), None).await?;
        assert_eq!(body, "a");
        let first = first.unwrap();

        // The 503 answer of a opens its circuit, and the client keeps its cookie.
        failing.store(true, Ordering::SeqCst);
        let answer = get_with_cookie(url(), Some(&first)).await?;
        assert_eq!(answer, (503, "down".to_string(), None));

        let (status, body, second) = get_with_cookie(url(), Some(&first)).await?;
        assert_eq!((status, body.as_str()), (200, "b"));
        let second = second.unwrap();
        assert_ne!(second, first);

        let answer = get_with_cookie(url(), Some(&second)).await?;
        assert_eq!(answer, (200, "b".to_string(), None));
        Ok(())
    })
    .await
}

#[tokio::test]
async fn tcp_client_ip_hash_keeps_the_client_on_one_server() -> anyhow::Result<()> {
    let a = start_named_tcp_upstream("a").await?;
    let b = start_named_tcp_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let tcp = TcpProxy {
        upstream_servers: tcp_servers(&[&a, &b]),
        load_balancing: LoadBalancing::ClientIpHash,
        ..Default::default()
    };
    let config = storage(vec![(
        "tcphash",
        proxy_port.multiaddr_tcp(),
        ProxyKind::Tcp(tcp),
    )]);

    with_server(config, |_| async move {
        let names = count_names(6, || read_name(proxy_port.socket_addr())).await?;
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(names.values().sum::<usize>(), 6);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn http_one_attempt_disables_retries() -> anyhow::Result<()> {
    let closed = closed_tcp_port();
    let refused = closed.http_url("/");
    let live = start_named_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = retrying_http(&[refused, live], retry(1, &[RetryOn::Connect], 0));
    let config = storage(vec![("noretry", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let resp = reqwest::get(proxy_port.http_url("/")).await?;
        assert_eq!(resp.status(), 502);
        Ok(())
    })
    .await
}

async fn read_one_char(stream: &mut TcpStream) -> anyhow::Result<char> {
    let mut buf = [0u8; 1];
    timeout(Duration::from_secs(5), stream.read_exact(&mut buf)).await??;
    Ok(buf[0] as char)
}

/// Waits until the proxy counts no active connection on its upstream server at `index`.
async fn wait_until_released(
    channels: &mut ServerChannels,
    id: &str,
    index: usize,
) -> anyhow::Result<()> {
    for _ in 0..50 {
        let status = call(channels, GetProxyStatus { id: id.parse()? }).await??;
        if status.upstreams[index].active_connections == 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the proxy did not release upstream server {index}")
}

#[tokio::test]
async fn tcp_least_conn_balances_by_active_connections() -> anyhow::Result<()> {
    let a = start_held_tcp_upstream("a").await?;
    let b = start_held_tcp_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let tcp = TcpProxy {
        upstream_servers: tcp_servers(&[&a, &b]),
        load_balancing: LoadBalancing::LeastConn,
        ..Default::default()
    };
    let config = storage(vec![(
        "tcplc",
        proxy_port.multiaddr_tcp(),
        ProxyKind::Tcp(tcp),
    )]);

    with_server(config, |mut channels| async move {
        // First connection goes to a (index 0).
        let mut s1 = TcpStream::connect(proxy_port.socket_addr()).await?;
        assert_eq!(read_one_char(&mut s1).await?, 'a');

        // With a active, second connection must go to b.
        let mut s2 = TcpStream::connect(proxy_port.socket_addr()).await?;
        assert_eq!(read_one_char(&mut s2).await?, 'b');

        // Close connection 2 (releasing b). With a still active and b idle, the next connection
        // must go to b; round robin would send it to a.
        drop(s2);
        wait_until_released(&mut channels, "tcplc", 1).await?;
        let mut s3 = TcpStream::connect(proxy_port.socket_addr()).await?;
        assert_eq!(read_one_char(&mut s3).await?, 'b');

        drop(s1);
        drop(s3);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn sticky_cookie_route_override_sets_custom_cookie() -> anyhow::Result<()> {
    let a = start_cookie_upstream("a").await?;
    let b = start_cookie_upstream("b").await?;
    let proxy_port = alloc_tcp_port().await?;
    let servers = vec![
        Server::new(a.as_str().parse()?),
        Server::new(b.as_str().parse()?),
    ];
    let proxy = http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![
            Route {
                path: "/custom".into(),
                servers: servers.clone(),
                sticky: Some(StickyCookie {
                    enabled: true,
                    name: "custom_sticky".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Route {
                servers,
                ..Default::default()
            },
        ],
        sticky: StickyCookie {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    });
    let config = storage(vec![("stkovr", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        let (status, _, cookie) = get_with_cookie(proxy_port.http_url("/"), None).await?;
        assert_eq!(status, 200);
        assert!(cookie.is_none(), "default route should not set cookie");

        let (status, _, cookie) = get_with_cookie(proxy_port.http_url("/custom"), None).await?;
        assert_eq!(status, 200);
        let cookie = cookie.expect("route override should set cookie");
        assert!(cookie.starts_with("custom_sticky="), "{cookie}");
        Ok(())
    })
    .await
}

/// The request timeout of the upload tests.
const UPLOAD_TIMEOUT: Duration = Duration::from_millis(300);

/// A body length above 16 KiB. The proxy streams such a body to the upstream server, and reads
/// a smaller one whole for the traffic log before it picks the route.
const STREAMED_LENGTH: usize = 32 * 1024;

/// An HTTP proxy for `localhost` with one route to the servers, the first server policy and the
/// request timeout of the upload tests.
fn upload_proxy(upstreams: &[Url], health_check: HealthCheck) -> ProxyKind {
    let servers = upstreams
        .iter()
        .map(|url| Server::new(url.as_str().parse().unwrap()))
        .collect();
    http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers,
            ..Default::default()
        }],
        load_balancing: LoadBalancing::First,
        timeouts: timeouts(Duration::from_secs(10), UPLOAD_TIMEOUT),
        health_check,
        ..Default::default()
    })
}

/// Starts an HTTP upstream server that reads the whole request body, waits for `delay`, and
/// answers with the length of the body.
async fn start_length_upstream(delay: Duration) -> anyhow::Result<Url> {
    serve_http_upstream(
        Router::new().fallback(move |body: axum::body::Bytes| async move {
            tokio::time::sleep(delay).await;
            body.len().to_string()
        }),
    )
    .await
}

/// Starts an upstream server that reads the start of each request and never reads the rest of
/// its body. Its small receive buffer fills fast, so the proxy cannot send more of the body.
async fn start_stuck_upstream() -> anyhow::Result<Url> {
    let port = alloc_tcp_port().await?;
    let socket = TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(4096)?;
    socket.bind(port.socket_addr())?;
    let listener = socket.listen(16)?;
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = [0u8; 1024];
            if stream.read(&mut head).await.is_ok() {
                open.push(stream);
            }
        }
    });
    Ok(port.http_url("/"))
}

/// Opens a connection to the proxy and sends the head of a `POST /` with a body of `length`
/// bytes. `close` asks the server to close the connection after the response.
async fn post_head(addr: SocketAddr, length: usize, close: bool) -> anyhow::Result<TcpStream> {
    let connection = if close { "close" } else { "keep-alive" };
    let head = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\nConnection: {connection}\r\n\r\n"
    );
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(head.as_bytes()).await?;
    Ok(stream)
}

/// Reads the response until the server closes the connection.
async fn read_until_close(stream: &mut TcpStream) -> anyhow::Result<String> {
    let mut response = Vec::new();
    timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await??;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

/// Reads the status line of the response.
async fn read_status_line<R: AsyncRead + Unpin>(reader: &mut R) -> anyhow::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    timeout(Duration::from_secs(5), async {
        while !line.ends_with(b"\r\n") && reader.read(&mut byte).await? == 1 {
            line.push(byte[0]);
        }
        anyhow::Ok(())
    })
    .await??;
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// Sends up to `size` bytes of body, and stops when the proxy closes the connection.
async fn write_until_refused(mut writer: impl AsyncWriteExt + Unpin, size: usize) {
    let chunk = vec![b'a'; 64 * 1024];
    let mut sent = 0;
    while sent < size && writer.write_all(&chunk).await.is_ok() {
        sent += chunk.len();
    }
}

/// A long upload whose body keeps moving passes, because the request timeout starts when the
/// body ends. The report this answers: a 101 MB upload behind a 60 s request timeout failed
/// with 504 after 61 s, while the same file sent in parts passed.
#[tokio::test]
async fn an_upload_longer_than_the_request_timeout_passes_while_its_body_moves()
-> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("uplong", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let started = Instant::now();
        let part = [b'a'; 2048];
        let mut stream = post_head(proxy_port.socket_addr(), part.len() * 12, true).await?;
        for _ in 0..12 {
            tokio::time::sleep(UPLOAD_TIMEOUT / 3).await;
            stream.write_all(&part).await?;
        }
        let response = read_until_close(&mut stream).await?;
        assert!(started.elapsed() > UPLOAD_TIMEOUT * 3);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with("\r\n\r\n24576"), "{response}");
        Ok(())
    })
    .await
}

/// A request timeout beyond the range of the clock is no limit. The API takes such a value,
/// because `300000000000years` parses as a duration, so an upload through the proxy must reach
/// the upstream server and get its answer instead of a closed connection.
#[tokio::test]
async fn a_request_timeout_beyond_the_clock_does_not_end_an_upload() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let request = r3v3rs3_api::duration::parse("300000000000years").map_err(anyhow::Error::msg)?;
    let proxy = http(HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![Route {
            servers: vec![Server::new(upstream.as_str().parse()?)],
            ..Default::default()
        }],
        timeouts: timeouts(Duration::from_secs(10), request),
        health_check: no_passive_check(),
        ..Default::default()
    });
    let proxy_port = alloc_tcp_port().await?;
    let config = storage(vec![("upclock", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let mut stream = post_head(proxy_port.socket_addr(), STREAMED_LENGTH, true).await?;
        stream.write_all(&[b'a'; STREAMED_LENGTH]).await?;
        let response = read_until_close(&mut stream).await?;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(
            response.ends_with(&format!("\r\n\r\n{STREAMED_LENGTH}")),
            "{response}"
        );
        Ok(())
    })
    .await
}

/// A client that stops in the middle of the body gets 408 Request Timeout: the server did not
/// receive a complete request within the time it waits (RFC 9110 §15.5.9). The connection
/// closes, because the rest of the body would be read as the next request.
#[tokio::test]
async fn a_client_that_stops_sending_the_body_gets_request_timeout() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("upstop", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let mut stream = post_head(proxy_port.socket_addr(), STREAMED_LENGTH, false).await?;
        stream.write_all(&[b'a'; 100]).await?;
        let response = read_until_close(&mut stream).await?;
        assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        Ok(())
    })
    .await
}

/// A client that stops in the middle of a small body gets 408 Request Timeout as well (RFC 9110
/// §15.5.9). The proxy reads a body of up to 16 KiB whole for the traffic log, and that read
/// must not wait for the client without a limit: a stalled client would hold the connection
/// forever.
#[tokio::test]
async fn a_client_that_stops_sending_a_small_body_gets_request_timeout() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("upsmall", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let mut stream = post_head(proxy_port.socket_addr(), 1000, false).await?;
        stream.write_all(&[b'a'; 100]).await?;
        let response = read_until_close(&mut stream).await?;
        assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        Ok(())
    })
    .await
}

/// A client that stops in the middle of a body that the retry policy copies into memory gets
/// 408 Request Timeout as well (RFC 9110 §15.5.9). The copy must not wait for the client
/// without a limit: a stalled client would hold the connection forever.
#[tokio::test]
async fn a_client_that_stops_a_replayed_body_gets_request_timeout() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers: vec![Server::new(upstream.as_str().parse().unwrap())],
            ..Default::default()
        }],
        timeouts: timeouts(Duration::from_secs(10), UPLOAD_TIMEOUT),
        health_check: no_passive_check(),
        retry: retry(2, &[RetryOn::Connect], 2 * STREAMED_LENGTH as u64),
        ..Default::default()
    });
    let config = storage(vec![("uprply", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let mut stream = post_head(proxy_port.socket_addr(), STREAMED_LENGTH, false).await?;
        stream.write_all(&[b'a'; 100]).await?;
        let response = read_until_close(&mut stream).await?;
        assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        Ok(())
    })
    .await
}

/// An upstream server that stops reading the body is a gateway timeout (RFC 9110 §15.6.5), not
/// a slow client.
#[tokio::test]
async fn an_upstream_that_stops_reading_the_body_is_a_gateway_timeout() -> anyhow::Result<()> {
    let upstream = start_stuck_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("upread", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let size = 64 * 1024 * 1024;
        let (mut reader, writer) = post_head(proxy_port.socket_addr(), size, true)
            .await?
            .into_split();
        let writing = tokio::spawn(write_until_refused(writer, size));
        let status = read_status_line(&mut reader).await?;
        writing.abort();
        assert!(status.starts_with("HTTP/1.1 504"), "{status}");
        Ok(())
    })
    .await
}

/// The request timeout still limits the wait for the response after the body ends (RFC 9110
/// §15.6.5).
#[tokio::test]
async fn a_late_answer_after_the_body_is_a_gateway_timeout() -> anyhow::Result<()> {
    let upstream = start_length_upstream(UPLOAD_TIMEOUT * 4).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("uplate", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let mut stream = post_head(proxy_port.socket_addr(), 100, true).await?;
        stream.write_all(&[b'a'; 100]).await?;
        let status = read_status_line(&mut stream).await?;
        assert!(status.starts_with("HTTP/1.1 504"), "{status}");
        Ok(())
    })
    .await
}

/// Clients that stop sending their bodies must not take the upstream server out of service for
/// every other client: a stalled body is the failure of the client, not of the server. With the
/// first server out of service, the last request would go to the second server.
#[tokio::test]
async fn stalled_uploads_do_not_count_as_failures_of_the_upstream() -> anyhow::Result<()> {
    let first = start_length_upstream(Duration::ZERO).await?;
    let second = start_named_upstream("second").await?;
    let proxy_port = alloc_tcp_port().await?;
    let health_check = HealthCheck {
        max_fails: 2,
        fail_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    let proxy = upload_proxy(&[first, second], health_check);
    let config = storage(vec![("upfail", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        for _ in 0..3 {
            let mut stream = post_head(proxy_port.socket_addr(), STREAMED_LENGTH, true).await?;
            stream.write_all(&[b'a'; 100]).await?;
            let response = read_until_close(&mut stream).await?;
            assert!(response.starts_with("HTTP/1.1 408"), "{response}");
        }
        assert_eq!(get_body(proxy_port.http_url("/")).await?, "0");
        Ok(())
    })
    .await
}

/// An HTTP proxy for `localhost` with one route to two servers, the first server policy, a
/// passive health check that takes a server out of service after two failures, and the body
/// size limit.
fn two_server_proxy(first: Url, second: Url, max_body_size: u64) -> ProxyKind {
    http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers: vec![
                Server::new(first.as_str().parse().unwrap()),
                Server::new(second.as_str().parse().unwrap()),
            ],
            ..Default::default()
        }],
        load_balancing: LoadBalancing::First,
        timeouts: timeouts(Duration::from_secs(10), Duration::from_secs(10)),
        health_check: HealthCheck {
            max_fails: 2,
            fail_timeout: Duration::from_secs(30),
            ..Default::default()
        },
        max_body_size,
        ..Default::default()
    })
}

/// Sends a chunked `POST /` with the raw chunked `body` and reads the response until the server
/// closes the connection.
async fn post_chunked(addr: SocketAddr, body: &[u8]) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(addr).await?;
    let head = "POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    read_until_close(&mut stream).await
}

/// One chunk of 4096 bytes and the last chunk.
fn chunk_of_4096() -> Vec<u8> {
    let mut body = b"1000\r\n".to_vec();
    body.extend_from_slice(&[b'a'; 4096]);
    body.extend_from_slice(b"\r\n0\r\n\r\n");
    body
}

/// Bodies larger than the limit of the proxy get 413 (RFC 9110 §15.5.14). The refusal is the
/// failure of the client, so it must not take the upstream server out of service for every
/// other client. With the first server out of service, the last request would go to the second
/// server.
#[tokio::test]
async fn oversized_bodies_do_not_count_as_failures_of_the_upstream() -> anyhow::Result<()> {
    let first = start_length_upstream(Duration::ZERO).await?;
    let second = start_named_upstream("second").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = two_server_proxy(first, second, 1024);
    let config = storage(vec![("upbig", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        for _ in 0..3 {
            let response = post_chunked(proxy_port.socket_addr(), &chunk_of_4096()).await?;
            assert!(response.starts_with("HTTP/1.1 413"), "{response}");
        }
        assert_eq!(get_body(proxy_port.http_url("/")).await?, "0");
        Ok(())
    })
    .await
}

/// A chunked body with an invalid chunk size line (RFC 9112 §7.1) is the failure of the
/// client, so it must not take the upstream server out of service for every other client.
#[tokio::test]
async fn malformed_bodies_do_not_count_as_failures_of_the_upstream() -> anyhow::Result<()> {
    let first = start_length_upstream(Duration::ZERO).await?;
    let second = start_named_upstream("second").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = two_server_proxy(first, second, 0);
    let config = storage(vec![("upbad", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        for _ in 0..3 {
            let response = post_chunked(proxy_port.socket_addr(), b"zz\r\n").await?;
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        }
        assert_eq!(get_body(proxy_port.http_url("/")).await?, "0");
        Ok(())
    })
    .await
}

/// A chunked body with an invalid chunk size line is malformed request syntax, so the client
/// gets 400 Bad Request (RFC 9110 §15.5.1), not a gateway error that blames the upstream server.
#[tokio::test]
async fn a_malformed_body_gets_bad_request() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = upload_proxy(&[upstream], no_passive_check());
    let config = storage(vec![("upsyn", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let response = post_chunked(proxy_port.socket_addr(), b"zz\r\n").await?;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        Ok(())
    })
    .await
}

/// A client that closes its side of the connection in the middle of a small body sent an
/// incomplete request (RFC 9112 §8), so it gets 400 Bad Request. The proxy must not send the
/// request to the upstream server without its body: the server would wait for the rest of the
/// body, and the failed request would take it out of service for every other client.
#[tokio::test]
async fn incomplete_small_bodies_do_not_count_as_failures_of_the_upstream() -> anyhow::Result<()> {
    let first = start_length_upstream(Duration::ZERO).await?;
    let second = start_named_upstream("second").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = two_server_proxy(first, second, 0);
    let config = storage(vec![("upcut", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        for _ in 0..3 {
            let mut stream = post_head(proxy_port.socket_addr(), 1000, true).await?;
            stream.write_all(&[b'a'; 100]).await?;
            stream.shutdown().await?;
            let response = read_until_close(&mut stream).await?;
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        }
        assert_eq!(get_body(proxy_port.http_url("/")).await?, "0");
        Ok(())
    })
    .await
}

/// A request body that is too large (RFC 9110 §15.5.14) or malformed (RFC 9110 §15.5.1) is the
/// failure of the client. The upstream error counters of the metrics must not count it, or any
/// client could raise the upstream error rate of a proxy at will.
#[tokio::test]
async fn client_body_failures_are_not_upstream_errors_in_the_metrics() -> anyhow::Result<()> {
    let first = start_length_upstream(Duration::ZERO).await?;
    let second = start_named_upstream("second").await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = two_server_proxy(first, second, 1024);
    let config = storage(vec![("upstat", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        let oversized = post_chunked(proxy_port.socket_addr(), &chunk_of_4096()).await?;
        assert!(oversized.starts_with("HTTP/1.1 413"), "{oversized}");
        let malformed = post_chunked(proxy_port.socket_addr(), b"zz\r\n").await?;
        assert!(malformed.starts_with("HTTP/1.1 400"), "{malformed}");
        let counted: Vec<_> = r3v3rs3::stats::snapshot_upstream_error_totals()
            .into_iter()
            .filter(|(proxy, _, errors)| proxy == "upstat" && *errors > 0)
            .collect();
        assert!(counted.is_empty(), "{counted:?}");
        Ok(())
    })
    .await
}

/// The custom error page of the proxy for 400 Bad Request.
const CUSTOM_400: &str = "<html><body>Custom 400 of the proxy</body></html>";

/// The client address that the loopback proxy in front of r3v3rs3 forwards.
const FORWARDED_CLIENT: &str = "203.0.113.7";

/// An HTTP proxy for `localhost` with one route to the server. It hides the branding, shows its
/// own page for 400, ends a stalled body after 300 ms, and trusts the client address that a
/// loopback proxy forwards.
fn page_proxy(upstream: Url) -> ProxyKind {
    http(HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![Route {
            servers: vec![Server::new(upstream.as_str().parse().unwrap())],
            ..Default::default()
        }],
        timeouts: timeouts(Duration::from_secs(10), Duration::from_millis(300)),
        health_check: no_passive_check(),
        hide_branding: true,
        error_pages: vec![CustomErrorPage {
            status: 400,
            body: CUSTOM_400.to_string(),
        }],
        client_ip: ClientIpConfig {
            trust_cdn: false,
            trusted_proxies: vec!["127.0.0.0/8".parse().unwrap()],
        },
        ..Default::default()
    })
}

/// Sends the head of a `POST /` with a body of 10 bytes, the forwarded client address and the
/// Turkish dark page preference of the client, then 4 bytes of the body.
async fn post_part_of_small_body(addr: SocketAddr) -> anyhow::Result<TcpStream> {
    let head = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\
         X-Forwarded-For: {FORWARDED_CLIENT}\r\nCookie: r3v3rs3_lang=tr; r3v3rs3_theme=dark\r\n\
         Connection: close\r\n\r\nabcd"
    );
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(head.as_bytes()).await?;
    Ok(stream)
}

/// Checks the answers to a small body that the client cuts (400) and to one that the client
/// stops sending (408).
async fn assert_small_body_answers(addr: SocketAddr) -> anyhow::Result<()> {
    let mut cut = post_part_of_small_body(addr).await?;
    cut.shutdown().await?;
    let cut = read_until_close(&mut cut).await?;
    assert!(cut.starts_with("HTTP/1.1 400"), "{cut}");
    assert!(cut.contains(CUSTOM_400), "{cut}");
    let mut stalled = post_part_of_small_body(addr).await?;
    let stalled = read_until_close(&mut stalled).await?;
    assert!(stalled.starts_with("HTTP/1.1 408"), "{stalled}");
    assert!(
        stalled.contains(r#"<html lang="tr" data-theme="dark">"#),
        "{stalled}"
    );
    assert!(!stalled.contains("Powered by r3v3rs3"), "{stalled}");
    Ok(())
}

/// The number of traffic records of the proxy `id` that name the forwarded client.
fn forwarded_records(id: &str) -> anyhow::Result<usize> {
    let query = AccessLogQuery {
        resource_id: Some(id.parse()?),
        ..Default::default()
    };
    let records = r3v3rs3::proxy::access_log::recent(&query);
    Ok(records
        .iter()
        .filter(|record| record.client_ip == FORWARDED_CLIENT)
        .count())
}

/// The proxy reads a body of up to 16 KiB before it sends the request, but the failure of that
/// body is still an answer of the route, like the failure of a larger body that streams. The
/// custom error page and the hidden branding of the proxy and the page language of the client
/// apply to it. The traffic log names the proxy and the client address that the trusted proxy
/// forwards: with the address of the proxy in front, a CDN edge would take the quarantine of a
/// hostile client.
#[tokio::test]
async fn a_failed_small_body_is_answered_by_its_route() -> anyhow::Result<()> {
    let upstream = start_length_upstream(Duration::ZERO).await?;
    let proxy_port = alloc_tcp_port().await?;
    let proxy = page_proxy(upstream);
    let config = storage(vec![("upsmall", proxy_port.multiaddr_http(), proxy)]);

    with_server(config, |_| async move {
        wait_for_ports(&[&proxy_port]).await?;
        assert_small_body_answers(proxy_port.socket_addr()).await?;
        let recorded = || async { Ok(forwarded_records("upsmall")? == 2) };
        common::wait_until(
            recorded,
            "upsmall has no two records of the forwarded client",
        )
        .await
    })
    .await
}
