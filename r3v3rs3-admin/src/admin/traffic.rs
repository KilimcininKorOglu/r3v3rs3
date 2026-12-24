use super::openapi::ErrorResponses;
use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    response::sse::{Event, KeepAlive, Sse},
};
use futures::{Stream, StreamExt};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::traffic::{
    AccessLogEntry, AccessLogQuery, ActiveConnectionInfo, HeaderEntry, RequestReplayRequest,
    RequestReplayResponse, TrafficGeoDistribution,
};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::SocketAddr;
use tokio_stream::wrappers::BroadcastStream;

/// Returns recent HTTP access logs matching the query filters, newest first.
#[utoipa::path(
    get,
    path = "/",
    tag = "traffic",
    operation_id = "get_traffic",
    params(AccessLogQuery),
    responses((status = 200, description = "Recent access log entries.", body = Vec<AccessLogEntry>), ErrorResponses)
)]
pub async fn get(
    Extension(caller): Extension<Caller>,
    Query(query): Query<AccessLogQuery>,
) -> Result<Json<Vec<AccessLogEntry>>, AppError> {
    let entries = crate::proxy::access_log::recent(&query);
    let filtered = entries
        .into_iter()
        .filter(|e| can_see_entry(&caller, e))
        .collect();
    Ok(Json(filtered))
}

/// Streams live HTTP access logs as Server-Sent Events.
#[utoipa::path(
    get,
    path = "/live",
    tag = "traffic",
    operation_id = "stream_traffic",
    params(AccessLogQuery),
    responses((status = 200, description = "Live access log stream.", content_type = "text/event-stream"), ErrorResponses)
)]
pub async fn live(
    Extension(caller): Extension<Caller>,
    Query(query): Query<AccessLogQuery>,
) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let rx = crate::proxy::access_log::subscribe();
    let stream = BroadcastStream::new(rx).filter_map(move |item| {
        let caller = caller.clone();
        let query = query.clone();
        async move {
            match item {
                Ok(entry) if can_see_entry(&caller, &entry) && entry.matches(&query) => {
                    serde_json::to_string(&entry)
                        .ok()
                        .map(|data| Ok(Event::default().data(data)))
                }
                _ => None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn can_see_entry(caller: &Caller, entry: &AccessLogEntry) -> bool {
    match entry.resource_id {
        Some(id) => caller.can_see(id),
        None => caller.proxies.is_none(),
    }
}

/// Returns the aggregated geographic distribution and top countries of recent access traffic.
#[utoipa::path(
    get,
    path = "/geo",
    tag = "traffic",
    operation_id = "get_traffic_geo",
    params(AccessLogQuery),
    responses((status = 200, description = "Geographical traffic distribution.", body = TrafficGeoDistribution), ErrorResponses)
)]
pub async fn geo(
    Extension(caller): Extension<Caller>,
    Query(query): Query<AccessLogQuery>,
) -> Result<Json<TrafficGeoDistribution>, AppError> {
    if let Some(id) = query.resource_id
        && !caller.can_see(id)
    {
        return Err(AppError::from(r3v3rs3_api::error::Error::IdNotFound {
            id: id.to_string(),
        }));
    }
    let res = if let Some(id) = query.resource_id {
        crate::proxy::access_log::geo_distribution(Some(&id))
    } else if let Some(proxies) = &caller.proxies {
        crate::proxy::access_log::geo_distribution_matching(|id| {
            id.is_some_and(|p| proxies.contains(p))
        })
    } else {
        crate::proxy::access_log::geo_distribution(None)
    };
    Ok(Json(res))
}

/// Returns the detailed access log entry matching the given ID.
#[utoipa::path(
    get,
    path = "/{id}",
    tag = "traffic",
    operation_id = "get_traffic_entry",
    params(("id" = u64, Path, description = "Access log entry ID.")),
    responses((status = 200, description = "The access log entry.", body = AccessLogEntry), ErrorResponses)
)]
pub async fn get_entry(
    Extension(caller): Extension<Caller>,
    Path(id): Path<u64>,
) -> Result<Json<AccessLogEntry>, AppError> {
    let entry = crate::proxy::access_log::get_by_id(id)
        .filter(|e| can_see_entry(&caller, e))
        .ok_or_else(|| {
            AppError::from(r3v3rs3_api::error::Error::IdNotFound { id: id.to_string() })
        })?;
    Ok(Json(entry))
}

fn is_hop_by_hop_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "content-length"
    )
}

fn is_cloud_metadata(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 169 && b == 254
        }
        std::net::IpAddr::V6(v6) => {
            // The metadata service of AWS answers on this address, which is not link-local.
            const AWS: std::net::Ipv6Addr =
                std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);
            v6 == AWS || v6.is_unicast_link_local()
        }
    }
}

fn is_restricted_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = v4.octets();
    matches!(a, 0 | 10)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..=127).contains(&b))
}

fn is_restricted_ip(ip: std::net::IpAddr) -> bool {
    if is_cloud_metadata(ip) || ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => is_restricted_ipv4(v4),
        std::net::IpAddr::V6(v6) => (v6.octets()[0] & 0xfe) == 0xfc,
    }
}

fn is_cloud_metadata_domain(domain: &str) -> bool {
    let lower = domain.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('.');
    trimmed == "metadata.google.internal" || trimmed == "instance-data"
}

fn is_blocked_domain(domain: &str) -> bool {
    let lower = domain.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('.');
    if trimmed == "localhost" {
        return true;
    }
    const SUFFIXES: &[&str] = &[
        ".localhost",
        ".local",
        ".internal",
        ".lan",
        ".home.arpa",
        ".corp",
    ];
    SUFFIXES.iter().any(|suffix| trimmed.ends_with(suffix))
}

/// The DNS answer that passed the destination check. The client of a replay connects only to
/// these addresses, so a second DNS answer cannot send it elsewhere.
#[derive(Debug)]
struct CheckedAddrs(Result<Vec<SocketAddr>, String>);

impl Resolve for CheckedAddrs {
    fn resolve(&self, _name: Name) -> Resolving {
        let answer = match &self.0 {
            Ok(addrs) => Ok(Box::new(addrs.clone().into_iter()) as Addrs),
            Err(err) => Err(err.clone().into()),
        };
        Box::pin(std::future::ready(answer))
    }
}

async fn system_lookup(host: String, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
    Ok(addrs.collect())
}

/// Refuses a forbidden destination and returns the addresses that the replay may connect to.
/// A failed lookup is not a refusal: it makes the request fail like any other connection error.
async fn check_replay_target<F, Fut>(
    parsed: &url::Url,
    allow_internal: bool,
    lookup: F,
) -> Result<CheckedAddrs, AppError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    validate_replay_target(parsed, allow_internal)?;
    let Some(url::Host::Domain(domain)) = parsed.host() else {
        // The client does not resolve an IP address.
        return Ok(CheckedAddrs(Ok(Vec::new())));
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    let answer = lookup(domain.to_string(), port).await;
    for addr in answer.iter().flatten() {
        validate_ip_target(addr.ip(), allow_internal)?;
    }
    Ok(CheckedAddrs(answer.map_err(|err| err.to_string())))
}

/// The error of a replay that is not sent. The caller can correct the request, so it is a 400.
fn invalid_replay(reason: impl Into<String>) -> AppError {
    let reason = reason.into();
    AppError::R3v3rs3(r3v3rs3_api::error::Error::InvalidReplayRequest { reason })
}

fn validate_replay_target(parsed: &url::Url, allow_internal: bool) -> Result<(), AppError> {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(invalid_replay(
            "only http and https schemes are supported for replay",
        ));
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => validate_ip_target(ip.into(), allow_internal),
        Some(url::Host::Ipv6(ip)) => validate_ip_target(ip.into(), allow_internal),
        Some(url::Host::Domain(domain)) => validate_domain_target(domain, allow_internal),
        None => Err(invalid_replay("missing host in replay URL")),
    }
}

fn validate_domain_target(domain: &str, allow_internal: bool) -> Result<(), AppError> {
    if is_cloud_metadata_domain(domain) {
        return Err(invalid_replay(
            "access to cloud metadata services is forbidden",
        ));
    }

    if is_blocked_domain(domain) && !allow_internal {
        return Err(invalid_replay(
            "replay destination targets an internal domain",
        ));
    }
    Ok(())
}

fn validate_ip_target(ip: std::net::IpAddr, allow_internal: bool) -> Result<(), AppError> {
    // `::ffff:a.b.c.d` reaches the IPv4 address `a.b.c.d`.
    let ip = ip.to_canonical();
    if is_cloud_metadata(ip) {
        return Err(invalid_replay(
            "access to cloud metadata services is forbidden",
        ));
    }
    if !allow_internal && is_restricted_ip(ip) {
        return Err(invalid_replay(
            "replay destination targets a private or loopback address",
        ));
    }
    Ok(())
}

/// Replays a captured or custom HTTP/WebSocket request to its target destination.
#[utoipa::path(
    post,
    path = "/replay",
    tag = "traffic",
    operation_id = "replay_traffic_request",
    request_body = RequestReplayRequest,
    responses((status = 200, description = "Result of replaying the request.", body = RequestReplayResponse), ErrorResponses)
)]
pub async fn replay(
    Extension(caller): Extension<Caller>,
    Json(request): Json<RequestReplayRequest>,
) -> Result<Json<RequestReplayResponse>, AppError> {
    caller
        .authorize(Permission::Admin)
        .map_err(AppError::from)?;
    send_replay(request, system_lookup).await.map(Json)
}

/// Builds the client of one replay. A proxy of the environment or a redirect would connect to an
/// address that did not pass `check_replay_target`, so the client uses neither.
fn replay_client(
    request: &RequestReplayRequest,
    addrs: CheckedAddrs,
) -> Result<reqwest::Client, AppError> {
    let timeout =
        std::time::Duration::from_millis(request.timeout_ms.unwrap_or(10_000).clamp(500, 30_000));
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(addrs)
        .danger_accept_invalid_certs(request.insecure_skip_verify)
        .build()
        .map_err(|e| AppError::Anyhow(e.into()))
}

/// Adds the headers and the body of the replay to the request.
fn replay_message(
    mut builder: reqwest::RequestBuilder,
    request: RequestReplayRequest,
) -> Result<reqwest::Request, AppError> {
    for h in &request.headers {
        if !is_hop_by_hop_header(&h.name) {
            builder = builder.header(&h.name, &h.value);
        }
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }
    builder
        .build()
        .map_err(|_| invalid_replay("a header name or value is not valid"))
}

async fn send_replay<F, Fut>(
    request: RequestReplayRequest,
    lookup: F,
) -> Result<RequestReplayResponse, AppError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: Future<Output = std::io::Result<Vec<SocketAddr>>>,
{
    let parsed_url = url::Url::parse(&request.url)
        .map_err(|err| invalid_replay(format!("the URL is not valid: {err}")))?;
    let method = reqwest::Method::from_bytes(request.method.as_bytes())
        .map_err(|_| invalid_replay(format!("the method is not valid: {:?}", request.method)))?;
    let addrs = check_replay_target(&parsed_url, request.allow_internal, lookup).await?;
    let client = replay_client(&request, addrs)?;
    let outgoing = replay_message(client.request(method, parsed_url), request)?;

    let start = std::time::Instant::now();
    match client.execute(outgoing).await {
        Ok(res) => {
            let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
            Ok(replay_answer(res, latency_ms).await)
        }
        Err(err) => {
            let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
            Ok(RequestReplayResponse {
                status: 502,
                latency_ms,
                headers: Vec::new(),
                body: String::new(),
                error: Some(err.to_string()),
            })
        }
    }
}

/// The longest part of a replay response body that the server reads. The target chooses the size of
/// its response, so the server must not hold all of it in memory.
const MAX_REPLAY_BODY: usize = 1024 * 1024;

async fn replay_answer(mut res: reqwest::Response, latency_ms: f64) -> RequestReplayResponse {
    let headers = res
        .headers()
        .iter()
        .map(|(k, v)| HeaderEntry::new(k.as_str(), v.to_str().unwrap_or_default()))
        .collect();
    let (body, error) = read_replay_body(&mut res).await;
    RequestReplayResponse {
        status: res.status().as_u16(),
        latency_ms,
        headers,
        body,
        error,
    }
}

/// Reads at most `MAX_REPLAY_BODY` bytes. The error tells why the returned body is not whole.
async fn read_replay_body(res: &mut reqwest::Response) -> (String, Option<String>) {
    let mut body = Vec::new();
    let error = loop {
        match res.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_REPLAY_BODY - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                if chunk.len() > room {
                    break Some(format!(
                        "the response body is longer than {MAX_REPLAY_BODY} bytes; only its start is shown"
                    ));
                }
            }
            Ok(None) => break None,
            Err(err) => break Some(format!("the response body is not complete: {err}")),
        }
    };
    (String::from_utf8_lossy(&body).into_owned(), error)
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
pub struct ConnectionListQuery {
    pub proxy_id: Option<ShortId>,
}

/// Lists active long-lived connections and streams.
#[utoipa::path(
    get,
    path = "/connections",
    tag = "traffic",
    operation_id = "list_traffic_connections",
    params(
        ConnectionListQuery
    ),
    responses((status = 200, description = "List of active long-lived connections.", body = Vec<ActiveConnectionInfo>), ErrorResponses)
)]
pub async fn list_connections(
    Extension(caller): Extension<Caller>,
    Query(query): Query<ConnectionListQuery>,
) -> Result<Json<Vec<ActiveConnectionInfo>>, AppError> {
    caller.authorize(Permission::Read)?;
    let conns = crate::proxy::connection_tracker::list(query.proxy_id.as_ref());
    let filtered = conns
        .into_iter()
        .filter(|c| match c.proxy_id {
            Some(id) => caller.can_see(id),
            None => caller.proxies.is_none(),
        })
        .collect();
    Ok(Json(filtered))
}

/// Terminates an active connection by its unique ID.
#[utoipa::path(
    delete,
    path = "/connections/{id}",
    tag = "traffic",
    operation_id = "terminate_traffic_connection",
    params(("id" = ShortId, Path, description = "Connection ID.")),
    responses((status = 200, description = "The connection was terminated."), ErrorResponses)
)]
pub async fn terminate_connection(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<ShortId>,
) -> Result<Json<()>, AppError> {
    caller.authorize(Permission::Edit)?;
    crate::proxy::connection_tracker::terminate(id)?;
    let record =
        crate::audit::AuditRecord::new(r3v3rs3_api::audit::AuditAction::TerminateTrafficConnection);
    state
        .record_audit(&caller.username, caller.client, record)
        .await;
    Ok(Json(()))
}

/// Returns HTTP stream priority metrics and adaptive backpressure counters.
#[utoipa::path(
    get,
    path = "/priority",
    tag = "traffic",
    operation_id = "get_traffic_priority_stats",
    responses((status = 200, description = "Stream priority statistics.", body = r3v3rs3_api::priority::StreamPriorityStats), ErrorResponses)
)]
pub async fn priority_stats(
    Extension(caller): Extension<Caller>,
) -> Result<Json<r3v3rs3_api::priority::StreamPriorityStats>, AppError> {
    caller.authorize(Permission::Read)?;
    Ok(Json(
        r3v3rs3_api::priority::GLOBAL_STREAM_CONTROLLER.stats(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts a server on the loopback address that answers every request with its `Host` header.
    async fn echo_host_server() -> SocketAddr {
        // The server installs the provider at start; another test may have installed it already.
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        let app = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
            let host = headers.get(axum::http::header::HOST);
            host.map(|value| value.as_bytes().to_vec())
                .unwrap_or_default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    }

    fn replay_of(url: String) -> RequestReplayRequest {
        RequestReplayRequest {
            method: "GET".to_string(),
            url,
            headers: Vec::new(),
            body: None,
            timeout_ms: Some(5_000),
            allow_internal: true,
            insecure_skip_verify: false,
        }
    }

    /// Source: OWASP SSRF Prevention (DNS pinning). A second lookup can return another address
    /// than the one that was checked, so the request goes to the checked address itself. The
    /// name exists only in the lookup of the test (RFC 6761 section 6.2 reserves `.test`).
    #[tokio::test]
    async fn a_replay_connects_to_the_address_that_was_checked() {
        let server = echo_host_server().await;
        let port = server.port();
        let request = replay_of(format!("http://replay.test:{port}/"));
        let answer = send_replay(request, |host, asked_port| async move {
            assert_eq!((host.as_str(), asked_port), ("replay.test", port));
            Ok(vec![server])
        })
        .await
        .map_err(|err| err.to_string())
        .unwrap();
        assert_eq!(answer.status, 200, "{answer:?}");
        assert_eq!(answer.body, format!("replay.test:{port}"));
    }

    /// Source: OWASP SSRF Prevention. An address that could not be checked must not be used:
    /// `localhost` resolves for everyone else, so only the refusal keeps the server unreached.
    #[tokio::test]
    async fn a_replay_is_not_sent_when_the_lookup_of_the_check_fails() {
        let port = echo_host_server().await.port();
        let request = replay_of(format!("http://localhost:{port}/"));
        let failed = |_, _| std::future::ready(Err(std::io::Error::other("lookup failed")));
        let answer = send_replay(request, failed)
            .await
            .map_err(|err| err.to_string())
            .unwrap();
        assert_eq!(answer.status, 502, "{answer:?}");
        assert!(answer.body.is_empty(), "{answer:?}");
        assert!(answer.error.is_some(), "{answer:?}");
    }

    #[test]
    fn cloud_metadata_is_always_forbidden() {
        let meta_v4 = url::Url::parse("http://169.254.169.254/latest/meta-data").unwrap();
        assert!(validate_replay_target(&meta_v4, false).is_err());
        assert!(validate_replay_target(&meta_v4, true).is_err());

        let meta_domain =
            url::Url::parse("http://metadata.google.internal/computeMetadata/v1").unwrap();
        assert!(validate_replay_target(&meta_domain, false).is_err());
        assert!(validate_replay_target(&meta_domain, true).is_err());
    }

    /// Source: the EC2 user guide names `fd00:ec2::254` as the IPv6 address of the instance
    /// metadata service. It is a unique local address (RFC 4193), so `allow_internal` opens its
    /// neighbours but never the service, which hands out the credentials of the server.
    #[test]
    fn the_ipv6_metadata_address_is_always_forbidden() {
        for allow_internal in [false, true] {
            let metadata = url::Url::parse("http://[fd00:ec2::254]/latest/meta-data").unwrap();
            assert!(
                validate_replay_target(&metadata, allow_internal).is_err(),
                "allow_internal: {allow_internal}"
            );
        }
        let neighbour = url::Url::parse("http://[fd00:ec2::1]/").unwrap();
        assert!(validate_replay_target(&neighbour, true).is_ok());
    }

    #[test]
    fn internal_and_loopback_destinations_require_allow_internal() {
        let loopback = url::Url::parse("http://127.0.0.1:8080/metrics").unwrap();
        assert!(validate_replay_target(&loopback, false).is_err());
        assert!(validate_replay_target(&loopback, true).is_ok());

        let private_ip = url::Url::parse("http://10.0.1.5:8080/status").unwrap();
        assert!(validate_replay_target(&private_ip, false).is_err());
        assert!(validate_replay_target(&private_ip, true).is_ok());

        let local_domain = url::Url::parse("http://localhost:3000/").unwrap();
        assert!(validate_replay_target(&local_domain, false).is_err());
        assert!(validate_replay_target(&local_domain, true).is_ok());
    }

    #[test]
    fn public_destinations_are_allowed() {
        for url in [
            "https://93.184.216.34/test",
            "https://[2606:4700::1111]/test",
        ] {
            let public_url = url::Url::parse(url).unwrap();
            assert!(validate_replay_target(&public_url, false).is_ok(), "{url}");
        }
    }

    /// Source: RFC 3986 section 3.2.2 (an IPv6 address stands in brackets in a URL) and RFC 4291
    /// section 2.5.5.2 (`::ffff:a.b.c.d` is the IPv4 address `a.b.c.d`). Another spelling of a
    /// refused address must not open it (OWASP SSRF Prevention).
    #[test]
    fn an_ipv6_literal_does_not_bypass_the_destination_check() {
        let mut accepted = Vec::new();
        for (url, allow_internal) in [
            ("http://[::1]:8080/", false),
            ("http://[::]:8080/", false),
            ("http://[fd00::5]/", false),
            ("http://[::ffff:127.0.0.1]:8080/", false),
            ("http://[::ffff:10.0.1.5]/", false),
            ("http://[::ffff:169.254.169.254]/latest/meta-data/", true),
            ("http://[fe80::1]/", true),
        ] {
            let parsed = url::Url::parse(url).unwrap();
            if validate_replay_target(&parsed, allow_internal).is_ok() {
                accepted.push(url);
            }
        }
        assert!(accepted.is_empty(), "{accepted:?}");

        // A DNS answer can hold the mapped form too.
        let mapped = "::ffff:169.254.169.254".parse().unwrap();
        assert!(validate_ip_target(mapped, true).is_err());

        let loopback = url::Url::parse("http://[::1]:8080/").unwrap();
        assert!(validate_replay_target(&loopback, true).is_ok());
    }
}
