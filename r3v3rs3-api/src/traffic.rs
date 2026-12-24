use crate::id::ShortId;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};

/// A single HTTP header entry (key-value pair).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HeaderEntry {
    pub name: String,
    pub value: String,
}

impl HeaderEntry {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// An HTTP access log record emitted by the proxy engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AccessLogEntry {
    pub id: u64,
    #[serde(
        serialize_with = "serialize_timestamp_ms",
        deserialize_with = "deserialize_timestamp_ms"
    )]
    #[schema(value_type = u64)]
    pub timestamp: OffsetDateTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<ShortId>,
    pub client_ip: String,
    pub method: String,
    pub host: String,
    pub uri: String,
    pub status: u16,
    pub latency_ms: f64,
    pub proto: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<HeaderEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<HeaderEntry>,
    /// A small JSON or form body, with the values of its secret fields hidden. A body of another
    /// format is not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_websocket: Option<bool>,
}

/// Request payload to replay an HTTP or WebSocket handshake request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RequestReplayRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<HeaderEntry>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub allow_internal: bool,
    #[serde(default)]
    pub insecure_skip_verify: bool,
}

/// Execution result of a replayed request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RequestReplayResponse {
    pub status: u16,
    pub latency_ms: f64,
    #[serde(default)]
    pub headers: Vec<HeaderEntry>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn serialize_timestamp_ms<S>(timestamp: &OffsetDateTime, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let ms = (timestamp.unix_timestamp_nanos() / 1_000_000) as i64;
    serializer.serialize_i64(ms)
}

fn deserialize_timestamp_ms<'de, D>(deserializer: D) -> Result<OffsetDateTime, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let ms = i64::deserialize(deserializer)?;
    OffsetDateTime::from_unix_timestamp_nanos((ms as i128) * 1_000_000)
        .map_err(serde::de::Error::custom)
}

/// Query parameters for filtering access logs.
#[derive(Clone, Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AccessLogQuery {
    pub resource_id: Option<ShortId>,
    pub status: Option<u16>,
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub since_id: Option<u64>,
    pub country: Option<String>,
}

/// Statistics of HTTP traffic originating from a specific country.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CountryTrafficStat {
    /// Two-letter ISO country code (e.g. "TR", "US", "DE") or "XX" for unresolved/private IPs.
    pub country: String,
    /// Total count of HTTP requests from this country.
    pub count: u64,
    /// Percentage of total resolved requests.
    pub percentage: f64,
}

/// Aggregated geographical distribution of access traffic across countries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TrafficGeoDistribution {
    /// Total number of requests evaluated with valid country resolution.
    pub total_resolved: u64,
    /// Top countries ranked by request count (up to top 10).
    pub top_countries: Vec<CountryTrafficStat>,
    /// Full mapping of ISO country code to request count.
    pub country_counts: std::collections::BTreeMap<String, u64>,
}

impl AccessLogEntry {
    /// Checks whether this entry satisfies the given query filters.
    pub fn matches(&self, query: &AccessLogQuery) -> bool {
        self.matches_resource(query.resource_id.as_ref())
            && self.matches_status(query.status)
            && self.matches_since_id(query.since_id)
            && self.matches_search(query.search.as_deref())
            && self.matches_country(query.country.as_deref())
    }

    fn matches_resource(&self, resource_id: Option<&ShortId>) -> bool {
        match resource_id {
            Some(expected) => self.resource_id.as_ref() == Some(expected),
            None => true,
        }
    }

    fn matches_status(&self, status: Option<u16>) -> bool {
        match status {
            Some(expected) => self.status == expected,
            None => true,
        }
    }

    fn matches_since_id(&self, since_id: Option<u64>) -> bool {
        match since_id {
            Some(min_id) => self.id > min_id,
            None => true,
        }
    }

    fn matches_country(&self, country: Option<&str>) -> bool {
        match country {
            Some(expected) if !expected.trim().is_empty() => self
                .country
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(expected.trim())),
            _ => true,
        }
    }

    fn matches_search(&self, search: Option<&str>) -> bool {
        let Some(search) = search.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        let needle = search.to_lowercase();
        self.uri.to_lowercase().contains(&needle)
            || self.client_ip.to_lowercase().contains(&needle)
            || self.host.to_lowercase().contains(&needle)
            || self.method.to_lowercase().contains(&needle)
            || self.status.to_string().contains(&needle)
    }

    /// The URL that the client requested. The host comes from `Host` like the route of the request,
    /// and from the URI only without `Host` (HTTP/2 and HTTP/3). Gives nothing when the entry names
    /// no valid host, because the client could then choose the host of the URL with the path.
    pub fn request_url(&self) -> Option<String> {
        let scheme = if self.proto == "http" {
            "http"
        } else {
            "https"
        };
        let (authority, path) = split_request_target(&self.uri)?;
        let host = if self.host.is_empty() {
            authority
        } else {
            &self.host
        };
        is_host_and_port(host).then(|| format!("{scheme}://{host}{path}"))
    }
}

/// The authority and the path with the query string of a request target. The authority of a target
/// that holds only a path is empty (RFC 9112 section 3.2).
fn split_request_target(target: &str) -> Option<(&str, &str)> {
    if target.starts_with('/') {
        return Some(("", target));
    }
    let rest = target
        .strip_prefix("https://")
        .or_else(|| target.strip_prefix("http://"))?;
    Some(rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len())))
}

/// Whether the text holds only the characters of a host name or an IP address with a port, so it
/// cannot end the authority of a URL or add a user name to it.
fn is_host_and_port(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c))
}

/// The protocol of an active long-lived connection or stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionProtocol {
    /// Upgraded WebSocket connection.
    WebSocket,
    /// Raw TCP proxy stream.
    Tcp,
    /// Server-Sent Events (SSE) stream.
    Sse,
    /// Generic HTTP connection upgrade (HTTP/1.1 Upgrade or HTTP/2 CONNECT).
    HttpUpgrade,
}

impl ConnectionProtocol {
    /// Returns a short display label for the protocol.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WebSocket => "WebSocket",
            Self::Tcp => "TCP",
            Self::Sse => "SSE",
            Self::HttpUpgrade => "Upgrade",
        }
    }
}

/// Information about an active long-lived connection or stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ActiveConnectionInfo {
    /// Unique identifier of the connection.
    pub id: ShortId,
    /// Client remote socket address.
    pub client_addr: String,
    /// Associated proxy ID if known.
    pub proxy_id: Option<ShortId>,
    /// Associated proxy name.
    pub proxy_name: String,
    /// Connection protocol.
    pub protocol: ConnectionProtocol,
    /// Upstream target socket address or URL.
    pub upstream_addr: String,
    /// Timestamp when the connection was accepted.
    #[serde(
        serialize_with = "serialize_timestamp_ms",
        deserialize_with = "deserialize_timestamp_ms"
    )]
    #[schema(value_type = u64)]
    pub started_at: OffsetDateTime,
    /// Active connection duration in seconds.
    pub uptime_secs: u64,
    /// Total bytes sent to the client.
    pub bytes_sent: u64,
    /// Total bytes received from the client.
    pub bytes_received: u64,
    /// Estimated instantaneous transfer speed in bytes per second.
    pub current_rate_bps: u64,
}

/// Request to terminate an active connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TerminateConnectionRequest {
    /// Optional operator comment or reason for termination.
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(id: u64, status: u16, uri: &str) -> AccessLogEntry {
        AccessLogEntry {
            id,
            timestamp: OffsetDateTime::UNIX_EPOCH,
            resource_id: Some("app-prx".parse().unwrap()),
            client_ip: "192.168.1.100".to_string(),
            method: "GET".to_string(),
            host: "example.com".to_string(),
            uri: uri.to_string(),
            status,
            latency_ms: 12.5,
            proto: "HTTP/2.0".to_string(),
            error: None,
            country: None,
            request_headers: vec![HeaderEntry::new("User-Agent", "r3v3rs3-test")],
            response_headers: vec![HeaderEntry::new("Content-Type", "application/json")],
            request_body: None,
            response_body: None,
            content_type: Some("application/json".to_string()),
            is_websocket: Some(false),
        }
    }

    fn request_url(proto: &str, host: &str, uri: &str) -> Option<String> {
        let entry = AccessLogEntry {
            proto: proto.to_string(),
            host: host.to_string(),
            ..sample_entry(1, 200, uri)
        };
        entry.request_url()
    }

    /// Source: RFC 9110 section 7.1 (the target URI takes its scheme from the connection and its
    /// authority from the request), RFC 9113 section 8.3.1 and RFC 9114 section 3.1 (HTTP/3 is
    /// always `https`). `Host` picks the route, so a client that names another host in the URI must
    /// not send the replay there.
    #[test]
    fn the_request_url_is_the_address_that_the_client_used() {
        for (proto, host, uri, expected) in [
            ("http", "a.test:8080", "/x?q=1", "http://a.test:8080/x?q=1"),
            ("https", "a.test:8443", "/x", "https://a.test:8443/x"),
            (
                "https",
                "[2001:db8::1]:8443",
                "/",
                "https://[2001:db8::1]:8443/",
            ),
            (
                "https",
                "",
                "https://a.test:8443/x",
                "https://a.test:8443/x",
            ),
            ("h3", "", "https://a.test/x?q=1", "https://a.test/x?q=1"),
            ("http", "", "http://a.test?q=1", "http://a.test/?q=1"),
            (
                "https",
                "a.test",
                "//evil.test/x",
                "https://a.test//evil.test/x",
            ),
            ("http", "a.test", "http://evil.test/x", "http://a.test/x"),
        ] {
            let url = request_url(proto, host, uri).and_then(|url| url::Url::parse(&url).ok());
            let expected = url::Url::parse(expected).ok();
            assert_eq!(url, expected, "{proto} {host} {uri}");
        }
    }

    /// Source: RFC 3986 section 3.2 and the URL parser of WHATWG. `https:///evil.test` and
    /// `https://\evil.test` name the host `evil.test`, so a client without a valid `Host` could
    /// choose where a replay goes.
    #[test]
    fn an_entry_without_a_valid_host_has_no_request_url() {
        for host in [
            "",
            "/evil.test",
            "\\evil.test",
            "a.test/x",
            "user:pass@evil.test",
            "a.test#",
            "a.test?",
            "a.test x",
        ] {
            assert_eq!(request_url("https", host, "/evil.test/x"), None, "{host}");
        }
        let hidden = "https://[REDACTED]@a.test/x";
        for uri in ["*", "a.test:443", "https:///x", hidden] {
            assert_eq!(request_url("https", "", uri), None, "{uri}");
        }
    }

    #[test]
    fn serde_roundtrip() {
        let entry = sample_entry(1, 200, "/api/v1/health");
        let json = serde_json::to_string(&entry).unwrap();
        let decoded: AccessLogEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(entry, decoded);
    }

    #[test]
    fn query_matching_status() {
        let entry = sample_entry(1, 404, "/not-found");
        let mut query = AccessLogQuery::default();
        assert!(entry.matches(&query));

        query.status = Some(404);
        assert!(entry.matches(&query));

        query.status = Some(200);
        assert!(!entry.matches(&query));
    }

    #[test]
    fn query_matching_search() {
        let entry = sample_entry(10, 200, "/v1/users/42");
        let query = AccessLogQuery {
            search: Some("users".to_string()),
            ..Default::default()
        };
        assert!(entry.matches(&query));

        let query_ip = AccessLogQuery {
            search: Some("192.168.1.100".to_string()),
            ..Default::default()
        };
        assert!(entry.matches(&query_ip));

        let query_miss = AccessLogQuery {
            search: Some("products".to_string()),
            ..Default::default()
        };
        assert!(!entry.matches(&query_miss));
    }

    #[test]
    fn query_matching_since_id() {
        let entry = sample_entry(5, 200, "/");
        assert!(entry.matches(&AccessLogQuery {
            since_id: Some(4),
            ..Default::default()
        }));
        assert!(!entry.matches(&AccessLogQuery {
            since_id: Some(5),
            ..Default::default()
        }));
    }

    #[test]
    fn query_matching_country() {
        let mut entry = sample_entry(6, 200, "/");
        entry.country = Some("TR".to_string());

        assert!(entry.matches(&AccessLogQuery {
            country: Some("TR".to_string()),
            ..Default::default()
        }));
        assert!(entry.matches(&AccessLogQuery {
            country: Some("tr".to_string()),
            ..Default::default()
        }));
        assert!(!entry.matches(&AccessLogQuery {
            country: Some("US".to_string()),
            ..Default::default()
        }));

        let no_country = sample_entry(7, 200, "/");
        assert!(!no_country.matches(&AccessLogQuery {
            country: Some("TR".to_string()),
            ..Default::default()
        }));
    }

    #[test]
    fn geo_distribution_serialization() {
        let mut counts = std::collections::BTreeMap::new();
        counts.insert("TR".to_string(), 100);
        counts.insert("DE".to_string(), 50);

        let geo = TrafficGeoDistribution {
            total_resolved: 150,
            top_countries: vec![
                CountryTrafficStat {
                    country: "TR".to_string(),
                    count: 100,
                    percentage: 66.67,
                },
                CountryTrafficStat {
                    country: "DE".to_string(),
                    count: 50,
                    percentage: 33.33,
                },
            ],
            country_counts: counts,
        };

        let json = serde_json::to_string(&geo).unwrap();
        let decoded: TrafficGeoDistribution = serde_json::from_str(&json).unwrap();
        assert_eq!(geo, decoded);
    }

    #[test]
    fn replay_models_serde_roundtrip() {
        let req = RequestReplayRequest {
            method: "POST".to_string(),
            url: "https://example.com/api/echo".to_string(),
            headers: vec![HeaderEntry::new("Authorization", "Bearer token123")],
            body: Some(r#"{"hello":"world"}"#.to_string()),
            timeout_ms: Some(5000),
            allow_internal: false,
            insecure_skip_verify: false,
        };
        let req_json = serde_json::to_string(&req).unwrap();
        let req_decoded: RequestReplayRequest = serde_json::from_str(&req_json).unwrap();
        assert_eq!(req, req_decoded);

        let resp = RequestReplayResponse {
            status: 200,
            latency_ms: 45.2,
            headers: vec![HeaderEntry::new("Content-Type", "application/json")],
            body: r#"{"ok":true}"#.to_string(),
            error: None,
        };
        let resp_json = serde_json::to_string(&resp).unwrap();
        let resp_decoded: RequestReplayResponse = serde_json::from_str(&resp_json).unwrap();
        assert_eq!(resp, resp_decoded);
    }

    #[test]
    fn active_connection_models_serde_roundtrip() {
        let conn = ActiveConnectionInfo {
            id: ShortId::new(),
            client_addr: "192.168.1.100:54321".to_string(),
            proxy_id: Some(ShortId::new()),
            proxy_name: "api-gateway".to_string(),
            protocol: ConnectionProtocol::WebSocket,
            upstream_addr: "10.0.0.5:8080".to_string(),
            started_at: OffsetDateTime::UNIX_EPOCH,
            uptime_secs: 120,
            bytes_sent: 10240,
            bytes_received: 2048,
            current_rate_bps: 512,
        };
        let json = serde_json::to_string(&conn).unwrap();
        let decoded: ActiveConnectionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(conn, decoded);
        assert_eq!(conn.protocol.as_str(), "WebSocket");
    }
}
