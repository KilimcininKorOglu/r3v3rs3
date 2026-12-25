use crate::cache::CacheConfig;
use crate::client_ip::ClientIpConfig;
use crate::compression::Compression;
use crate::discovery::DiscoverySource;
use crate::error::Error;
use crate::fixed_response::FixedResponse;
use crate::header_rules::HeaderRules;
use crate::mirror::Mirror;
use crate::policy::{AuthPolicy, ConcurrencyLimit, IpFilter, RateLimit};
use crate::proxy_protocol::ProxyProtocolVersion;
use crate::redirect::RedirectRule;
use crate::rewrite::PathRewrite;
use crate::subject_name::SubjectName;
use crate::upstream::{
    CircuitBreaker, DEFAULT_WEIGHT, HealthCheck, LoadBalancing, RetryPolicy, SrvStatus,
    StickyCookie, UpstreamHealth, UpstreamTimeouts, default_connect_timeout,
    default_max_datagram_size, default_session_idle_timeout, default_weight,
    is_default_connect_timeout, is_default_max_datagram_size, is_default_session_idle_timeout,
    is_default_weight, validate_datagram_size, validate_timeout, validate_weights,
};
use crate::vhost::VirtualHost;
use crate::{id::ShortId, port::UpstreamServer, url_secrets};
use serde_default::DefaultFromSerde;
use serde_derive::{Deserialize, Serialize};
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;
use url::Url;
use utoipa::ToSchema;

#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct Proxy {
    #[serde(default = "default_active", skip_serializing_if = "is_true")]
    pub active: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default)]
    #[schema(example = json!(["c56yqmqcvpmp49n14s2lexxl"]))]
    pub ports: Vec<ShortId>,
    #[serde(flatten, default = "default_kind")]
    #[schema(inline)]
    pub kind: ProxyKind,
}

fn default_active() -> bool {
    true
}

fn default_kind() -> ProxyKind {
    ProxyKind::Http(Box::default())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum ProxyKind {
    Tcp(TcpProxy),
    /// Boxed, because the HTTP policies make this variant much larger than the others.
    Http(Box<HttpProxy>),
    Udp(UdpProxy),
}

impl ProxyKind {
    /// The addresses of the upstream servers of a TCP or UDP proxy; an HTTP proxy has none here.
    pub fn stream_upstreams(&self) -> Vec<&crate::multiaddr::Multiaddr> {
        match self {
            Self::Tcp(tcp) => tcp.upstream_servers.iter().map(|s| &s.addr).collect(),
            Self::Udp(udp) => udp.upstream_servers.iter().map(|s| &s.addr).collect(),
            Self::Http(_) => Vec::new(),
        }
    }

    /// Whether every upstream server fits the port range of `listen`.
    pub fn fits_ports_of(&self, listen: &crate::multiaddr::Multiaddr) -> bool {
        self.stream_upstreams()
            .iter()
            .all(|up| listen.fits_upstream(up))
    }

    /// Returns the client certificate that the proxy sends to the upstream servers.
    pub fn client_cert(&self) -> Option<ShortId> {
        match self {
            Self::Tcp(tcp) => tcp.client_cert,
            Self::Http(http) => http.client_cert,
            Self::Udp(_) => None,
        }
    }

    /// The access lists that an HTTP proxy and its routes use.
    pub fn access_lists(&self) -> Vec<ShortId> {
        let Self::Http(http) = self else {
            return Vec::new();
        };
        let routes = http.routes.iter().filter_map(|route| route.access_list);
        http.access_list.into_iter().chain(routes).collect()
    }

    /// Rejects a zero connect timeout, session idle timeout, fail timeout or check timeout, an
    /// invalid health check path, a server list in which every server has weight 0, an invalid
    /// circuit breaker, invalid retry attempts, an invalid sticky cookie, an invalid path prefix,
    /// an invalid redirect target, an invalid route target and an access list next to the IP
    /// filter or the authentication that it replaces.
    pub fn validate_upstream(&self) -> Result<(), Error> {
        match self {
            Self::Tcp(tcp) => {
                validate_timeout(tcp.connect_timeout)?;
                validate_weights(tcp.upstream_servers.iter().map(|server| server.weight))?;
                tcp.circuit_breaker.validate()?;
                tcp.health_check.validate(false)
            }
            Self::Udp(udp) => {
                validate_timeout(udp.session_idle_timeout)?;
                validate_weights(udp.upstream_servers.iter().map(|server| server.weight))?;
                validate_datagram_size(udp.max_datagram_size)?;
                validate_udp_servers(&udp.upstream_servers)?;
                udp.health_check.validate(false)
            }
            Self::Http(http) => validate_http_upstream(http),
        }
    }
}

/// A UDP port sends to a host and a port, so each upstream server needs both. A server without
/// them is refused when the proxy is saved, because the port could not set up with it.
fn validate_udp_servers(servers: &[UpstreamServer]) -> Result<(), Error> {
    servers.iter().try_for_each(|server| {
        let host = match (server.addr.ip_addr(), server.addr.host()) {
            (Ok(_), _) => true,
            (_, Ok(name)) => rustls_pki_types::ServerName::try_from(name).is_ok(),
            _ => false,
        };
        if host && server.addr.port_range().is_ok() {
            return Ok(());
        }
        Err(Error::InvalidServerAddress {
            addr: server.addr.clone(),
        })
    })
}

fn validate_http_features(http: &HttpProxy) -> Result<(), Error> {
    http.maintenance.validate()?;
    http.compression.validate()?;
    http.cache.validate()?;
    http.stream_priority.validate()?;
    validate_canonical_domain(http)?;
    http.headers.validate()
}

/// The upstream part of an HTTP proxy: its own settings and the settings of every route.
fn validate_http_upstream(http: &HttpProxy) -> Result<(), Error> {
    http.auth.validate()?;
    validate_access_lists(http)?;
    http.health_check.validate(true)?;
    http.circuit_breaker.validate()?;
    http.sticky.validate()?;
    http.redirects.iter().try_for_each(RedirectRule::validate)?;
    validate_http_features(http)?;
    http.error_pages
        .iter()
        .try_for_each(CustomErrorPage::validate)?;
    http.routes.iter().try_for_each(validate_route)?;
    validate_route_overrides(http)
}

/// Whether the byte may stand in a route path: the path characters of RFC 3986 section 3.3
/// without `;`, which ends the `Path` attribute of a cookie.
pub fn is_route_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"/-._~%!$&'()*+,=:@".contains(&byte)
}

/// The route path goes into the `Path` attribute of the cookies and into `Location` headers.
fn validate_route_path(path: &str) -> Result<(), Error> {
    if path.bytes().all(is_route_path_byte) {
        return Ok(());
    }
    Err(Error::InvalidRoutePath {
        path: path.to_string(),
    })
}

/// The path, the target, the weights, the mirrors and the rewrite of one route.
fn validate_route(route: &Route) -> Result<(), Error> {
    validate_route_path(&route.path)?;
    if let Some(ref auth) = route.auth {
        auth.validate()?;
    }
    validate_route_target(route)?;
    validate_weights(route.servers.iter().map(|server| server.weight))?;
    route.mirror.iter().try_for_each(Mirror::validate)?;
    route.headers.iter().try_for_each(HeaderRules::validate)?;
    route.rewrite.validate()
}

/// The retry policy and the timeouts of the proxy, plus the override of each route.
fn validate_route_overrides(http: &HttpProxy) -> Result<(), Error> {
    http.routes
        .iter()
        .filter_map(|route| route.retry.as_ref())
        .chain([&http.retry])
        .try_for_each(RetryPolicy::validate)?;
    http.routes
        .iter()
        .filter_map(|route| route.timeouts.as_ref())
        .chain([&http.timeouts])
        .try_for_each(UpstreamTimeouts::validate)?;
    http.routes
        .iter()
        .filter_map(|route| route.sticky.as_ref())
        .chain([&http.sticky])
        .try_for_each(StickyCookie::validate)?;
    http.routes
        .iter()
        .filter_map(|route| route.concurrency_limit.as_ref())
        .chain([&http.concurrency_limit])
        .try_for_each(ConcurrencyLimit::validate)
}

/// Rejects an access list next to the IP filter or the authentication of the same proxy or route.
fn validate_access_lists(http: &HttpProxy) -> Result<(), Error> {
    let proxy_conflict = !http.ip_filter.is_empty() || !http.auth.is_none();
    let route_conflict = http.routes.iter().any(|route| {
        route.access_list.is_some() && (route.ip_filter.is_some() || route.auth.is_some())
    });
    if (http.access_list.is_some() && proxy_conflict) || route_conflict {
        return Err(Error::AccessListConflict);
    }
    Ok(())
}

/// Rejects a main domain that is not a DNS name or that is not, ignoring case, the name of one of
/// the virtual hosts of the proxy: the redirect would leave the proxy or loop.
fn validate_canonical_domain(http: &HttpProxy) -> Result<(), Error> {
    let Some(domain) = &http.canonical_domain else {
        return Ok(());
    };
    let listed = match domain {
        SubjectName::DnsName(name) => http.vhosts.iter().any(|vhost| is_dns_vhost(vhost, name)),
        _ => false,
    };
    if listed {
        return Ok(());
    }
    Err(Error::InvalidCanonicalDomain {
        domain: domain.to_string(),
    })
}

/// Whether the virtual host is the DNS name `name`, ignoring case.
fn is_dns_vhost(vhost: &VirtualHost, name: &str) -> bool {
    matches!(
        vhost,
        VirtualHost::SubjectName(SubjectName::DnsName(host)) if host.eq_ignore_ascii_case(name)
    )
}

/// Rejects a route with both servers and a fixed response, and an invalid fixed response. A route
/// without servers stays valid, so a discovered backend without endpoints keeps its route.
fn validate_route_target(route: &Route) -> Result<(), Error> {
    match &route.response {
        Some(_) if !route.servers.is_empty() => Err(Error::RouteResponseConflict),
        Some(response) => response.validate(),
        None => Ok(()),
    }
}

#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct TcpProxy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_servers: Vec<UpstreamServer>,
    /// Client certificate that r3v3rs3 sends to the TLS upstream servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub client_cert: Option<ShortId>,
    /// Time limit for the DNS lookup, the TCP connection and the TLS handshake of an upstream
    /// connection.
    #[serde(
        default = "default_connect_timeout",
        with = "crate::duration",
        skip_serializing_if = "is_default_connect_timeout"
    )]
    #[schema(value_type = String, example = "10s")]
    #[schemars(with = "String")]
    pub connect_timeout: Duration,
    #[serde(default, skip_serializing_if = "LoadBalancing::is_default")]
    pub load_balancing: LoadBalancing,
    #[serde(default, skip_serializing_if = "HealthCheck::is_default")]
    pub health_check: HealthCheck,
    #[serde(default, skip_serializing_if = "CircuitBreaker::is_default")]
    pub circuit_breaker: CircuitBreaker,
    /// Sends the client address in a PROXY protocol header before the data of each upstream
    /// connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_protocol: Option<ProxyProtocolVersion>,
}

#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct UdpProxy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_servers: Vec<UpstreamServer>,
    /// A client session closes when no packet passes in either direction for this time.
    #[serde(
        default = "default_session_idle_timeout",
        with = "crate::duration",
        skip_serializing_if = "is_default_session_idle_timeout"
    )]
    #[schema(value_type = String, example = "60s")]
    #[schemars(with = "String")]
    pub session_idle_timeout: Duration,
    /// Maximum UDP datagram payload size in bytes.
    #[serde(
        default = "default_max_datagram_size",
        skip_serializing_if = "is_default_max_datagram_size"
    )]
    pub max_datagram_size: usize,
    #[serde(default, skip_serializing_if = "LoadBalancing::is_default")]
    pub load_balancing: LoadBalancing,
    #[serde(default, skip_serializing_if = "HealthCheck::is_default")]
    pub health_check: HealthCheck,
}

#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct HttpProxy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = [String], example = json!(["example.com"]))]
    pub vhosts: Vec<VirtualHost>,
    pub routes: Vec<Route>,
    #[serde(default = "upgrade_insecure_default", skip_serializing_if = "is_true")]
    pub upgrade_insecure: bool,
    #[serde(default, skip_serializing_if = "ClientIpConfig::is_default")]
    pub client_ip: ClientIpConfig,
    /// Default client IP filter for every route of this proxy.
    #[serde(default, skip_serializing_if = "IpFilter::is_empty")]
    pub ip_filter: IpFilter,
    /// Default request rate limit of each client for every route of this proxy.
    #[serde(default, skip_serializing_if = "RateLimit::is_disabled")]
    pub rate_limit: RateLimit,
    /// Default concurrent in-flight request limit for every route of this proxy.
    #[serde(default, skip_serializing_if = "ConcurrencyLimit::is_disabled")]
    pub concurrency_limit: ConcurrencyLimit,
    /// Default authentication for every route of this proxy.
    #[serde(default, skip_serializing_if = "AuthPolicy::is_none")]
    pub auth: AuthPolicy,
    /// The access list whose IP filter and authentication replace `ip_filter` and `auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub access_list: Option<ShortId>,
    /// Default header rules for every route of this proxy.
    #[serde(default, skip_serializing_if = "HeaderRules::is_empty")]
    pub headers: HeaderRules,
    /// Response compression for every route of this proxy.
    #[serde(default, skip_serializing_if = "Compression::is_disabled")]
    pub compression: Compression,
    /// In-memory response cache shared by every route of this proxy.
    #[serde(default, skip_serializing_if = "CacheConfig::is_disabled")]
    pub cache: CacheConfig,
    /// Sends HTTP/2 with prior knowledge (h2c) to the plain HTTP upstream servers of this proxy.
    #[serde(default, skip_serializing_if = "is_false")]
    pub h2c: bool,
    /// Client certificate that r3v3rs3 sends to the HTTPS upstream servers and the forward auth
    /// service of this proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub client_cert: Option<ShortId>,
    /// Default upstream timeouts for every route of this proxy.
    #[serde(default, skip_serializing_if = "UpstreamTimeouts::is_default")]
    pub timeouts: UpstreamTimeouts,
    /// Selects the upstream server of each request in every route of this proxy.
    #[serde(default, skip_serializing_if = "LoadBalancing::is_default")]
    pub load_balancing: LoadBalancing,
    /// Health check of the upstream servers in every route of this proxy.
    #[serde(default, skip_serializing_if = "HealthCheck::is_default")]
    pub health_check: HealthCheck,
    /// Circuit breaker of the upstream servers in every route of this proxy.
    #[serde(default, skip_serializing_if = "CircuitBreaker::is_default")]
    pub circuit_breaker: CircuitBreaker,
    /// Default retry policy for every route of this proxy.
    #[serde(default, skip_serializing_if = "RetryPolicy::is_default")]
    pub retry: RetryPolicy,
    /// Sticky sessions for every route of this proxy.
    #[serde(default, skip_serializing_if = "StickyCookie::is_default")]
    pub sticky: StickyCookie,
    /// The largest request body in bytes for every route of this proxy. `0` has no limit.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_body_size: u64,
    /// Redirects that answer the matching requests before authentication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirects: Vec<RedirectRule>,
    /// The main domain of the proxy: one of its virtual host names. A request for another
    /// virtual host of the proxy gets `301` to the same path and query on this domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "example.com")]
    pub canonical_domain: Option<SubjectName>,
    /// Maintenance mode returns an immediate maintenance response (default 503) without
    /// forwarding to upstreams, preserving all upstream configuration.
    #[serde(default, skip_serializing_if = "MaintenanceConfig::is_disabled")]
    pub maintenance: MaintenanceConfig,
    /// Optional centralized error page theme applied to this proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_page_theme: Option<crate::id::ShortId>,
    /// Custom error pages for HTTP status codes (e.g. 404, 502) replacing default error responses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_pages: Vec<CustomErrorPage>,
    /// When true, hides the software branding footer link on default error pages.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_branding: bool,
    /// When true, blocks automated AI crawlers, scrapers and aggressive bots.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bot_blocker: bool,
    /// When true, translates gRPC-Web browser client requests and trailers for upstream gRPC servers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub grpc_web: bool,
    /// When true, sends the `Host` that the client asked for to the upstream servers instead of
    /// the address of the server. Applications that compare `Origin` with `Host` need it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub preserve_host: bool,
    /// HTTP/2 and HTTP/3 adaptive stream prioritization and RFC 9218 priority header handling.
    #[serde(
        default,
        skip_serializing_if = "crate::priority::StreamPriorityConfig::is_disabled"
    )]
    pub stream_priority: crate::priority::StreamPriorityConfig,
}

impl HttpProxy {
    /// Constructs a new HTTP proxy with default OWASP anti-framing rules.
    pub fn with_default_frame_protection() -> Self {
        Self {
            headers: HeaderRules::default_frame_protection(),
            ..Default::default()
        }
    }

    pub fn validate_upstream(&self) -> Result<(), Error> {
        validate_http_upstream(self)
    }

    /// Rejects a main domain that is not the DNS name of one of the virtual hosts. Discovered
    /// proxies skip `validate_upstream`, so the router checks it again.
    pub fn validate_canonical_domain(&self) -> Result<(), Error> {
        validate_canonical_domain(self)
    }
}

/// The default status code of a maintenance response (503 Service Unavailable).
pub const DEFAULT_MAINTENANCE_STATUS: u16 = 503;

pub fn default_maintenance_status() -> u16 {
    DEFAULT_MAINTENANCE_STATUS
}

pub fn is_default_maintenance_status(status: &u16) -> bool {
    *status == DEFAULT_MAINTENANCE_STATUS
}

/// Maintenance mode configuration for an HTTP proxy.
#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct MaintenanceConfig {
    /// When true, the proxy returns an immediate maintenance response instead of routing to upstreams.
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    /// HTTP status code returned in maintenance mode (default 503).
    #[serde(
        default = "default_maintenance_status",
        skip_serializing_if = "is_default_maintenance_status"
    )]
    pub status: u16,
    /// Custom body text or HTML. If empty, the default maintenance page is returned.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// Optional Retry-After header in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u32>,
    /// When true, the answer is the page of `status` from the error page theme of the proxy, and
    /// `body` is not used. A stopped platform app answers this way.
    #[serde(default, skip_serializing_if = "is_false")]
    pub error_page: bool,
}

impl MaintenanceConfig {
    pub fn is_disabled(&self) -> bool {
        !self.enabled
            && self.status == DEFAULT_MAINTENANCE_STATUS
            && self.body.is_empty()
            && self.retry_after.is_none()
            && !self.error_page
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.status < 100 || self.status > 599 {
            return Err(Error::InvalidMaintenanceStatus {
                status: self.status,
            });
        }
        if self.body.len() > 65536 {
            return Err(Error::FixedBodyTooLarge { max: 65536 });
        }
        Ok(())
    }
}

/// Custom error page configuration for an HTTP proxy.
#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct CustomErrorPage {
    /// HTTP status code (400 to 599).
    pub status: u16,
    /// Custom HTML or plain text body for this status code.
    pub body: String,
}

impl CustomErrorPage {
    pub fn validate(&self) -> Result<(), Error> {
        if !(400..=599).contains(&self.status) {
            return Err(Error::InvalidErrorPageStatus {
                status: self.status,
            });
        }
        if self.body.len() > 65536 {
            return Err(Error::ErrorPageBodyTooLarge { max: 65536 });
        }
        Ok(())
    }
}

impl HttpProxy {
    /// The DNS SRV names of the servers of every route, sorted and without duplicates.
    pub fn srv_names(&self) -> Vec<String> {
        let names = self
            .routes
            .iter()
            .flat_map(|route| &route.servers)
            .filter_map(|server| server.url.srv_name())
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>();
        names.into_iter().collect()
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn upgrade_insecure_default() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProxyState {
    Active,
    Inactive,
    Maintenance,
    #[default]
    Unknown,
}

#[derive(
    Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct ProxyStatus {
    pub state: ProxyState,
    /// The health of the upstream servers. An HTTP proxy lists the servers of each route in route
    /// order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstreams: Vec<UpstreamHealth>,
    /// The DNS SRV lookups of the `http+srv` and `https+srv` servers of an HTTP proxy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub srv: Vec<SrvStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct ProxyEntry {
    pub id: ShortId,
    #[schema(inline)]
    #[serde(flatten)]
    pub proxy: Proxy,
    /// The service discovery provider that created the proxy. A proxy without a source was added
    /// manually. A discovered proxy is not saved and is read-only, except the proxy of a platform
    /// app, whose settings that do not come from the app can be changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DiscoverySource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ProxyStatus>,
}

impl ProxyEntry {
    pub fn is_discovered(&self) -> bool {
        self.source.is_some()
    }

    /// Whether an update can change the proxy: a manual proxy, or the proxy of a platform app that
    /// is not a preview.
    pub fn is_editable(&self) -> bool {
        self.source
            .as_ref()
            .is_none_or(|source| source.editable_app().is_some())
    }
}

impl From<(ShortId, Proxy)> for ProxyEntry {
    fn from((id, proxy): (ShortId, Proxy)) -> Self {
        Self {
            id,
            proxy,
            source: None,
            status: None,
        }
    }
}

impl From<ProxyEntry> for (ShortId, Proxy) {
    fn from(entry: ProxyEntry) -> Self {
        (entry.id, entry.proxy)
    }
}

#[derive(
    Debug,
    DefaultFromSerde,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct Route {
    #[schema(example = "/")]
    #[serde(default = "default_route_path")]
    pub path: String,
    #[serde(default)]
    pub servers: Vec<Server>,
    /// Replaces the proxy client IP filter for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_filter: Option<IpFilter>,
    /// Replaces the proxy rate limit for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
    /// Replaces the proxy concurrency limit for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_limit: Option<ConcurrencyLimit>,
    /// Replaces the proxy authentication for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthPolicy>,
    /// The access list whose IP filter and authentication replace those of the proxy for this
    /// route. A route with an access list has no `ip_filter` and no `auth`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub access_list: Option<ShortId>,
    /// Replaces the proxy header rules for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<HeaderRules>,
    /// Replaces the proxy upstream timeouts for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<UpstreamTimeouts>,
    /// Replaces the proxy retry policy for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    /// Replaces the proxy sticky sessions for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky: Option<StickyCookie>,
    /// Replaces the proxy request body limit for this route. `0` has no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body_size: Option<u64>,
    /// Change the request path before the request goes to an upstream server.
    #[serde(default, skip_serializing_if = "PathRewrite::is_default")]
    pub rewrite: PathRewrite,
    /// Sends a copy of the requests of this route to other servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<Mirror>,
    /// Requires a verified TLS client certificate for requests matching this route.
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_client_cert: bool,
    /// Answers every request of this route with a redirect or a status, instead of sending it to
    /// `servers`. A route with a fixed response has no servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<FixedResponse>,
    /// Overrides the proxy bot blocker setting for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_blocker: Option<bool>,
    /// Overrides the proxy gRPC-Web setting for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_web: Option<bool>,
    /// Overrides the proxy stream priority setting for this route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_priority: Option<crate::priority::StreamPriorityConfig>,
}

fn default_route_path() -> String {
    "/".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct Server {
    #[schema(value_type = String, example = "https://example.com/api")]
    pub url: ServerUrl,
    /// Share of the traffic compared with the other servers. `0` sends no new traffic to the
    /// server.
    #[serde(default = "default_weight", skip_serializing_if = "is_default_weight")]
    #[schema(example = 1)]
    pub weight: u16,
    /// Optional geographical region or preset (e.g. "eu", "na", "tr", "apac") for geo-steering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Optional ISO 3166-1 alpha-2 country codes assigned to this server for geo-steering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub countries: Vec<String>,
    /// The SRV priority of a server that an `http+srv` or `https+srv` URL resolved to; `0` for
    /// every other server. Only the lowest value with a healthy server gets traffic (RFC 2782).
    /// The proxy sets it at run time, so it is never read from or written to the configuration.
    #[serde(skip)]
    #[schema(ignore)]
    #[schemars(skip)]
    pub srv_priority: u16,
}

impl Server {
    pub fn new(url: ServerUrl) -> Self {
        Self {
            url,
            weight: DEFAULT_WEIGHT,
            region: None,
            countries: Vec::new(),
            srv_priority: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, ToSchema, schemars::JsonSchema)]
#[schema(value_type = String)]
#[schemars(with = "String")]
pub struct ServerUrl(pub Url);

impl serde::Serialize for ServerUrl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The URL schemes whose host is a DNS SRV name. The scheme before `+srv` is the scheme of the
/// resolved targets.
const SRV_SCHEMES: [&str; 2] = ["http+srv", "https+srv"];

impl ServerUrl {
    pub fn hostname(&self) -> Option<&str> {
        self.0.host_str()
    }

    pub fn authority(&self) -> Option<String> {
        Some(format!(
            "{}:{}",
            self.hostname()?,
            self.0.port_or_known_default().unwrap_or_default()
        ))
    }

    /// The DNS SRV name of an `http+srv` or `https+srv` URL. `None` for another scheme.
    pub fn srv_name(&self) -> Option<&str> {
        SRV_SCHEMES
            .contains(&self.0.scheme())
            .then(|| self.0.host_str())
            .flatten()
    }

    /// The URL of one target of the SRV name: the scheme before `+srv`, the target `host:port`,
    /// and the path and query of this URL.
    pub fn with_srv_target(&self, host: &str, port: u16) -> Option<ServerUrl> {
        let scheme = self.0.scheme().strip_suffix("+srv")?;
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let query = self.0.query().map(|q| format!("?{q}")).unwrap_or_default();
        let url = format!("{scheme}://{host}:{port}{}{query}", self.0.path());
        Url::parse(&url).ok().map(ServerUrl)
    }

    /// An SRV URL has a name and no port, because the SRV records give the ports.
    fn is_valid_srv(&self) -> bool {
        self.0.host_str().is_some_and(|host| !host.is_empty()) && self.0.port().is_none()
    }
}

impl<'de> serde::Deserialize<'de> for ServerUrl {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let url = String::deserialize(deserializer)?;
        ServerUrl::from_str(&url).map_err(serde::de::Error::custom)
    }
}

impl From<ServerUrl> for Url {
    fn from(url: ServerUrl) -> Self {
        url.0
    }
}

impl FromStr for ServerUrl {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Url::from_str(s)
            .ok()
            .map(ServerUrl)
            .filter(|url| match url.0.scheme().strip_suffix("+srv") {
                Some(_) => url.srv_name().is_some() && url.is_valid_srv(),
                None => url.authority().is_some(),
            })
            .ok_or_else(|| Error::InvalidServerUrl {
                url: url_secrets::refused(s),
            })
    }
}

impl TryFrom<Url> for ServerUrl {
    type Error = url::ParseError;

    fn try_from(url: Url) -> Result<Self, Self::Error> {
        Ok(ServerUrl(url))
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&url_secrets::shown(self.0.as_str()))
    }
}

/// A request to test route matching and rewriting against unsaved proxy rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct ProxyDryRunRequest {
    pub proxy: HttpProxy,
    #[schema(example = "https://example.com/api/users")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "GET")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "192.0.2.10")]
    pub client_ip: Option<IpAddr>,
}

/// The result of simulating a request against proxy rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct ProxyDryRunResult {
    pub matched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_status: Option<u16>,
    #[serde(default)]
    pub disallowed_by_ip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_required: Option<String>,
    pub explanation: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Maintenance mode answers with any HTTP status code (RFC 9110 section 15: 100 to 599). A
    /// status outside that range must be refused with a message that names this range, not the
    /// short list of statuses that a fixed response allows.
    #[test]
    fn a_maintenance_status_outside_the_http_range_names_that_range() {
        for status in [99, 600] {
            let config = MaintenanceConfig {
                status,
                ..Default::default()
            };
            let Err(err) = config.validate() else {
                panic!("status {status} was accepted");
            };
            let message = crate::i18n::Locale::En.error_message(&err);
            assert!(
                message.contains("100") && message.contains("599"),
                "{message}"
            );
            assert!(message.ends_with(&status.to_string()), "{message}");
        }
        for status in [100, 418, 599] {
            let config = MaintenanceConfig {
                status,
                ..Default::default()
            };
            assert!(config.validate().is_ok(), "status {status} was refused");
        }
    }

    fn proxy_with_route_path(path: &str) -> ProxyKind {
        let route = Route {
            path: path.into(),
            ..Default::default()
        };
        ProxyKind::Http(Box::new(HttpProxy {
            routes: vec![route],
            ..Default::default()
        }))
    }

    /// The attack: an account that may edit a proxy saves the route path
    /// `/a;Domain=example.com`, and the session cookie of that route goes to the parent domain.
    /// Source: RFC 6265 section 4.1.1, a `;` ends a cookie attribute, and RFC 3986 section 3.3
    /// for the characters of a path.
    #[test]
    fn a_route_path_with_a_cookie_or_header_delimiter_is_refused() {
        for path in [
            "/a;Domain=example.com",
            "/a b",
            "/a\r\nSet-Cookie: x=1",
            "/a?x=1",
            "/a#x",
            "/a\"b",
            "/a<b",
            "/\u{e7}ay",
        ] {
            let result = proxy_with_route_path(path).validate_upstream();
            let refused = matches!(&result, Err(Error::InvalidRoutePath { path: p }) if p == path);
            assert!(refused, "{path:?}: {result:?}");
        }
        for path in ["/", "", "/api/v1", "/a%20b", "/@user/~x:1,2=(3)", "api"] {
            let result = proxy_with_route_path(path).validate_upstream();
            assert!(result.is_ok(), "{path:?}: {result:?}");
        }
    }

    #[test]
    fn a_server_url_accepts_the_srv_schemes_without_a_port() {
        let url = ServerUrl::from_str("http+srv://_http._tcp.api.example.com/api").unwrap();
        assert_eq!(url.srv_name(), Some("_http._tcp.api.example.com"));
        let secure = ServerUrl::from_str("https+srv://_https._tcp.api.example.com/").unwrap();
        assert_eq!(secure.srv_name(), Some("_https._tcp.api.example.com"));
        assert_eq!(
            ServerUrl::from_str("http://api.example.com/")
                .unwrap()
                .srv_name(),
            None
        );

        for invalid in [
            "dns+srv://_http._tcp.api.example.com/",
            "http+srv://_http._tcp.api.example.com:8080/",
            "http+srv:///api",
        ] {
            assert!(
                matches!(
                    ServerUrl::from_str(invalid),
                    Err(Error::InvalidServerUrl { .. })
                ),
                "{invalid} was accepted"
            );
        }
    }

    #[test]
    fn an_srv_url_builds_the_url_of_each_target() {
        let url = ServerUrl::from_str("https+srv://_https._tcp.api.example.com/api?v=1").unwrap();
        let target = url.with_srv_target("10.0.0.1", 8443).unwrap();
        assert_eq!(target.to_string(), "https://10.0.0.1:8443/api?v=1");
        let ipv6 = url.with_srv_target("::1", 8443).unwrap();
        assert_eq!(ipv6.to_string(), "https://[::1]:8443/api?v=1");
        let named = url.with_srv_target("api-1.internal", 8443).unwrap();
        assert_eq!(named.authority(), Some("api-1.internal:8443".into()));
        assert!(
            ServerUrl::from_str("http://a/")
                .unwrap()
                .with_srv_target("b", 80)
                .is_none()
        );
    }

    #[test]
    fn srv_names_are_sorted_and_unique() {
        let route = |url: &str| Route {
            servers: vec![Server::new(url.parse().unwrap())],
            ..Default::default()
        };
        let http = HttpProxy {
            routes: vec![
                route("http+srv://_b._tcp.example.com/"),
                route("http://static.example.com/"),
                route("http+srv://_a._tcp.example.com/"),
                route("http+srv://_b._tcp.example.com/other"),
            ],
            ..Default::default()
        };
        assert_eq!(
            http.srv_names(),
            ["_a._tcp.example.com", "_b._tcp.example.com"]
        );
    }

    #[test]
    fn custom_error_page_validation() {
        let valid = CustomErrorPage {
            status: 404,
            body: "<h1>Not Found</h1>".into(),
        };
        assert!(valid.validate().is_ok());

        let invalid_status = CustomErrorPage {
            status: 200,
            body: "ok".into(),
        };
        assert!(invalid_status.validate().is_err());

        let too_large = CustomErrorPage {
            status: 502,
            body: "a".repeat(70000),
        };
        assert!(too_large.validate().is_err());
    }

    #[test]
    fn proxy_validation_checks_headers_and_cache() {
        use crate::header_rules::HeaderRule;

        let http = HttpProxy {
            cache: CacheConfig {
                enabled: true,
                max_size: 100,
                max_entry_size: 200,
                ..Default::default()
            },
            ..Default::default()
        };
        let proxy = ProxyKind::Http(Box::new(http));
        assert!(matches!(
            proxy.validate_upstream(),
            Err(Error::InvalidCacheSize)
        ));

        let http = HttpProxy {
            headers: HeaderRules {
                request: vec![HeaderRule::Set {
                    name: "Host".into(),
                    value: "evil.com".into(),
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let proxy = ProxyKind::Http(Box::new(http));
        assert!(matches!(
            proxy.validate_upstream(),
            Err(Error::ProtectedHeader { .. })
        ));

        let http = HttpProxy {
            routes: vec![Route {
                headers: Some(HeaderRules {
                    response: vec![HeaderRule::Set {
                        name: "Transfer-Encoding".into(),
                        value: "chunked".into(),
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let proxy = ProxyKind::Http(Box::new(http));
        assert!(matches!(
            proxy.validate_upstream(),
            Err(Error::ProtectedHeader { .. })
        ));
    }
}
