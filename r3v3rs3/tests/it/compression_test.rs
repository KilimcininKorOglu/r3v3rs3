use anyhow::Context as _;
use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZstdDecoder};
use axum::extract::State;
use axum::response::IntoResponse;
use bytes::Bytes;
use r3v3rs3_api::{
    compression::{Compression, CompressionAlgorithm},
    proxy::HttpProxy,
};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderMap, VARY, VIA,
};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, http_port_entry, http_proxy_entry, http_route,
    with_server,
};

async fn decode(encoding: &str, body: &[u8]) -> anyhow::Result<String> {
    let mut text = String::new();
    match encoding {
        "gzip" => GzipDecoder::new(body).read_to_string(&mut text).await?,
        "br" => BrotliDecoder::new(body).read_to_string(&mut text).await?,
        "zstd" => ZstdDecoder::new(body).read_to_string(&mut text).await?,
        other => anyhow::bail!("unexpected encoding: {other}"),
    };
    Ok(text)
}

fn encoding(resp: &reqwest::Response) -> Option<&str> {
    resp.headers()
        .get(CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn compression_encodes_eligible_responses() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    let page = "<p>r3v3rs3 compression</p>".repeat(100);

    let _mock_page = upstream
        .mock("GET", "/page")
        .with_header("content-type", "text/html; charset=utf-8")
        .with_header("etag", "\"v1\"")
        .with_body(&page)
        .create_async()
        .await;
    let streamed = page.clone();
    let _mock_stream = upstream
        .mock("GET", "/stream")
        .with_header("content-type", "application/json")
        .with_chunked_body(move |writer| writer.write_all(streamed.as_bytes()))
        .create_async()
        .await;
    let _mock_small = upstream
        .mock("GET", "/small")
        .with_header("content-type", "text/plain")
        .with_body("small")
        .create_async()
        .await;
    let _mock_image = upstream
        .mock("GET", "/image")
        .with_header("content-type", "image/png")
        .with_body(&page)
        .create_async()
        .await;
    let _mock_encoded = upstream
        .mock("GET", "/encoded")
        .with_header("content-type", "text/html")
        .with_header("content-encoding", "gzip")
        .with_body(&page)
        .create_async()
        .await;
    let _mock_no_transform = upstream
        .mock("GET", "/no-transform")
        .with_header("content-type", "text/html")
        .with_header("cache-control", "public, no-transform")
        .with_body(&page)
        .create_async()
        .await;

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        compression: Compression {
            algorithms: vec![
                CompressionAlgorithm::Zstd,
                CompressionAlgorithm::Brotli,
                CompressionAlgorithm::Gzip,
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("compress", &port)])
        .proxies(vec![http_proxy_entry("proxy1", "compress", proxy)])
        .build();

    with_server(config, |_| async move {
        let client = reqwest::Client::builder().no_gzip().no_brotli().build()?;
        check_negotiated_encodings(&client, &port, &page).await?;
        check_identity_requests(&client, &port, &page).await?;
        check_ineligible_responses(&client, &port, &page).await
    })
    .await
}

/// Sends a GET request to the path with the `Accept-Encoding` header.
async fn get_encoded(
    client: &reqwest::Client,
    port: &TestPort,
    path: &str,
    accept: &str,
) -> reqwest::Result<reqwest::Response> {
    client
        .get(port.http_url(path))
        .header(ACCEPT_ENCODING, accept)
        .send()
        .await
}

/// Checks that the proxy picks the preferred encoding, weakens the ETag and encodes a streamed
/// body.
async fn check_negotiated_encodings(
    client: &reqwest::Client,
    port: &TestPort,
    page: &str,
) -> anyhow::Result<()> {
    for (accept, expected) in [
        ("gzip, br, zstd", "zstd"),
        ("*", "zstd"),
        ("gzip, br;q=0.9", "gzip"),
        ("br", "br"),
    ] {
        let resp = get_encoded(client, port, "/page", accept).await?;
        assert_eq!(resp.status(), 200);
        assert_eq!(encoding(&resp), Some(expected), "{accept}");
        assert!(resp.headers().get(CONTENT_LENGTH).is_none());
        assert_eq!(resp.headers()[VARY], "Accept-Encoding");
        assert_eq!(resp.headers()[ETAG], "W/\"v1\"");
        assert_eq!(decode(expected, &resp.bytes().await?).await?, page);
    }

    let resp = get_encoded(client, port, "/stream", "gzip").await?;
    assert_eq!(encoding(&resp), Some("gzip"));
    assert_eq!(decode("gzip", &resp.bytes().await?).await?, page);
    Ok(())
}

/// Checks that a client that refuses every encoding gets the body unchanged.
async fn check_identity_requests(
    client: &reqwest::Client,
    port: &TestPort,
    page: &str,
) -> anyhow::Result<()> {
    for accept in ["identity", "gzip;q=0"] {
        let resp = get_encoded(client, port, "/page", accept).await?;
        assert_eq!(encoding(&resp), None, "{accept}");
        assert_eq!(resp.headers()[VARY], "Accept-Encoding");
        assert_eq!(resp.headers()[ETAG], "\"v1\"");
        assert_eq!(resp.text().await?, page);
    }
    Ok(())
}

/// Checks that small, binary, `no-transform` and already encoded responses are not encoded again.
async fn check_ineligible_responses(
    client: &reqwest::Client,
    port: &TestPort,
    page: &str,
) -> anyhow::Result<()> {
    for path in ["/small", "/image", "/no-transform"] {
        let resp = get_encoded(client, port, path, "gzip").await?;
        assert_eq!(encoding(&resp), None, "{path}");
        assert!(resp.headers().get(VARY).is_none(), "{path}");
    }

    let resp = get_encoded(client, port, "/encoded", "zstd").await?;
    assert_eq!(encoding(&resp), Some("gzip"));
    assert_eq!(resp.text().await?, page);
    Ok(())
}

const DICT_RAW: &str = "{\"schema\":\"v1\",\"users\":[";

/// The JSON body of both API paths, which shares its start with the dictionary.
fn api_payload() -> String {
    format!("{DICT_RAW}{{\"id\":1,\"name\":\"Alice\"}},{{\"id\":2,\"name\":\"Bob\"}}]}}")
}

/// An upstream with the same JSON body on `/api/users` and on `/static/users`.
async fn dictionary_upstream() -> mockito::ServerGuard {
    let mut upstream = mockito::Server::new_async().await;
    for path in ["/api/users", "/static/users"] {
        upstream
            .mock("GET", path)
            .with_header("content-type", "application/json")
            .with_header("etag", "\"v1\"")
            .with_body(api_payload())
            .expect_at_least(0)
            .create_async()
            .await;
    }
    upstream
}

/// A dictionary for the paths below `/api/`.
fn users_dictionary() -> r3v3rs3_api::compression_dictionary::CompressionDictionary {
    let mut dict = r3v3rs3_api::compression_dictionary::CompressionDictionary {
        id: r3v3rs3_api::id::ShortId::new(),
        name: "Users Schema".to_string(),
        match_pattern: "/api/*".to_string(),
        path: "/.well-known/dict/users.dict".to_string(),
        raw_data: DICT_RAW.to_string(),
        sha256_sf: String::new(),
    };
    dict.ensure_hash();
    dict
}

/// A proxy with the dictionary on a plain HTTP port and on an HTTPS port for `localhost`.
fn dictionary_storage(
    plain: &TestPort,
    secure: &TestPort,
    upstream: &str,
    root: &std::sync::Arc<r3v3rs3::certs::Cert>,
) -> TestStorage {
    use r3v3rs3::certs::Cert;
    let cert =
        std::sync::Arc::new(Cert::new_self_signed(&["localhost".parse().unwrap()], root).unwrap());
    // Without `upgrade_insecure`, the plain port answers itself instead of redirecting to HTTPS.
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        upgrade_insecure: false,
        compression: Compression {
            algorithms: vec![CompressionAlgorithm::Zstd, CompressionAlgorithm::Gzip],
            dictionaries: vec![users_dictionary()],
            min_size: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut entry = http_proxy_entry("proxy1", "plain", proxy);
    entry.proxy.ports.push("secure".parse().unwrap());
    let mut secure_entry = common::port_entry("secure", secure.multiaddr_https());
    secure_entry.port.opts.tls_termination = Some(r3v3rs3_api::tls::TlsTermination {
        server_names: vec!["localhost".into()],
        ..Default::default()
    });
    TestStorage::builder()
        .ports(vec![http_port_entry("plain", plain), secure_entry])
        .proxies(vec![entry])
        .certs(
            [(root.id, root.clone()), (cert.id, cert)]
                .into_iter()
                .collect(),
        )
        .build()
}

/// RFC 9842: a dictionary-compressed response uses `dcz` only on HTTPS (section 8), only with
/// the dictionary that the client announced for a matching path and only when the client
/// accepts `dcz` (section 6.2).
#[tokio::test]
async fn shared_compression_dictionary_serving_and_dcz_encoding() -> anyhow::Result<()> {
    let plain = alloc_tcp_port().await?;
    let secure = alloc_tcp_port().await?;
    let upstream = dictionary_upstream().await;
    let root = std::sync::Arc::new(r3v3rs3::certs::Cert::new_ca()?);
    let ca = reqwest::Certificate::from_pem(&root.pem_chain)?;
    let config = dictionary_storage(&plain, &secure, &upstream.url(), &root);
    let dict_hash = users_dictionary().sha256_sf;

    with_server(config, |_| async move {
        let client = reqwest::Client::builder()
            .add_root_certificate(ca)
            .no_gzip()
            .no_brotli()
            .build()?;
        check_dictionary_served(&client, &secure.https_url("/.well-known/dict/users.dict")).await?;
        let api_resp = request_with_dictionary(&client, &secure, &dict_hash).await?;
        check_dcz_body(&api_resp.bytes().await?)?;
        check_no_dictionary_use(&client, &plain, &secure, &dict_hash).await
    })
    .await
}

/// Requests the dictionary of a proxy with the access settings of `proxy` and returns the answer.
async fn dictionary_answer(proxy: HttpProxy) -> anyhow::Result<(u16, HeaderMap, String)> {
    let port = alloc_tcp_port().await?;
    let proxy = HttpProxy {
        routes: vec![http_route("/", "http://127.0.0.1:9", None)],
        upgrade_insecure: false,
        // Without an algorithm the compression is off and no dictionary is served at all.
        compression: Compression {
            algorithms: vec![CompressionAlgorithm::Zstd],
            dictionaries: vec![users_dictionary()],
            ..Default::default()
        },
        ..proxy
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("plain", &port)])
        .proxies(vec![http_proxy_entry("proxy1", "plain", proxy)])
        .build();
    let answer = Arc::new(Mutex::new(None));
    let slot = answer.clone();
    with_server(config, |_| async move {
        let url = port.http_url("/.well-known/dict/users.dict");
        let resp = reqwest::Client::new().get(url).send().await?;
        let (status, headers) = (resp.status().as_u16(), resp.headers().clone());
        *slot.lock().unwrap() = Some((status, headers, resp.text().await?));
        Ok(())
    })
    .await?;
    let answer = answer.lock().unwrap().take();
    answer.context("the dictionary request got no answer")
}

/// A refused client gets the refusal of the route and nothing of the dictionary.
fn assert_no_dictionary(answer: &(u16, HeaderMap, String), refusal: u16) {
    let (status, headers, body) = answer;
    assert_eq!(*status, refusal);
    assert!(headers.get("use-as-dictionary").is_none());
    assert!(!body.contains(DICT_RAW));
}

/// Source: access control comes before content (OWASP A01, broken access control). A dictionary
/// holds content of the site, so a client that the IP filter of the route refuses must get that
/// refusal and not the dictionary.
#[tokio::test]
async fn a_client_that_the_ip_filter_refuses_gets_no_dictionary() -> anyhow::Result<()> {
    let filtered = HttpProxy {
        ip_filter: r3v3rs3_api::policy::IpFilter {
            deny: vec!["127.0.0.0/8".parse()?],
            ..Default::default()
        },
        ..Default::default()
    };
    assert_no_dictionary(&dictionary_answer(filtered).await?, 403);
    Ok(())
}

/// Source: as above, for the authentication of the route: a client without credentials gets the
/// challenge (RFC 9110 section 15.5.2) and not the dictionary.
#[tokio::test]
async fn a_client_without_credentials_gets_no_dictionary() -> anyhow::Result<()> {
    use r3v3rs3_api::policy::{AuthPolicy, BasicAuth};
    let protected = HttpProxy {
        auth: AuthPolicy::Basic(BasicAuth {
            realm: "Protected".into(),
            users: vec![],
            user_file: None,
        }),
        ..Default::default()
    };
    assert_no_dictionary(&dictionary_answer(protected).await?, 401);
    Ok(())
}

/// Source: RFC 9111 section 5.2.2.7: a shared cache must not store a `private` response, and
/// section 5.2.2.9: `public` lets it store one. The route gives the dictionary only to a client
/// that its IP filter lets in, so a cache in front of the proxy must not keep the answer and
/// hand it to a client that the filter refuses.
#[tokio::test]
async fn a_shared_cache_may_not_store_a_dictionary() -> anyhow::Result<()> {
    let limited = HttpProxy {
        ip_filter: r3v3rs3_api::policy::IpFilter {
            allow: vec!["127.0.0.0/8".parse()?],
            ..Default::default()
        },
        ..Default::default()
    };
    let (status, headers, body) = dictionary_answer(limited).await?;
    assert_eq!(status, 200);
    assert_eq!(body, DICT_RAW);
    let cache_control = headers
        .get("cache-control")
        .context("the dictionary has no Cache-Control")?
        .to_str()?;
    let directives: Vec<&str> = cache_control.split(',').map(str::trim).collect();
    assert!(directives.contains(&"private"), "{cache_control}");
    assert!(!directives.contains(&"public"), "{cache_control}");
    Ok(())
}

/// RFC 9842 section 5: the body starts with the 8 fixed bytes and the SHA-256 digest of the
/// dictionary, and a Zstandard frame with the raw dictionary follows.
fn check_dcz_body(body: &[u8]) -> anyhow::Result<()> {
    use sha2::Digest;
    const MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];
    assert!(body.len() > 40, "{body:?}");
    assert_eq!(body[..8], MAGIC);
    assert_eq!(body[8..40], sha2::Sha256::digest(DICT_RAW.as_bytes())[..]);
    let mut decompressor = zstd::bulk::Decompressor::with_dictionary(DICT_RAW.as_bytes())?;
    let decompressed = decompressor.decompress(&body[40..], 10 * 1024)?;
    assert_eq!(String::from_utf8(decompressed)?, api_payload());
    Ok(())
}

/// Requests that must not get `dcz`: plain HTTP, another dictionary, a path outside the
/// dictionary pattern, and a client that does not accept `dcz`. Each gets plain `zstd`.
async fn check_no_dictionary_use(
    client: &reqwest::Client,
    plain: &TestPort,
    secure: &TestPort,
    dict_hash: &str,
) -> anyhow::Result<()> {
    let other_hash = ":AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=:";
    let cases = [
        (plain.http_url("/api/users"), "dcz, zstd", dict_hash),
        (secure.https_url("/api/users"), "dcz, zstd", other_hash),
        (secure.https_url("/static/users"), "dcz, zstd", dict_hash),
        (secure.https_url("/api/users"), "zstd", dict_hash),
    ];
    for (url, accept, hash) in cases {
        let resp = client
            .get(url.clone())
            .header(ACCEPT_ENCODING, accept)
            .header("available-dictionary", hash)
            .send()
            .await?;
        assert_eq!(resp.status(), 200, "{url}");
        assert_eq!(encoding(&resp), Some("zstd"), "{url} {accept} {hash}");
        assert_eq!(decode("zstd", &resp.bytes().await?).await?, api_payload());
    }
    Ok(())
}

/// Checks that the proxy serves the dictionary with its headers and its raw data.
async fn check_dictionary_served(client: &reqwest::Client, url: &url::Url) -> anyhow::Result<()> {
    let dict_resp = client.get(url.clone()).send().await?;
    assert_eq!(dict_resp.status(), 200);
    let dict_headers = dict_resp.headers();
    assert_eq!(
        dict_headers.get("content-type").unwrap().to_str()?,
        "application/octet-stream"
    );
    let use_as_dict = dict_headers.get("use-as-dictionary").unwrap().to_str()?;
    assert!(use_as_dict.contains("match=\"/api/*\""));
    // The dictionary keeps its long freshness lifetime in the cache of the client.
    assert_eq!(
        dict_headers.get("cache-control").unwrap().to_str()?,
        "private, max-age=31536000, immutable"
    );
    let served_bytes = dict_resp.text().await?;
    assert_eq!(served_bytes, DICT_RAW);
    Ok(())
}

/// Requests the API over HTTPS with the dictionary hash, checks the `dcz` headers (RFC 9842
/// section 6.2), and returns the response.
async fn request_with_dictionary(
    client: &reqwest::Client,
    port: &TestPort,
    dict_hash: &str,
) -> anyhow::Result<reqwest::Response> {
    let api_resp = client
        .get(port.https_url("/api/users"))
        .header(ACCEPT_ENCODING, "dcz, zstd, gzip")
        .header("available-dictionary", dict_hash)
        .send()
        .await?;

    assert_eq!(api_resp.status(), 200);
    assert_eq!(encoding(&api_resp), Some("dcz"));
    let api_headers = api_resp.headers();
    assert_eq!(api_headers[ETAG], "W/\"v1\"");
    let vary_items = api_headers
        .get_all(VARY)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect::<Vec<_>>();
    assert!(vary_items.contains(&"Available-Dictionary"));
    assert!(vary_items.contains(&"Accept-Encoding"));
    Ok(api_resp)
}

/// The upstream server of an app behind the proxy, which answers with plain bodies, as nginx
/// with `gzip_proxied off` does for a request that carries `Via`. It keeps the headers of the
/// last `/page` request and the sender of the body that `/live` streams.
#[derive(Clone, Default)]
struct PlainUpstream {
    seen: Arc<Mutex<Option<HeaderMap>>>,
    live: Arc<Mutex<Option<LiveSender>>>,
}

/// Sends the next part of the body that `/live` streams.
type LiveSender = mpsc::Sender<Result<Bytes, Infallible>>;

const LIVE_FIRST: &str = "<p>the first part of the page</p>";
const LIVE_REST: &str = "<p>the rest of the page</p>";

fn app_page() -> String {
    "<p>r3v3rs3 app page</p>".repeat(100)
}

async fn plain_page(
    State(upstream): State<PlainUpstream>,
    headers: HeaderMap,
) -> impl IntoResponse {
    *upstream.seen.lock().expect("the headers lock") = Some(headers);
    (
        [(CONTENT_TYPE, "text/html; charset=utf-8"), (ETAG, "\"v1\"")],
        app_page(),
    )
}

/// Sends the first part at once and the rest only when the test sends it.
async fn live_page(State(upstream): State<PlainUpstream>) -> impl IntoResponse {
    let (sender, receiver) = mpsc::channel(4);
    sender
        .try_send(Ok(Bytes::from_static(LIVE_FIRST.as_bytes())))
        .expect("an empty channel");
    *upstream.live.lock().expect("the sender lock") = Some(sender);
    let stream = tokio_stream::wrappers::ReceiverStream::new(receiver);
    (
        [(CONTENT_TYPE, "text/html; charset=utf-8")],
        axum::body::Body::from_stream(stream),
    )
}

/// RFC 9110 section 7.6.3: the proxy sends `Via` to the upstream server, and nginx with
/// `gzip_proxied off` then answers with a plain body. The proxy of a platform app compresses
/// that body itself (section 8.4), adds `Vary: Accept-Encoding` (section 12.5.5) and weakens the
/// ETag (section 8.8.3). It forwards the end-to-end `Accept-Encoding` header (section 7.6.1), and
/// a body of unknown length reaches the client as it arrives, not when it ends.
#[tokio::test]
async fn an_app_proxy_compresses_the_plain_body_of_its_upstream() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let upstream = PlainUpstream::default();
    let router = axum::Router::new()
        .route("/page", axum::routing::get(plain_page))
        .route("/live", axum::routing::get(live_page))
        .with_state(upstream.clone());
    let url = common::serve_http_upstream(router).await?;
    // The compression that the platform gives every app (`app_compression`).
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", url.as_str(), None)],
        upgrade_insecure: false,
        compression: Compression {
            algorithms: vec![
                CompressionAlgorithm::Zstd,
                CompressionAlgorithm::Brotli,
                CompressionAlgorithm::Gzip,
            ],
            ..Default::default()
        },
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("apps", &port)])
        .proxies(vec![http_proxy_entry("app", "apps", proxy)])
        .build();
    with_server(config, |_| async move {
        let client = reqwest::Client::builder().no_gzip().no_brotli().build()?;
        check_plain_page(&client, &port, &upstream).await?;
        check_live_page(&client, &port, &upstream).await
    })
    .await
}

async fn check_plain_page(
    client: &reqwest::Client,
    port: &TestPort,
    upstream: &PlainUpstream,
) -> anyhow::Result<()> {
    let resp = get_encoded(client, port, "/page", "gzip").await?;
    assert_eq!(resp.status(), 200);
    assert_eq!(encoding(&resp), Some("gzip"));
    assert_eq!(resp.headers()[VARY], "Accept-Encoding");
    assert_eq!(resp.headers()[ETAG], "W/\"v1\"");
    assert_eq!(decode("gzip", &resp.bytes().await?).await?, app_page());
    let seen = upstream
        .seen
        .lock()
        .expect("the headers lock")
        .clone()
        .context("the upstream got no request")?;
    assert_eq!(seen[ACCEPT_ENCODING], "gzip");
    assert!(seen.contains_key(VIA), "{seen:?}");
    Ok(())
}

async fn check_live_page(
    client: &reqwest::Client,
    port: &TestPort,
    upstream: &PlainUpstream,
) -> anyhow::Result<()> {
    let mut resp = get_encoded(client, port, "/live", "gzip").await?;
    assert_eq!(encoding(&resp), Some("gzip"));
    let mut decoder = async_compression::tokio::write::GzipDecoder::new(Vec::new());
    read_until(&mut resp, &mut decoder, LIVE_FIRST).await?;
    let sender = upstream
        .live
        .lock()
        .expect("the sender lock")
        .take()
        .context("the upstream did not stream")?;
    sender
        .send(Ok(Bytes::from_static(LIVE_REST.as_bytes())))
        .await?;
    drop(sender);
    while let Some(chunk) = resp.chunk().await? {
        decoder.write_all(&chunk).await?;
    }
    decoder.shutdown().await?;
    let body = String::from_utf8(decoder.into_inner())?;
    assert_eq!(body, format!("{LIVE_FIRST}{LIVE_REST}"));
    Ok(())
}

/// Reads the response until the decoded body is `expected`. The upstream sends nothing more
/// before this returns, so a proxy that holds the body back runs into the timeout.
async fn read_until(
    resp: &mut reqwest::Response,
    decoder: &mut async_compression::tokio::write::GzipDecoder<Vec<u8>>,
    expected: &str,
) -> anyhow::Result<()> {
    while decoder.get_ref().as_slice() != expected.as_bytes() {
        let chunk = tokio::time::timeout(Duration::from_secs(10), resp.chunk())
            .await
            .context("the proxy held back the first part of the body")??
            .context("the body ended before its first part")?;
        decoder.write_all(&chunk).await?;
        decoder.flush().await?;
    }
    Ok(())
}
