use r3v3rs3_api::client_ip::ClientIpConfig;
use r3v3rs3_api::port::Port;
use r3v3rs3_api::port::PortEntry;
use r3v3rs3_api::port::PortOptions;
use r3v3rs3_api::priority::DEFAULT_MAX_BACKGROUND_CONCURRENCY;
use r3v3rs3_api::priority::{
    AdaptiveStreamController, MimePriorityRule, StreamPriority, StreamPriorityConfig,
    parse_rfc9218_priority, resolve_stream_priority,
};
use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Route, Server};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use common::{TestStorage, alloc_tcp_port, wait_for_listener, with_server};

#[tokio::test]
async fn test_rfc9218_spec_compliance() {
    // RFC 9218 dictionary syntax: u=0..7, i
    assert_eq!(
        parse_rfc9218_priority("u=0"),
        Some(StreamPriority::new(0, false))
    );
    assert_eq!(
        parse_rfc9218_priority("u=3, i"),
        Some(StreamPriority::new(3, true))
    );
    assert_eq!(
        parse_rfc9218_priority("i=?1, u=6"),
        Some(StreamPriority::new(6, true))
    );
    assert_eq!(
        parse_rfc9218_priority("u=7, i=?0"),
        Some(StreamPriority::new(7, false))
    );

    // Serialization
    assert_eq!(StreamPriority::new(0, false).to_header_value(), "u=0");
    assert_eq!(StreamPriority::new(5, true).to_header_value(), "u=5, i");

    // RFC 9218 section 4.1: a lower urgency is a higher priority, so each urgency weighs more
    // than the next one.
    for urgency in 0..7 {
        let higher = StreamPriority::new(urgency, false).weight();
        let lower = StreamPriority::new(urgency + 1, false).weight();
        assert!(higher > lower, "u={urgency}: {higher} <= {lower}");
    }
}

#[tokio::test]
async fn test_mime_heuristics_and_custom_rules() {
    let config = StreamPriorityConfig {
        enabled: true,
        inject_header: true,
        adaptive_concurrency: true,
        custom_rules: vec![
            MimePriorityRule {
                pattern: "/api/urgent/*".into(),
                urgency: 0,
                incremental: false,
            },
            MimePriorityRule {
                pattern: "image/svg+xml".into(),
                urgency: 2,
                incremental: false,
            },
        ],
    };

    // Custom rule matches
    let urgent = resolve_stream_priority(None, "/api/urgent/checkout", None, &config);
    assert_eq!(urgent.urgency, 0);
    assert!(!urgent.incremental);

    let svg = resolve_stream_priority(None, "/logo.svg", Some("image/svg+xml"), &config);
    assert_eq!(svg.urgency, 2);

    // Built-in heuristics: the document blocks rendering most, then the styles and scripts, then
    // the fonts, then the images and the videos (a lower urgency is sent first, RFC 9218
    // section 4.1). Images and videos render progressively, so they are incremental (section 4.2).
    let html = resolve_stream_priority(None, "/index.html", Some("text/html"), &config);
    let css = resolve_stream_priority(None, "/assets/app.css", Some("text/css"), &config);
    let js = resolve_stream_priority(None, "/app.mjs", None, &config);
    let font = resolve_stream_priority(None, "/fonts/inter.woff2", None, &config);
    let img = resolve_stream_priority(None, "/photo.webp", Some("image/webp"), &config);
    let video = resolve_stream_priority(None, "/stream.mp4", Some("video/mp4"), &config);
    assert!(html.urgency < css.urgency, "{html:?} {css:?}");
    assert!(html.urgency < js.urgency, "{html:?} {js:?}");
    assert!(
        css.urgency.max(js.urgency) < font.urgency,
        "{css:?} {js:?} {font:?}"
    );
    assert!(font.urgency < img.urgency, "{font:?} {img:?}");
    assert!(img.urgency < video.urgency, "{img:?} {video:?}");
    assert!(img.incremental && video.incremental, "{img:?} {video:?}");
    assert!(!html.incremental, "{html:?}");

    // Client header takes precedence when present
    let client_override =
        resolve_stream_priority(Some("u=0, i"), "/photo.webp", Some("image/webp"), &config);
    assert_eq!(client_override.urgency, 0);
    assert!(client_override.incremental);
}

/// Uses its own controller: the global one also counts the proxy requests of the other tests
/// that run in this process.
#[tokio::test]
async fn test_controller_backpressure_and_counters() {
    let controller = std::sync::Arc::new(AdaptiveStreamController::new());
    let crit = StreamPriority::new(0, false);
    let normal = StreamPriority::new(3, false);
    let bg = StreamPriority::new(6, true);

    controller.record_request(&crit);
    controller.record_request(&normal);
    controller.record_request(&bg);
    let stats = controller.stats();
    assert_eq!(stats.total_requests, 3);
    assert_eq!(stats.critical_requests, 1);
    assert_eq!(stats.normal_requests, 1);
    assert_eq!(stats.background_requests, 1);

    // A critical stream is no background stream, so it does not count toward the limit.
    let client: std::net::IpAddr = [192, 0, 2, 1].into();
    let crit_permit = controller.try_acquire(crit, client, Some(1));
    assert!(crit_permit.is_some());
    let bg_permit = controller.try_acquire(bg, client, Some(1));
    assert!(bg_permit.is_some());
    assert_eq!(controller.stats().active_streams, 2);

    // The limit is reached when the background streams of the client equal it.
    assert!(controller.try_acquire(bg, client, Some(1)).is_none());
    assert_eq!(controller.stats().throttled_background, 1);
    assert_eq!(controller.stats().active_streams, 2);

    drop(bg_permit);
    drop(crit_permit);
    assert!(controller.try_acquire(bg, client, Some(1)).is_some());
    assert_eq!(controller.stats().active_streams, 0);
}

/// An upstream that answers every request with the `Priority` header it received.
async fn priority_echo_upstream() -> anyhow::Result<url::Url> {
    let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
        headers
            .get("priority")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-")
            .to_string()
    });
    common::serve_http_upstream(app).await
}

/// The `Priority` header that the upstream received for the path.
async fn upstream_priority(
    client: &reqwest::Client,
    port: &common::TestPort,
    path: &str,
    priority: Option<&str>,
) -> anyhow::Result<StreamPriority> {
    let mut request = client.get(port.http_url(path));
    if let Some(priority) = priority {
        request = request.header("priority", priority);
    }
    let received = request.send().await?.error_for_status()?.text().await?;
    parse_rfc9218_priority(&received)
        .ok_or_else(|| anyhow::anyhow!("{path}: the upstream got {received:?}"))
}

/// The proxy sends a `Priority` header for each request: the document before the styles before
/// the images, which are incremental (RFC 9218 sections 4.1 and 4.2). A valid client header is
/// passed on as it is; an out-of-range urgency is ignored (section 4), so the heuristic of the
/// path applies instead of a clamped `u=7`.
#[tokio::test]
async fn test_proxy_injects_priority_header() -> anyhow::Result<()> {
    let upstream = priority_echo_upstream().await?;
    let proxy_port = alloc_tcp_port().await?;
    let config = priority_storage(
        &proxy_port,
        upstream.as_str(),
        None,
        Some(header_only(None)),
    )?;

    with_server(config, |_| async move {
        wait_for_listener(proxy_port.socket_addr()).await?;
        let client = reqwest::Client::new();
        let img = check_heuristic_headers(&client, &proxy_port).await?;
        let get = |path, priority| upstream_priority(&client, &proxy_port, path, priority);
        let custom = get("/custom.webp", Some("u=2")).await?;
        assert_eq!(custom, StreamPriority::new(2, false));
        assert_eq!(get("/invalid.webp", Some("u=8")).await?, img);
        Ok(())
    })
    .await
}

/// Checks the order of the headers that the proxy sends without a client header, and returns the
/// one of an image.
async fn check_heuristic_headers(
    client: &reqwest::Client,
    port: &common::TestPort,
) -> anyhow::Result<StreamPriority> {
    let html = upstream_priority(client, port, "/page.html", None).await?;
    let css = upstream_priority(client, port, "/style.css", None).await?;
    let img = upstream_priority(client, port, "/picture.webp", None).await?;
    assert!(html.urgency < css.urgency && css.urgency < img.urgency);
    assert!(img.incremental && !html.incremental, "{html:?} {img:?}");
    Ok(img)
}

/// A setting that injects the `Priority` header, with `urgency` for every path when given. It has
/// no background limit, so the limit test of this file, which also runs from 127.0.0.1, cannot
/// refuse the requests.
fn header_only(urgency: Option<u8>) -> StreamPriorityConfig {
    let rule = |urgency| MimePriorityRule {
        pattern: "/*".into(),
        urgency,
        incremental: false,
    };
    StreamPriorityConfig {
        enabled: true,
        inject_header: true,
        adaptive_concurrency: false,
        custom_rules: urgency.map(rule).into_iter().collect(),
    }
}

/// The product decision: a port that is on turns the feature on for its proxies, and a proxy that
/// turned on its own setting keeps its own.
#[tokio::test]
async fn the_port_setting_applies_to_a_proxy_without_its_own() -> anyhow::Result<()> {
    let upstream = priority_echo_upstream().await?;
    for (proxy, expected) in [(None, 6), (Some(header_only(Some(2))), 2)] {
        let proxy_port = alloc_tcp_port().await?;
        let port = Some(header_only(Some(6)));
        let config = priority_storage(&proxy_port, upstream.as_str(), port, proxy)?;
        with_server(config, |_| async move {
            wait_for_listener(proxy_port.socket_addr()).await?;
            let client = reqwest::Client::new();
            let received = upstream_priority(&client, &proxy_port, "/page.html", None).await?;
            assert_eq!(received, StreamPriority::new(expected, false));
            Ok(())
        })
        .await?;
    }
    Ok(())
}

/// Builds the storage with an HTTP proxy to the upstream and the settings of its port and of the
/// proxy itself.
fn priority_storage(
    proxy_port: &common::TestPort,
    upstream: &str,
    port_priority: Option<StreamPriorityConfig>,
    proxy_priority: Option<StreamPriorityConfig>,
) -> anyhow::Result<TestStorage> {
    Ok(TestStorage::builder()
        .ports(vec![PortEntry {
            id: "port1".parse().unwrap(),
            port: Port {
                active: true,
                name: "http".into(),
                listen: proxy_port.multiaddr_http(),
                opts: PortOptions {
                    stream_priority: port_priority,
                    ..Default::default()
                },
            },
            status: None,
        }])
        .proxies(vec![ProxyEntry {
            id: "proxy1".parse().unwrap(),
            source: None,
            status: None,
            proxy: Proxy {
                active: true,
                name: "priority-proxy".into(),
                ports: vec!["port1".parse().unwrap()],
                kind: ProxyKind::Http(Box::new(HttpProxy {
                    routes: vec![Route {
                        path: "/".into(),
                        servers: vec![Server::new(upstream.parse()?)],
                        ..Default::default()
                    }],
                    stream_priority: proxy_priority.unwrap_or_default(),
                    ..Default::default()
                })),
            },
        }])
        .build())
}

/// An upstream whose `/hold.webp` answers only after `release` gets permits and whose
/// `/ok.webp` answers at once. `held` counts the requests that reached `/hold.webp`.
async fn holding_upstream(
    release: Arc<tokio::sync::Semaphore>,
    held: Arc<AtomicUsize>,
) -> anyhow::Result<url::Url> {
    let app = axum::Router::new()
        .route(
            "/hold.webp",
            axum::routing::get(move || {
                let (release, held) = (release.clone(), held.clone());
                async move {
                    held.fetch_add(1, Ordering::SeqCst);
                    // Each release permit answers one request, so it is used up, not returned.
                    if let Ok(permit) = release.acquire().await {
                        permit.forget();
                    }
                    "held"
                }
            }),
        )
        .route("/ok.webp", axum::routing::get(|| async { "ok" }));
    common::serve_http_upstream(app).await
}

/// One port behind a trusted proxy on 127.0.0.1 and one port that trusts nobody, both with the
/// background stream limit.
fn limit_storage(
    trusted: &common::TestPort,
    direct: &common::TestPort,
    upstream: &str,
) -> TestStorage {
    let proxy = |client_ip| HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![common::http_route("/", upstream, None)],
        upgrade_insecure: false,
        client_ip,
        stream_priority: StreamPriorityConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let trusting = ClientIpConfig {
        trust_cdn: false,
        trusted_proxies: vec!["127.0.0.0/8".parse().unwrap(), "::1/128".parse().unwrap()],
    };
    TestStorage::builder()
        .ports(vec![
            common::http_port_entry("trusted", trusted),
            common::http_port_entry("direct", direct),
        ])
        .proxies(vec![
            common::http_proxy_entry("behind", "trusted", proxy(trusting)),
            common::http_proxy_entry("open", "direct", proxy(ClientIpConfig::default())),
        ])
        .build()
}

/// Sends `Priority: u=7` with the `X-Forwarded-For` value and returns the status.
async fn background_get(
    client: &reqwest::Client,
    url: url::Url,
    forwarded_for: &str,
) -> anyhow::Result<u16> {
    let resp = client
        .get(url)
        .header("priority", "u=7")
        .header("x-forwarded-for", forwarded_for)
        .send()
        .await?;
    Ok(resp.status().as_u16())
}

/// Starts `count` background requests to `/hold.webp` and waits until the upstream holds them
/// all.
async fn hold_requests(
    client: &reqwest::Client,
    port: &common::TestPort,
    forwarded_for: impl Fn(usize) -> String,
    count: usize,
    held: &AtomicUsize,
) -> anyhow::Result<Vec<tokio::task::JoinHandle<anyhow::Result<u16>>>> {
    let start = held.load(Ordering::SeqCst);
    let tasks = (0..count)
        .map(|i| {
            let (client, url, xff) = (
                client.clone(),
                port.http_url("/hold.webp"),
                forwarded_for(i),
            );
            tokio::spawn(async move { background_get(&client, url, &xff).await })
        })
        .collect();
    let all_held = || async { Ok(held.load(Ordering::SeqCst) == start + count) };
    common::wait_until(all_held, "the upstream did not get every held request").await?;
    Ok(tasks)
}

/// Releases the held requests and asserts that each was answered.
async fn finish(
    tasks: Vec<tokio::task::JoinHandle<anyhow::Result<u16>>>,
    release: &tokio::sync::Semaphore,
) -> anyhow::Result<()> {
    release.add_permits(tasks.len());
    for task in tasks {
        assert_eq!(task.await??, 200);
    }
    Ok(())
}

/// The background stream limit counts each client, so one client cannot starve the others: the
/// client that holds its limit gets 429 Too Many Requests (RFC 6585 section 4), while another
/// client is still served; a client that forges `X-Forwarded-For` on a port that trusts nobody
/// stays one client.
#[tokio::test]
async fn background_limit_is_counted_per_client() -> anyhow::Result<()> {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let held = Arc::new(AtomicUsize::new(0));
    let upstream = holding_upstream(release.clone(), held.clone()).await?;
    let trusted = alloc_tcp_port().await?;
    let direct = alloc_tcp_port().await?;
    let config = limit_storage(&trusted, &direct, upstream.as_str());

    with_server(config, |_| async move {
        let client = reqwest::Client::new();
        check_trusted_clients(&client, &trusted, &release, &held).await?;
        check_forged_clients(&client, &direct, &release, &held).await
    })
    .await
}

/// Behind the trusted proxy, the client that holds its limit gets 429 and another client 200.
async fn check_trusted_clients(
    client: &reqwest::Client,
    port: &common::TestPort,
    release: &tokio::sync::Semaphore,
    held: &AtomicUsize,
) -> anyhow::Result<()> {
    let limit = DEFAULT_MAX_BACKGROUND_CONCURRENCY;
    let attacker = "203.0.113.50";
    let tasks = hold_requests(client, port, |_| attacker.into(), limit, held).await?;
    let refused = background_get(client, port.http_url("/ok.webp"), attacker).await?;
    assert_eq!(refused, 429);
    let other = background_get(client, port.http_url("/ok.webp"), "198.51.100.8").await?;
    assert_eq!(other, 200);
    finish(tasks, release).await?;
    let again = background_get(client, port.http_url("/ok.webp"), attacker).await?;
    assert_eq!(again, 200);
    Ok(())
}

/// On the port that trusts nobody every request comes from 127.0.0.1, whatever it forges.
async fn check_forged_clients(
    client: &reqwest::Client,
    port: &common::TestPort,
    release: &tokio::sync::Semaphore,
    held: &AtomicUsize,
) -> anyhow::Result<()> {
    let forged = |i| format!("203.0.113.{i}");
    let tasks = hold_requests(
        client,
        port,
        forged,
        DEFAULT_MAX_BACKGROUND_CONCURRENCY,
        held,
    )
    .await?;
    let refused = background_get(client, port.http_url("/ok.webp"), "198.51.100.9").await?;
    assert_eq!(refused, 429);
    finish(tasks, release).await
}

/// RFC 9218 section 4.1: a custom rule with an urgency above 7 is refused and the stored
/// configuration stays unchanged.
#[tokio::test]
async fn a_custom_rule_outside_the_urgency_range_is_refused() -> anyhow::Result<()> {
    use r3v3rs3::server::rpc::proxies::{
        GetProxy, StreamPriorityMutation, UpdateProxyStreamPriority,
    };
    use r3v3rs3_api::error::Error;
    let port = alloc_tcp_port().await?;
    let config = priority_storage(&port, "http://127.0.0.1:9", None, None)?;
    with_server(config, |mut channels| async move {
        let id = "proxy1".parse()?;
        let update = StreamPriorityConfig {
            enabled: true,
            custom_rules: vec![MimePriorityRule {
                pattern: "/api/*".into(),
                urgency: 8,
                incremental: false,
            }],
            ..Default::default()
        };
        let mutation = StreamPriorityMutation::Replace(update);
        let result =
            common::call(&mut channels, UpdateProxyStreamPriority { id, mutation }).await?;
        assert!(
            matches!(result, Err(Error::InvalidPriorityUrgency { urgency: 8 })),
            "{result:?}"
        );
        let entry = common::call(&mut channels, GetProxy { id }).await??;
        let ProxyKind::Http(http) = entry.proxy.kind else {
            panic!("proxy1 is no HTTP proxy");
        };
        assert!(http.stream_priority.custom_rules.is_empty());
        Ok(())
    })
    .await
}
