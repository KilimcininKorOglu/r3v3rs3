use axum::{Router, routing::get};
use mockito::Matcher;
use r3v3rs3::{
    command::ServerCommand,
    server::{
        ServerChannels,
        rpc::{ErasedRpcMethod, RpcWrapper, proxies::PurgeProxyCache},
    },
};
use r3v3rs3_api::{cache::CacheConfig, id::ShortId, proxy::HttpProxy};
use reqwest::{
    StatusCode,
    header::{AGE, IF_NONE_MATCH},
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, call, http_port_entry, http_proxy_entry, http_route,
    serve_http_upstream, with_server,
};

fn x_cache(resp: &reqwest::Response) -> Option<&str> {
    resp.headers()
        .get("x-cache")
        .and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn cache_serves_fresh_responses_and_revalidates_stale_ones() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    let mocks = cache_mocks(&mut upstream).await;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("cache", &port)])
        .proxies(vec![http_proxy_entry("proxy1", "cache", proxy)])
        .build();

    with_server(config, |mut channels| async move {
        let client = reqwest::Client::new();
        check_fresh_responses(&client, &port).await?;
        check_uncacheable_responses(&client, &port).await?;
        check_vary_responses(&client, &port).await?;
        check_stale_responses(&client, &port).await?;
        purge_the_proxy_cache(&mut channels).await?;
        check_purged_response(&client, &port).await
    })
    .await?;

    for mock in mocks {
        mock.assert_async().await;
    }
    Ok(())
}

/// A GET request to the path on the proxy port.
fn get_path(client: &reqwest::Client, port: &TestPort, path: &str) -> reqwest::RequestBuilder {
    client.get(port.http_url(path))
}

/// Checks that the purged response is fetched from the upstream server again.
async fn check_purged_response(client: &reqwest::Client, port: &TestPort) -> anyhow::Result<()> {
    let resp = get_path(client, port, "/fresh").send().await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "fresh");
    Ok(())
}

/// Checks that a fresh response is stored and served to GET and HEAD requests.
async fn check_fresh_responses(client: &reqwest::Client, port: &TestPort) -> anyhow::Result<()> {
    let resp = get_path(client, port, "/fresh").send().await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "fresh");
    let resp = get_path(client, port, "/fresh").send().await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert!(resp.headers().contains_key(AGE));
    assert_eq!(resp.text().await?, "fresh");
    let resp = client.head(port.http_url("/fresh")).send().await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert!(resp.bytes().await?.is_empty());
    Ok(())
}

/// Checks that `no-store` responses and responses with a cookie are not stored.
async fn check_uncacheable_responses(
    client: &reqwest::Client,
    port: &TestPort,
) -> anyhow::Result<()> {
    for path in ["/no-store", "/cookie", "/no-store", "/cookie"] {
        let resp = get_path(client, port, path).send().await?;
        assert_eq!(x_cache(&resp), Some("MISS"), "{path}");
    }
    Ok(())
}

/// Checks that the `Vary` header keeps a stored response for each header value.
async fn check_vary_responses(client: &reqwest::Client, port: &TestPort) -> anyhow::Result<()> {
    let resp = get_path(client, port, "/vary")
        .header("x-lang", "en")
        .send()
        .await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    let resp = get_path(client, port, "/vary")
        .header("x-lang", "en")
        .send()
        .await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert_eq!(resp.text().await?, "en");
    let resp = get_path(client, port, "/vary")
        .header("x-lang", "tr")
        .send()
        .await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "tr");
    Ok(())
}

/// Checks that a stale response is revalidated and answers a conditional request with 304.
async fn check_stale_responses(client: &reqwest::Client, port: &TestPort) -> anyhow::Result<()> {
    let resp = get_path(client, port, "/stale").send().await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "stale body");
    let resp = get_path(client, port, "/stale").send().await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert_eq!(resp.text().await?, "stale body");
    let resp = get_path(client, port, "/stale")
        .header(IF_NONE_MATCH, "\"v1\"")
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(x_cache(&resp), Some("HIT"));
    Ok(())
}

/// Purges the whole cache of the proxy through the server command channel.
async fn purge_the_proxy_cache(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let arg = Box::new(RpcWrapper::new(PurgeProxyCache {
        id: "proxy1".parse()?,
        path: None,
    })) as Box<dyn ErasedRpcMethod>;
    channels
        .command
        .send(ServerCommand::CallMethod {
            id: 1,
            arg,
            caller: r3v3rs3::accounts::Caller::system(),
        })
        .await?;
    let callback = channels
        .callback
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback channel closed"))?;
    assert!(callback.result.is_ok());
    Ok(())
}

/// The upstream mocks of the cache test, in the order the test asserts them.
async fn cache_mocks(upstream: &mut mockito::ServerGuard) -> Vec<mockito::Mock> {
    let mock_fresh = upstream
        .mock("GET", "/fresh")
        .match_header("accept-encoding", Matcher::Missing)
        .with_header("content-type", "text/plain")
        .with_header("cache-control", "max-age=60")
        .with_body("fresh")
        .expect(2)
        .create_async()
        .await;
    let mock_no_store = upstream
        .mock("GET", "/no-store")
        .with_header("cache-control", "no-store")
        .with_body("no-store")
        .expect(2)
        .create_async()
        .await;
    let mock_cookie = upstream
        .mock("GET", "/cookie")
        .with_header("cache-control", "max-age=60")
        .with_header("set-cookie", "id=1")
        .with_body("cookie")
        .expect(2)
        .create_async()
        .await;
    let mock_en = upstream
        .mock("GET", "/vary")
        .match_header("x-lang", "en")
        .with_header("cache-control", "max-age=60")
        .with_header("vary", "X-Lang")
        .with_body("en")
        .expect(1)
        .create_async()
        .await;
    let mock_tr = upstream
        .mock("GET", "/vary")
        .match_header("x-lang", "tr")
        .with_header("cache-control", "max-age=60")
        .with_header("vary", "X-Lang")
        .with_body("tr")
        .expect(1)
        .create_async()
        .await;
    let mock_stale = upstream
        .mock("GET", "/stale")
        .match_header("if-none-match", Matcher::Missing)
        .with_header("cache-control", "no-cache")
        .with_header("etag", "\"v1\"")
        .with_body("stale body")
        .expect(1)
        .create_async()
        .await;
    let mock_revalidate = upstream
        .mock("GET", "/stale")
        .match_header("if-none-match", "\"v1\"")
        .with_status(304)
        .with_header("cache-control", "no-cache")
        .with_header("etag", "\"v1\"")
        .expect(2)
        .create_async()
        .await;
    vec![
        mock_fresh,
        mock_no_store,
        mock_cookie,
        mock_en,
        mock_tr,
        mock_stale,
        mock_revalidate,
    ]
}

async fn check_swr(client: &reqwest::Client, base_url: &url::Url) -> anyhow::Result<()> {
    let url = base_url.join("/swr")?;
    let resp = client.get(url.clone()).send().await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "count 0");

    let resp = client.get(url.clone()).send().await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert_eq!(resp.text().await?, "count 0");

    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;

    // Serves stale immediately while triggering background revalidation
    let resp = client.get(url.clone()).send().await?;
    assert_eq!(x_cache(&resp), Some("STALE"));
    assert_eq!(resp.text().await?, "count 0");

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let resp = client.get(url).send().await?;
    assert_eq!(x_cache(&resp), Some("HIT"));
    assert_eq!(resp.text().await?, "count 1");
    Ok(())
}

async fn check_purge_method(client: &reqwest::Client, base_url: &url::Url) -> anyhow::Result<()> {
    let swr_url = base_url.join("/swr")?;
    let purge_resp = client
        .request(
            reqwest::Method::from_bytes(b"PURGE").unwrap(),
            swr_url.clone(),
        )
        .send()
        .await?;
    assert_eq!(purge_resp.status(), StatusCode::OK);
    assert!(purge_resp.text().await?.contains("Purged"));

    let resp = client.get(swr_url).send().await?;
    assert_eq!(x_cache(&resp), Some("MISS"));
    assert_eq!(resp.text().await?, "count 2");
    Ok(())
}

fn swr_router(counter: Arc<AtomicUsize>) -> Router {
    Router::new()
        .route(
            "/swr",
            get(move || {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    (
                        [
                            ("cache-control", "max-age=1, stale-while-revalidate=5"),
                            ("content-type", "text/plain"),
                        ],
                        format!("count {n}"),
                    )
                }
            }),
        )
        .route(
            "/item1",
            get(|| async {
                (
                    [
                        ("cache-control", "max-age=60"),
                        ("content-type", "text/plain"),
                    ],
                    "item1",
                )
            }),
        )
        .route(
            "/item2",
            get(|| async {
                (
                    [
                        ("cache-control", "max-age=60"),
                        ("content-type", "text/plain"),
                    ],
                    "item2",
                )
            }),
        )
}

async fn assert_cached_items(
    client: &reqwest::Client,
    url1: &url::Url,
    url2: &url::Url,
) -> anyhow::Result<()> {
    let _ = client.get(url1.clone()).send().await?;
    let r1 = client.get(url1.clone()).send().await?;
    assert_eq!(x_cache(&r1), Some("HIT"));

    let _ = client.get(url2.clone()).send().await?;
    let r2 = client.get(url2.clone()).send().await?;
    assert_eq!(x_cache(&r2), Some("HIT"));
    Ok(())
}

async fn check_purge_rpc(
    client: &reqwest::Client,
    base_url: &url::Url,
    channels: &mut ServerChannels,
    proxy_id: ShortId,
) -> anyhow::Result<()> {
    let url1 = base_url.join("/item1")?;
    let url2 = base_url.join("/item2")?;
    assert_cached_items(client, &url1, &url2).await?;

    call(
        channels,
        PurgeProxyCache {
            id: proxy_id,
            path: Some("/item1".into()),
        },
    )
    .await??;

    let r1 = client.get(url1).send().await?;
    assert_eq!(x_cache(&r1), Some("MISS"));
    let r2 = client.get(url2).send().await?;
    assert_eq!(x_cache(&r2), Some("HIT"));
    Ok(())
}

#[tokio::test]
async fn stale_while_revalidate_and_purge() -> anyhow::Result<()> {
    let counter = Arc::new(AtomicUsize::new(0));
    let upstream = serve_http_upstream(swr_router(counter)).await?;
    let port = alloc_tcp_port().await?;
    let proxy_id: ShortId = "pxswr".parse()?;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        cache: CacheConfig {
            enabled: true,
            stale_while_revalidate: std::time::Duration::from_secs(5),
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("p-swr", &port)])
        .proxies(vec![http_proxy_entry("pxswr", "p-swr", proxy)])
        .build();

    with_server(config, |mut channels| async move {
        let client = reqwest::Client::new();
        let base_url = port.http_url("/");
        check_swr(&client, &base_url).await?;
        check_purge_method(&client, &base_url).await?;
        check_purge_rpc(&client, &base_url, &mut channels, proxy_id).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn revalidation_304_does_not_cache_set_cookie_or_private() -> anyhow::Result<()> {
    let mut upstream = mockito::Server::new_async().await;
    let port = alloc_tcp_port().await?;

    let mock_stale = upstream
        .mock("GET", "/session-stale")
        .match_header("if-none-match", Matcher::Missing)
        .with_header("cache-control", "no-cache")
        .with_header("etag", "\"v1\"")
        .with_body("session body")
        .expect(1)
        .create_async()
        .await;

    let mock_revalidate_cookie = upstream
        .mock("GET", "/session-stale")
        .match_header("if-none-match", "\"v1\"")
        .with_status(304)
        .with_header("cache-control", "no-cache")
        .with_header("set-cookie", "session=secret123; Path=/")
        .with_header("etag", "\"v1\"")
        .expect(1)
        .create_async()
        .await;

    let mock_revalidate_next = upstream
        .mock("GET", "/session-stale")
        .match_header("if-none-match", "\"v1\"")
        .with_status(304)
        .with_header("cache-control", "no-cache")
        .with_header("etag", "\"v1\"")
        .expect(1)
        .create_async()
        .await;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("cache", &port)])
        .proxies(vec![http_proxy_entry("proxy1", "cache", proxy)])
        .build();

    with_server(config, |_channels| async move {
        let client = reqwest::Client::new();
        let get = |path: &'static str| client.get(port.http_url(path));

        let resp1 = get("/session-stale").send().await?;
        assert_eq!(x_cache(&resp1), Some("MISS"));
        assert_eq!(resp1.text().await?, "session body");

        let resp2 = get("/session-stale").send().await?;
        assert_eq!(
            resp2
                .headers()
                .get("set-cookie")
                .and_then(|v| v.to_str().ok()),
            Some("session=secret123; Path=/")
        );
        assert_eq!(resp2.text().await?, "session body");

        let resp3 = get("/session-stale").send().await?;
        assert!(
            !resp3.headers().contains_key("set-cookie"),
            "Client B received leaked Set-Cookie from Client A: {:?}",
            resp3.headers().get("set-cookie")
        );
        assert_eq!(resp3.text().await?, "session body");

        Ok(())
    })
    .await?;

    mock_stale.assert_async().await;
    mock_revalidate_cookie.assert_async().await;
    mock_revalidate_next.assert_async().await;
    Ok(())
}

#[tokio::test]
async fn cookie_authenticated_requests_are_not_cached_without_public() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;

    let mock_profile = upstream
        .mock("GET", "/profile")
        .with_header("content-type", "text/plain")
        .with_header("cache-control", "max-age=60")
        .with_body("user private profile")
        .expect(2)
        .create_async()
        .await;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("cache", &port)])
        .proxies(vec![http_proxy_entry("proxy1", "cache", proxy)])
        .build();

    with_server(config, |_channels| async move {
        let client = reqwest::Client::new();
        let base_url = port.http_url("/profile");

        let resp1 = client
            .get(base_url.clone())
            .header("cookie", "session_user_a=secret1")
            .send()
            .await?;
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(resp1.text().await?, "user private profile");

        let resp2 = client
            .get(base_url)
            .header("cookie", "session_user_b=secret2")
            .send()
            .await?;
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_ne!(x_cache(&resp2), Some("HIT"));
        assert_eq!(resp2.text().await?, "user private profile");

        mock_profile.assert_async().await;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn unsafe_requests_invalidate_cached_response_of_the_same_uri() -> anyhow::Result<()> {
    let mut server = mockito::Server::new_async().await;
    let url = server.url();

    let get_mock = server
        .mock("GET", "/items/42")
        .with_status(200)
        .with_header("cache-control", "max-age=60")
        .with_body("item 42 version 1")
        .expect(2)
        .create_async()
        .await;

    let delete_mock = server
        .mock("DELETE", "/items/42")
        .with_status(204)
        .expect(1)
        .create_async()
        .await;

    let port = alloc_tcp_port().await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", &url, None)],
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("p-inv", &port)])
        .proxies(vec![http_proxy_entry("pxinv", "p-inv", proxy)])
        .build();

    with_server(config, |_channels| async move {
        let client = reqwest::Client::new();
        let target_url = port.http_url("/items/42");

        let r1 = client.get(target_url.clone()).send().await?;
        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(x_cache(&r1), Some("MISS"));

        let r2 = client.get(target_url.clone()).send().await?;
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(x_cache(&r2), Some("HIT"));

        let del = client.delete(target_url.clone()).send().await?;
        assert_eq!(del.status(), StatusCode::NO_CONTENT);

        let r3 = client.get(target_url).send().await?;
        assert_eq!(r3.status(), StatusCode::OK);
        assert_eq!(x_cache(&r3), Some("MISS"));

        get_mock.assert_async().await;
        delete_mock.assert_async().await;
        Ok(())
    })
    .await
}

/// RFC 9111 section 3 lets a cache store any complete response; the framing does not matter.
/// A chunked response (RFC 9112 section 7.1) without a Cache-Control header is fresh for the
/// `default_ttl` of the proxy (RFC 9111 section 4.2.2 heuristic freshness), so it must be served
/// from the cache on the next request, and the upstream server must see only the first request.
#[tokio::test]
async fn a_chunked_response_is_stored_and_served_from_the_cache() -> anyhow::Result<()> {
    let counter = Arc::new(AtomicUsize::new(0));
    let hits = counter.clone();
    let app = Router::new().route(
        "/chunked",
        get(move || {
            hits.fetch_add(1, Ordering::SeqCst);
            async {
                let chunks = futures::stream::iter(["hello ", "chunked ", "world"].map(|chunk| {
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from_static(
                        chunk.as_bytes(),
                    ))
                }));
                axum::body::Body::from_stream(chunks)
            }
        }),
    );
    let upstream = serve_http_upstream(app).await?;
    let port = alloc_tcp_port().await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        cache: CacheConfig {
            enabled: true,
            default_ttl: std::time::Duration::from_secs(60),
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("p-chunk", &port)])
        .proxies(vec![http_proxy_entry("pxchunk", "p-chunk", proxy)])
        .build();

    with_server(config, |_channels| async move {
        let client = reqwest::Client::new();
        let first = get_path(&client, &port, "/chunked").send().await?;
        assert_eq!(
            first
                .headers()
                .get("transfer-encoding")
                .map(|v| v.as_bytes()),
            Some(&b"chunked"[..])
        );
        assert_eq!(x_cache(&first), Some("MISS"));
        assert_eq!(first.text().await?, "hello chunked world");
        let second = get_path(&client, &port, "/chunked").send().await?;
        assert_eq!(x_cache(&second), Some("HIT"));
        assert_eq!(second.text().await?, "hello chunked world");
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

/// The storage of a proxy with a cache in front of `upstream`.
fn cached_storage(
    port: &TestPort,
    upstream: &url::Url,
    cache: CacheConfig,
) -> anyhow::Result<TestStorage> {
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        cache: CacheConfig {
            enabled: true,
            ..cache
        },
        ..Default::default()
    };
    Ok(TestStorage::builder()
        .ports(vec![http_port_entry("cached", port)])
        .proxies(vec![http_proxy_entry("pxcache", "cached", proxy)])
        .build())
}

/// Source: RFC 9111 section 4.2.4 and sections 5.2.2.2, 5.2.2.4, 5.2.2.8 and 5.2.2.10. A cache must
/// not send a stale response when the response forbids it, whatever the proxy configures. RFC 5861
/// section 3 lets the response itself allow it.
#[tokio::test]
async fn a_response_that_forbids_stale_use_is_revalidated_first() -> anyhow::Result<()> {
    const CASES: [(&str, &str); 7] = [
        ("no-cache", "MISS"),
        ("no-cache, stale-while-revalidate=60", "MISS"),
        ("max-age=0, must-revalidate", "MISS"),
        ("max-age=0, proxy-revalidate", "MISS"),
        ("s-maxage=0", "MISS"),
        ("s-maxage=0, stale-while-revalidate=60", "STALE"),
        ("max-age=0", "STALE"),
    ];
    let app = Router::new().fallback(|uri: axum::http::Uri| async move {
        let case: usize = uri.path().trim_start_matches('/').parse().unwrap();
        ([("cache-control", CASES[case].0), ("etag", "\"v1\"")], "ok")
    });
    let upstream = serve_http_upstream(app).await?;
    let port = alloc_tcp_port().await?;
    let cache = CacheConfig {
        stale_while_revalidate: std::time::Duration::from_secs(60),
        ..Default::default()
    };
    with_server(cached_storage(&port, &upstream, cache)?, |_| async move {
        let client = reqwest::Client::new();
        for (case, (control, expected)) in CASES.into_iter().enumerate() {
            let path = format!("/{case}");
            let first = get_path(&client, &port, &path).send().await?;
            assert_eq!(x_cache(&first), Some("MISS"), "{control}");
            first.bytes().await?;
            let second = get_path(&client, &port, &path).send().await?;
            assert_eq!(x_cache(&second), Some(expected), "{control}");
        }
        Ok(())
    })
    .await
}

/// Holds every second request of the upstream server until the test releases it.
#[derive(Default)]
struct Gate {
    requests: AtomicUsize,
    arrived: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Gate {
    async fn answer(&self) -> ([(&'static str, &'static str); 1], &'static str) {
        if self
            .requests
            .fetch_add(1, Ordering::SeqCst)
            .is_multiple_of(2)
        {
            self.arrived.notify_one();
            self.release.notified().await;
        }
        ([("cache-control", "max-age=60")], "ok")
    }
}

async fn gated_upstream(gate: Arc<Gate>) -> anyhow::Result<url::Url> {
    let app = Router::new().fallback(move || {
        let gate = gate.clone();
        async move { gate.answer().await }
    });
    serve_http_upstream(app).await
}

/// Sends the request. Returns the `X-Cache` header and the whole body of the response.
async fn answer_of(request: reqwest::RequestBuilder) -> anyhow::Result<(Option<String>, String)> {
    let resp = request.send().await?;
    let state = x_cache(&resp).map(str::to_string);
    Ok((state, resp.text().await?))
}

/// Purges the cache while the upstream server holds a request, then releases the request.
async fn purge_while_held(
    channels: &mut ServerChannels,
    gate: &Gate,
    path: Option<String>,
) -> anyhow::Result<()> {
    let limit = std::time::Duration::from_secs(5);
    tokio::time::timeout(limit, gate.arrived.notified()).await?;
    let id = "pxcache".parse()?;
    call(channels, PurgeProxyCache { id, path }).await??;
    gate.release.notify_one();
    Ok(())
}

/// The requirement: after a purge, no client gets a response that the upstream server made before
/// it. A request that already runs during the purge must not put its response back.
#[tokio::test]
async fn a_purge_also_covers_the_requests_that_still_run() -> anyhow::Result<()> {
    let gate = Arc::new(Gate::default());
    let upstream = gated_upstream(gate.clone()).await?;
    let port = alloc_tcp_port().await?;
    let storage = cached_storage(&port, &upstream, CacheConfig::default())?;
    with_server(storage, |mut channels| async move {
        let client = reqwest::Client::new();
        for (url, path) in [("/whole", None), ("/part", Some("/part".to_string()))] {
            let running = tokio::spawn(answer_of(get_path(&client, &port, url)));
            purge_while_held(&mut channels, &gate, path).await?;
            running.await??;
            for expected in ["MISS", "HIT"] {
                let (state, _) = answer_of(get_path(&client, &port, url)).await?;
                assert_eq!(state.as_deref(), Some(expected), "{url}");
            }
        }
        Ok(())
    })
    .await
}

/// A GET request with a chunked body.
fn chunked_get(client: &reqwest::Client, port: &TestPort, path: &str) -> reqwest::RequestBuilder {
    let chunks = futures::stream::iter([Ok::<_, std::io::Error>("evil")]);
    get_path(client, port, path)
        .header("transfer-encoding", "chunked")
        .body(reqwest::Body::wrap_stream(chunks))
}

/// Source: the "fat GET" cache poisoning attack. RFC 9110 section 9.3.1 gives the content of a GET
/// request no meaning, but some upstream servers read it. The cache key does not hold the content,
/// so a response to such a request must not reach the clients that send a plain GET, and the
/// request itself must go to the upstream server. The upstream server answers with the content.
#[tokio::test]
async fn a_get_request_with_a_body_does_not_use_the_cache() -> anyhow::Result<()> {
    let app = Router::new().fallback(|body: String| async move {
        ([("cache-control", "max-age=60")], format!("got [{body}]"))
    });
    let upstream = serve_http_upstream(app).await?;
    let port = alloc_tcp_port().await?;
    let storage = cached_storage(&port, &upstream, CacheConfig::default())?;
    with_server(storage, |_| async move {
        let client = reqwest::Client::new();
        for expected in ["MISS", "HIT"] {
            let with_length = get_path(&client, &port, "/length").body("evil");
            for request in [with_length, chunked_get(&client, &port, "/chunked")] {
                let answer = answer_of(request).await?;
                assert_eq!(answer, (None, "got [evil]".to_string()));
            }
            for path in ["/length", "/chunked"] {
                let plain = answer_of(get_path(&client, &port, path)).await?;
                assert_eq!(plain, (Some(expected.to_string()), "got []".to_string()));
            }
        }
        Ok(())
    })
    .await
}

/// An upstream server that sends one chunk of a chunked body and closes the connection sends
/// an incomplete message (RFC 9112 section 8). A cache must not store the part it received, so
/// the next request goes to the upstream server again.
#[tokio::test]
async fn a_chunked_response_cut_by_the_upstream_is_not_stored() -> anyhow::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let upstream_port = alloc_tcp_port().await?;
    let listener = tokio::net::TcpListener::bind(upstream_port.socket_addr()).await?;
    let counter = Arc::new(AtomicUsize::new(0));
    let accepted = counter.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let cut = "HTTP/1.1 200 OK\r\ncache-control: max-age=60\r\ntransfer-encoding: chunked\r\n\r\n6\r\nhello \r\n";
            let _ = stream.write_all(cut.as_bytes()).await;
        }
    });
    let port = alloc_tcp_port().await?;
    let upstream = upstream_port.http_url("/");
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        cache: CacheConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("p-cut", &port)])
        .proxies(vec![http_proxy_entry("pxcut", "p-cut", proxy)])
        .build();

    with_server(config, |_channels| async move {
        let client = reqwest::Client::new();
        for _ in 0..2 {
            let resp = get_path(&client, &port, "/cut").send().await?;
            assert_eq!(x_cache(&resp), Some("MISS"));
            assert!(resp.bytes().await.is_err());
        }
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .await
}
