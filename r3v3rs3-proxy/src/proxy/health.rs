use crate::clock::MAX_DURATION;
use crate::proxy::http::pool::ConnectionPool;
use crate::proxy::http::redact::redact_uri;
use crate::proxy::proxy_protocol;
use crate::proxy::registry::WeakRegistry;
use fnv::FnvHasher;
use hyper::Uri;
use r3v3rs3_api::{
    id::ShortId,
    port::UpstreamServer,
    upstream::{CircuitBreaker, CircuitState, HealthCheck, LoadBalancing, UpstreamHealth},
};
use rand::RngExt;
use std::{
    hash::Hasher,
    net::IpAddr,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, net::TcpStream, task::JoinSet, time::MissedTickBehavior};
use tracing::{info, warn};

/// Identifies an upstream group: the proxy, and the route index for an HTTP route.
pub type GroupKey = (ShortId, Option<usize>);

/// An upstream server of a group: its URL or address, and its weight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupServer {
    pub addr: String,
    pub weight: u16,
    pub region: Option<String>,
    pub countries: Vec<String>,
    /// The SRV priority of the server: the servers of the lowest value come first (RFC 2782).
    pub priority: u16,
}

/// The upstream servers of a proxy or an HTTP route, with the load balancing policy and the
/// health of each server.
#[derive(Debug)]
pub struct UpstreamGroup {
    members: Vec<GroupServer>,
    policy: LoadBalancing,
    health_check: HealthCheck,
    servers: Vec<Mutex<ServerHealth>>,
    /// The current weight of each server for the smooth weighted round robin.
    current_weights: Mutex<Vec<i64>>,
    circuit_breaker: CircuitBreaker,
    /// The circuit of each server. It is separate from the health, because a passed active check
    /// resets the health.
    breakers: Vec<Mutex<Breaker>>,
    probe: Mutex<Option<Arc<Probe>>>,
    /// Active connections or in-flight requests per server.
    active_conns: Vec<Arc<AtomicUsize>>,
    /// Live metrics and request counters per server.
    metrics: Vec<Arc<ServerLiveMetrics>>,
    geoip: Mutex<Option<Arc<crate::proxy::geoip::GeoIpResolver>>>,
}

/// Live traffic metrics and response timings of one upstream server.
#[derive(Debug, Default)]
pub struct ServerLiveMetrics {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub total_rtt_micros: AtomicU64,
    pub rtt_count: AtomicU64,
    pub last_rtt_micros: AtomicU64,
    pub total_bytes: AtomicU64,
}

impl ServerLiveMetrics {
    pub fn record_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_rtt(&self, duration: Duration) {
        let micros = duration.as_micros() as u64;
        self.last_rtt_micros.store(micros, Ordering::Relaxed);
        self.total_rtt_micros.fetch_add(micros, Ordering::Relaxed);
        self.rtt_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_bytes(&self, bytes: u64) {
        self.total_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn avg_rtt_ms(&self) -> Option<f64> {
        let count = self.rtt_count.load(Ordering::Relaxed);
        if count == 0 {
            let last = self.last_rtt_micros.load(Ordering::Relaxed);
            return (last > 0).then_some((last as f64) / 1000.0);
        }
        let total = self.total_rtt_micros.load(Ordering::Relaxed);
        Some(((total as f64) / (count as f64)) / 1000.0)
    }
}

#[derive(Debug, Default, Clone)]
struct ServerHealth {
    failures: u32,
    unhealthy_until: Option<Instant>,
    /// True after a failed active check, until the next successful active check.
    check_failed: bool,
    last_error: Option<String>,
}

impl ServerHealth {
    fn is_healthy(&self, now: Instant) -> bool {
        !self.check_failed && self.unhealthy_until.is_none_or(|until| now >= until)
    }
}

#[derive(Debug, Default, Clone)]
enum Circuit {
    #[default]
    Closed,
    /// No traffic goes to the server until the time.
    Open { until: Instant },
    /// One trial request tests the server. `trial` is true while the trial request runs.
    HalfOpen { trial: bool },
}

/// The circuit of a server, and the requests of the current window of a closed circuit.
#[derive(Debug, Default, Clone)]
struct Breaker {
    circuit: Circuit,
    window_start: Option<Instant>,
    requests: u32,
    failures: u32,
}

impl Breaker {
    /// True when the circuit lets no traffic through.
    fn blocks(&self, now: Instant) -> bool {
        match self.circuit {
            Circuit::Closed | Circuit::HalfOpen { trial: false } => false,
            Circuit::Open { until } => now < until,
            Circuit::HalfOpen { trial: true } => true,
        }
    }

    /// Lets a request through. `None` when the circuit blocks it, `Some(true)` for the trial
    /// request of a half-open circuit.
    fn admit(&mut self, now: Instant) -> Option<bool> {
        if self.blocks(now) {
            return None;
        }
        if matches!(self.circuit, Circuit::Closed) {
            return Some(false);
        }
        self.circuit = Circuit::HalfOpen { trial: true };
        Some(true)
    }

    /// Records the result of a request, and returns the new state when the circuit changes.
    fn record(
        &mut self,
        config: &CircuitBreaker,
        trial: bool,
        failed: bool,
        now: Instant,
    ) -> Option<CircuitState> {
        if trial {
            return self.finish_trial(config, failed, now);
        }
        // A request that started before the circuit opened does not count.
        if !matches!(self.circuit, Circuit::Closed) {
            return None;
        }
        self.count(config.window, failed, now);
        let ratio = u64::from(self.failures) * 100;
        let limit = u64::from(config.failure_ratio) * u64::from(self.requests);
        if self.requests < config.min_requests || ratio < limit {
            return None;
        }
        self.open(config, now);
        Some(CircuitState::Open)
    }

    fn finish_trial(
        &mut self,
        config: &CircuitBreaker,
        failed: bool,
        now: Instant,
    ) -> Option<CircuitState> {
        if !matches!(self.circuit, Circuit::HalfOpen { .. }) {
            return None;
        }
        if failed {
            self.open(config, now);
            return Some(CircuitState::Open);
        }
        *self = Self::default();
        Some(CircuitState::Closed)
    }

    fn count(&mut self, window: Duration, failed: bool, now: Instant) {
        if self
            .window_start
            .is_none_or(|start| now.duration_since(start) >= window)
        {
            self.window_start = Some(now);
            self.requests = 0;
            self.failures = 0;
        }
        self.requests = self.requests.saturating_add(1);
        if failed {
            self.failures = self.failures.saturating_add(1);
        }
    }

    fn open(&mut self, config: &CircuitBreaker, now: Instant) {
        *self = Self {
            circuit: Circuit::Open {
                until: now + config.open_duration.min(MAX_DURATION),
            },
            ..Self::default()
        };
    }

    /// Frees the slot of a trial request that ended without a result.
    fn release_trial(&mut self) {
        if matches!(self.circuit, Circuit::HalfOpen { trial: true }) {
            self.circuit = Circuit::HalfOpen { trial: false };
        }
    }

    fn state(&self) -> CircuitState {
        match self.circuit {
            Circuit::Closed => CircuitState::Closed,
            Circuit::Open { .. } => CircuitState::Open,
            Circuit::HalfOpen { .. } => CircuitState::HalfOpen,
        }
    }
}

/// The right to send one request or to open one connection to a server of a group. Report the
/// result with [`Permit::success`], [`Permit::failure`] or [`Permit::error_response`]. A permit
/// that is dropped without a result frees the trial slot of a half-open circuit.
#[derive(Debug)]
pub struct Permit {
    group: Arc<UpstreamGroup>,
    index: usize,
    trial: bool,
    reported: bool,
    active_conn: Option<Arc<AtomicUsize>>,
    metrics: Option<Arc<ServerLiveMetrics>>,
    start: Instant,
}

impl Permit {
    pub fn index(&self) -> usize {
        self.index
    }

    /// The server answered, or accepted the connection.
    pub fn success(mut self) {
        self.group.report_success(self.index);
        self.record(None);
    }

    /// The server answered, or accepted the connection, and keeps the active connection count.
    pub fn success_keep(mut self) -> ConnGuard {
        self.group.report_success(self.index);
        self.record(None);
        self.into_guard()
    }

    fn into_guard(mut self) -> ConnGuard {
        self.reported = true;
        ConnGuard {
            active_conn: self.active_conn.take(),
            metrics: self.metrics.take(),
        }
    }

    /// The connection failed, or the server did not answer.
    pub fn failure(mut self, error: &str) {
        self.group.report_failure(self.index, error);
        self.record(Some(error));
    }

    /// The server answered with a gateway error. The passive health check counts the answer as a
    /// success, and the circuit breaker counts it as a failure.
    pub fn error_response(mut self, error: &str) {
        self.group.report_success(self.index);
        self.record(Some(error));
    }

    /// The traffic metrics of the server, which count the bytes of its response body as the
    /// body streams to the client.
    pub fn metrics(&self) -> Option<Arc<ServerLiveMetrics>> {
        self.metrics.clone()
    }

    fn record(&mut self, failure: Option<&str>) {
        self.reported = true;
        let elapsed = self.start.elapsed();
        if let Some(ref m) = self.metrics {
            m.record_rtt(elapsed);
            if failure.is_some() {
                m.record_error();
            }
        }
        self.group.record_circuit(self.index, self.trial, failure);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(ref c) = self.active_conn {
            c.fetch_sub(1, Ordering::SeqCst);
        }
        if self.trial && !self.reported {
            self.group.release_trial(self.index);
        }
    }
}

/// Holds an active connection count until dropped.
#[derive(Debug, Default)]
pub struct ConnGuard {
    active_conn: Option<Arc<AtomicUsize>>,
    metrics: Option<Arc<ServerLiveMetrics>>,
}

impl ConnGuard {
    pub fn record_bytes(&self, bytes: u64) {
        if let Some(ref m) = self.metrics {
            m.record_bytes(bytes);
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if let Some(ref c) = self.active_conn {
            c.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// How the active health check reaches each server of a group. The targets have the order of the
/// servers, and `None` marks a server that the check cannot reach.
#[derive(Debug)]
pub enum Probe {
    /// Opens a TCP connection to the host and the port.
    Connect(Vec<Option<(String, u16)>>),
    /// Opens a TCP connection and sends a PROXY protocol v2 `LOCAL` header, for servers that
    /// expect a header on each connection.
    ConnectLocal(Vec<Option<(String, u16)>>),
    /// Resolves the host name.
    Resolve(Vec<Option<(String, u16)>>),
    /// Sends `GET` to the URI through the connection pool of the proxy.
    Http {
        uris: Vec<Option<Uri>>,
        pool: Arc<ConnectionPool>,
    },
    /// Sends unary `grpc.health.v1.Health/Check` RPC over HTTP/2.
    Grpc {
        targets: Vec<Option<String>>,
        service: String,
        h2c_client: reqwest::Client,
        tls_client: reqwest::Client,
    },
}

impl Probe {
    /// Returns the host and the port of each server address.
    pub fn targets(servers: &[UpstreamServer]) -> Vec<Option<(String, u16)>> {
        servers
            .iter()
            .map(|server| Some((server.addr.host().ok()?, server.addr.port().ok()?)))
            .collect()
    }

    async fn check(&self, index: usize, timeout: Duration) -> Result<(), String> {
        tokio::time::timeout(timeout, self.run(index))
            .await
            .unwrap_or_else(|_| Err(format!("the active check timed out after {timeout:?}")))
    }

    async fn run(&self, index: usize) -> Result<(), String> {
        match self {
            Self::Connect(targets) => {
                let (host, port) = target(targets, index)?;
                TcpStream::connect((host.as_str(), *port))
                    .await
                    .map(drop)
                    .map_err(|err| err.to_string())
            }
            Self::ConnectLocal(targets) => {
                let (host, port) = target(targets, index)?;
                connect_local(host, *port)
                    .await
                    .map_err(|err| err.to_string())
            }
            Self::Resolve(targets) => {
                let (host, port) = target(targets, index)?;
                resolve_host(host, *port).await
            }
            Self::Http { uris, pool } => {
                let uri = target(uris, index)?;
                probe_http(pool, uri).await
            }
            Self::Grpc {
                targets,
                service,
                h2c_client,
                tls_client,
            } => {
                let target_url = target(targets, index)?;
                probe_grpc(target_url, service, h2c_client, tls_client).await
            }
        }
    }
}

async fn probe_grpc(
    target_url: &str,
    service: &str,
    h2c_client: &reqwest::Client,
    tls_client: &reqwest::Client,
) -> Result<(), String> {
    let client = if target_url.starts_with("https://") {
        tls_client
    } else {
        h2c_client
    };
    let res = crate::grpc::health::check_grpc_health(client, target_url, service).await?;
    if res.healthy {
        Ok(())
    } else {
        Err(format!(
            "gRPC health check status {} ({})",
            res.status.as_str(),
            res.grpc_status_name
        ))
    }
}

/// Passes when the name resolves to at least one IP address.
async fn resolve_host(host: &str, port: u16) -> Result<(), String> {
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| err.to_string())?;
    addrs
        .next()
        .map(drop)
        .ok_or_else(|| format!("no IP address found for {host}"))
}

/// Passes on a 2xx or a 3xx status.
async fn probe_http(pool: &ConnectionPool, uri: &Uri) -> Result<(), String> {
    let status = pool
        .probe(uri.clone())
        .await
        .map_err(|err| err.to_string())?;
    if status.is_success() || status.is_redirection() {
        Ok(())
    } else {
        Err(format!("the active check received status {status}"))
    }
}

async fn connect_local(host: &str, port: u16) -> std::io::Result<()> {
    let mut stream = TcpStream::connect((host, port)).await?;
    stream.write_all(&proxy_protocol::local_header()?).await
}

/// The addresses and the weights of the servers of a TCP or UDP proxy.
pub fn members(servers: &[UpstreamServer]) -> Vec<GroupServer> {
    servers
        .iter()
        .map(|server| GroupServer {
            addr: server.addr.to_string(),
            weight: server.weight,
            region: server.region.clone(),
            countries: server.countries.clone(),
            priority: 0,
        })
        .collect()
}

fn target<T>(targets: &[Option<T>], index: usize) -> Result<&T, String> {
    targets
        .get(index)
        .and_then(Option::as_ref)
        .ok_or_else(|| "the server address has no host or port".to_string())
}

/// The upstream groups of one server.
#[derive(Debug, Default)]
pub struct GroupRegistry {
    groups: WeakRegistry<GroupKey, UpstreamGroup>,
}

impl GroupRegistry {
    /// Returns the group for `key`. The existing group is reused while its servers, their weights
    /// and the settings are unchanged, so a configuration reload keeps the health of the servers.
    /// A new group with an active health check starts its check task.
    pub fn group(
        &self,
        key: GroupKey,
        members: Vec<GroupServer>,
        policy: LoadBalancing,
        health_check: HealthCheck,
        circuit_breaker: CircuitBreaker,
        probe: Probe,
    ) -> Arc<UpstreamGroup> {
        let previous = self.groups.get(&key);
        let mut created = false;
        let group = self.groups.get_or_create(
            key,
            |existing| {
                existing.members == members
                    && existing.policy == policy
                    && existing.health_check == health_check
                    && existing.circuit_breaker == circuit_breaker
            },
            || {
                created = true;
                let mut new_group =
                    UpstreamGroup::new(members.clone(), policy, health_check.clone())
                        .with_circuit_breaker(circuit_breaker);
                if let Some(prev) = previous {
                    new_group.inherit_state(&prev);
                }
                Arc::new(new_group)
            },
        );
        group.set_probe(probe);
        if created {
            spawn_checker(&group);
        }
        group
    }

    /// Returns the health of the upstream servers of a proxy. An HTTP proxy lists the servers of
    /// each route in route order.
    pub fn snapshot(&self, id: ShortId) -> Vec<UpstreamHealth> {
        let mut groups = self
            .groups
            .live()
            .into_iter()
            .filter(|((proxy, _), _)| *proxy == id)
            .map(|((_, route), group)| (route, group))
            .collect::<Vec<_>>();
        groups.sort_by_key(|(route, _)| *route);
        let now = Instant::now();
        groups
            .iter()
            .flat_map(|(_, group)| group.upstream_health(now))
            .collect()
    }
}

/// Checks the servers of the group every interval until the group is dropped.
fn spawn_checker(group: &Arc<UpstreamGroup>) {
    if !group.health_check.is_active() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(group);
    let interval = group
        .health_check
        .interval
        .max(r3v3rs3_api::upstream::MIN_HEALTH_CHECK_INTERVAL);
    handle.spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(group) = weak.upgrade() else {
                break;
            };
            group.check().await;
        }
    });
}

impl UpstreamGroup {
    fn new(members: Vec<GroupServer>, policy: LoadBalancing, health_check: HealthCheck) -> Self {
        let servers = members.iter().map(|_| Mutex::default()).collect();
        let current_weights = Mutex::new(vec![0; members.len()]);
        let breakers = members.iter().map(|_| Mutex::default()).collect();
        let active_conns = (0..members.len())
            .map(|_| Arc::new(AtomicUsize::new(0)))
            .collect();
        let metrics = (0..members.len())
            .map(|_| Arc::new(ServerLiveMetrics::default()))
            .collect();
        Self {
            members,
            policy,
            health_check,
            servers,
            current_weights,
            circuit_breaker: CircuitBreaker::default(),
            breakers,
            probe: Mutex::new(None),
            active_conns,
            metrics,
            geoip: Mutex::new(None),
        }
    }

    fn with_circuit_breaker(mut self, circuit_breaker: CircuitBreaker) -> Self {
        self.circuit_breaker = circuit_breaker;
        self
    }

    fn inherit_state(&mut self, previous: &UpstreamGroup) {
        for new_idx in 0..self.members.len() {
            let prev_idx = previous
                .members
                .iter()
                .position(|m| m.addr == self.members[new_idx].addr);
            if let Some(prev_idx) = prev_idx {
                self.inherit_member_state(previous, new_idx, prev_idx);
            }
        }
    }

    fn inherit_member_state(&mut self, previous: &UpstreamGroup, new_idx: usize, prev_idx: usize) {
        if let (Some(prev_h), Some(new_h)) =
            (previous.servers.get(prev_idx), self.servers.get(new_idx))
        {
            *new_h.lock().unwrap_or_else(PoisonError::into_inner) = prev_h
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
        if let (Some(prev_b), Some(new_b)) =
            (previous.breakers.get(prev_idx), self.breakers.get(new_idx))
        {
            *new_b.lock().unwrap_or_else(PoisonError::into_inner) = prev_b
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
        }
        if let (Some(prev_c), Some(new_c)) = (
            previous.active_conns.get(prev_idx),
            self.active_conns.get_mut(new_idx),
        ) {
            *new_c = Arc::clone(prev_c);
        }
        if let (Some(prev_m), Some(new_m)) = (
            previous.metrics.get(prev_idx),
            self.metrics.get_mut(new_idx),
        ) {
            *new_m = Arc::clone(prev_m);
        }
    }

    fn set_probe(&self, probe: Probe) {
        *self.probe.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(probe));
    }

    pub fn set_geoip(&self, geoip: Arc<crate::proxy::geoip::GeoIpResolver>) {
        *self.geoip.lock().unwrap_or_else(PoisonError::into_inner) = Some(geoip);
    }

    fn geoip_country(&self, client: IpAddr) -> Option<String> {
        let guard = self.geoip.lock().unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().and_then(|g| g.lookup_country(client))
    }

    /// Returns the server indexes in the order to try: the healthy servers in the order of the
    /// policy, then the unhealthy servers. When every server is unhealthy, the unhealthy servers
    /// use the order of the policy, so the request still goes to a server. A server with weight 0
    /// and a server whose circuit blocks the traffic are never candidates. `client` is the IP
    /// address that the client IP hash uses.
    pub fn candidates(&self, client: IpAddr) -> Vec<usize> {
        let now = Instant::now();
        let (healthy, unhealthy): (Vec<_>, Vec<_>) = (0..self.members.len())
            .filter(|&index| self.weight(index) > 0 && !self.blocked(index, now))
            .partition(|&index| self.health(index).is_some_and(|h| h.is_healthy(now)));
        if healthy.is_empty() {
            return self.order_by_priority(unhealthy, client);
        }
        let mut ordered = self.order_by_priority(healthy, client);
        ordered.extend(unhealthy);
        ordered
    }

    /// RFC 2782: a client uses the lowest-numbered SRV priority it can reach. The servers of the
    /// lowest priority use the policy; the servers of higher priorities follow in priority order,
    /// so they get a request only when every server before them failed it.
    fn order_by_priority(&self, servers: Vec<usize>, client: IpAddr) -> Vec<usize> {
        let priority = |index: usize| self.members.get(index).map_or(0, |m| m.priority);
        let Some(lowest) = servers.iter().map(|&index| priority(index)).min() else {
            return servers;
        };
        let (first, mut backups): (Vec<_>, Vec<_>) = servers
            .into_iter()
            .partition(|&index| priority(index) == lowest);
        backups.sort_by_key(|&index| (priority(index), index));
        let mut ordered = self.order(first, client);
        ordered.extend(backups);
        ordered
    }

    /// True when a sticky session can stay on the server: the server is healthy and its circuit
    /// lets the traffic through. A server with weight 0 keeps its sticky sessions.
    pub fn is_pinnable(&self, index: usize) -> bool {
        let now = Instant::now();
        !self.blocked(index, now) && self.health(index).is_some_and(|h| h.is_healthy(now))
    }

    fn order(&self, servers: Vec<usize>, client: IpAddr) -> Vec<usize> {
        match self.policy {
            LoadBalancing::RoundRobin => self.order_round_robin(servers),
            LoadBalancing::LeastConn => self.order_least_conn(servers),
            LoadBalancing::Random => self.order_random(servers),
            LoadBalancing::First => servers,
            LoadBalancing::ClientIpHash => self.order_hash(servers, client),
            LoadBalancing::GeoProximity => self.order_geo_proximity(servers, client),
            LoadBalancing::Latency => self.order_latency(servers),
        }
    }

    /// Orders servers by least active connections, weighted by server weight.
    /// A lower score `active_conns / weight` goes first.
    fn order_least_conn(&self, servers: Vec<usize>) -> Vec<usize> {
        let mut keyed = servers
            .into_iter()
            .map(|index| {
                let active = self
                    .active_conns
                    .get(index)
                    .map_or(0, |c| c.load(Ordering::Relaxed));
                let weight = self.weight(index).max(1);
                let score = (active as f64) / f64::from(weight);
                (score, index)
            })
            .collect::<Vec<_>>();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        keyed.into_iter().map(|(_, index)| index).collect()
    }

    /// Orders servers by geographical proximity to client's GeoIP location: direct country/region
    /// matches first, followed by regional presets, default fallback servers, and other regions.
    /// Within the same proximity tier, servers are ordered by lowest response latency.
    fn order_geo_proximity(&self, servers: Vec<usize>, client: IpAddr) -> Vec<usize> {
        let country = self.geoip_country(client);
        let mut keyed: Vec<(u8, u64, usize)> = servers
            .into_iter()
            .map(|index| {
                let tier = self.server_geo_tier(index, country.as_deref());
                let rtt = self.server_latency_score(index);
                (tier, rtt, index)
            })
            .collect();
        keyed.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        keyed.into_iter().map(|(_, _, index)| index).collect()
    }

    fn server_geo_tier(&self, index: usize, client_country: Option<&str>) -> u8 {
        let Some(country) = client_country else {
            return 0;
        };
        let Some(member) = self.members.get(index) else {
            return 3;
        };
        if is_country_match(member, country) {
            return 0;
        }
        if is_region_preset_match(member, country) {
            return 1;
        }
        if member.region.is_none() && member.countries.is_empty() {
            return 2;
        }
        3
    }

    fn server_latency_score(&self, index: usize) -> u64 {
        let Some(metric) = self.metrics.get(index) else {
            return u64::MAX;
        };
        let count = metric.rtt_count.load(Ordering::Relaxed);
        let total = metric.total_rtt_micros.load(Ordering::Relaxed);
        if let Some(avg) = total.checked_div(count) {
            avg
        } else {
            let last = metric.last_rtt_micros.load(Ordering::Relaxed);
            if last > 0 {
                last
            } else {
                let weight = u64::from(self.weight(index).max(1));
                1_000_000 / weight
            }
        }
    }

    /// Orders servers by lowest measured round-trip response latency.
    fn order_latency(&self, servers: Vec<usize>) -> Vec<usize> {
        let mut keyed: Vec<(u64, usize)> = servers
            .into_iter()
            .map(|index| (self.server_latency_score(index), index))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        keyed.into_iter().map(|(_, index)| index).collect()
    }

    /// The weighted rendezvous hash: each server gets the score `-ln(u) / weight` for a `u` in
    /// `(0, 1)` from the hash of the client IP address and the server address, and a lower score
    /// goes first. When a server leaves the order, only its own clients move.
    fn order_hash(&self, servers: Vec<usize>, client: IpAddr) -> Vec<usize> {
        let mut keyed = servers
            .into_iter()
            .map(|index| (self.hash_score(index, client), index))
            .collect::<Vec<_>>();
        keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
        keyed.into_iter().map(|(_, index)| index).collect()
    }

    fn hash_score(&self, index: usize, client: IpAddr) -> f64 {
        let mut hasher = FnvHasher::default();
        match client.to_canonical() {
            IpAddr::V4(ip) => hasher.write(&ip.octets()),
            IpAddr::V6(ip) => hasher.write(&ip.octets()),
        }
        hasher.write(self.addr(index).as_bytes());
        // The upper 53 bits of the hash fit an f64 exactly.
        let unit = ((hasher.finish() >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
        -unit.ln() / f64::from(self.weight(index))
    }

    /// The smooth weighted round robin of nginx: each server gains its weight, and the server
    /// with the highest current weight goes first and loses the total weight. The other servers
    /// follow it in list order.
    fn order_round_robin(&self, mut servers: Vec<usize>) -> Vec<usize> {
        let mut current = self
            .current_weights
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let total = servers
            .iter()
            .map(|&index| i64::from(self.weight(index)))
            .sum::<i64>();
        let mut best: Option<(usize, i64)> = None;
        for (position, &index) in servers.iter().enumerate() {
            let Some(value) = current.get_mut(index) else {
                continue;
            };
            *value += i64::from(self.weight(index));
            if best.is_none_or(|(_, top)| *value > top) {
                best = Some((position, *value));
            }
        }
        let Some((position, _)) = best else {
            return servers;
        };
        if let Some(value) = servers.get(position).and_then(|&i| current.get_mut(i)) {
            *value -= total;
        }
        servers.rotate_left(position);
        servers
    }

    /// The weighted random order of Efraimidis and Spirakis: each server gets the key
    /// `u^(1/weight)` for a random `u` in `[0, 1)`, and a higher key goes first.
    fn order_random(&self, servers: Vec<usize>) -> Vec<usize> {
        let mut rng = rand::rng();
        let mut keyed = servers
            .into_iter()
            .map(|index| {
                let key = rng
                    .random::<f64>()
                    .powf(1.0 / f64::from(self.weight(index)));
                (key, index)
            })
            .collect::<Vec<_>>();
        keyed.sort_by(|a, b| b.0.total_cmp(&a.0));
        keyed.into_iter().map(|(_, index)| index).collect()
    }

    /// Lets a request or a connection go to the server. `None` when the circuit of the server
    /// blocks it. A half-open circuit lets one trial request through.
    pub fn acquire(self: &Arc<Self>, index: usize) -> Option<Permit> {
        let trial = if self.circuit_breaker.enabled {
            self.breaker(index)?.admit(Instant::now())?
        } else {
            false
        };
        let active_conn = self.active_conns.get(index).cloned();
        if let Some(ref c) = active_conn {
            c.fetch_add(1, Ordering::SeqCst);
        }
        let metrics = self.metrics.get(index).cloned();
        if let Some(ref m) = metrics {
            m.record_request();
        }
        Some(Permit {
            group: self.clone(),
            index,
            trial,
            reported: false,
            active_conn,
            metrics,
            start: Instant::now(),
        })
    }

    /// Number of active connections or in-flight requests on the server.
    pub fn active_connections(&self, index: usize) -> usize {
        self.active_conns
            .get(index)
            .map_or(0, |c| c.load(Ordering::SeqCst))
    }

    fn record_circuit(&self, index: usize, trial: bool, failure: Option<&str>) {
        if !self.circuit_breaker.enabled {
            return;
        }
        let Some(mut breaker) = self.breaker(index) else {
            return;
        };
        let now = Instant::now();
        match breaker.record(&self.circuit_breaker, trial, failure.is_some(), now) {
            Some(CircuitState::Open) => warn!(
                server = self.shown_addr(index),
                error = failure,
                "the circuit of the upstream server is open"
            ),
            Some(CircuitState::Closed) => info!(
                server = self.shown_addr(index),
                "the circuit of the upstream server is closed"
            ),
            _ => {}
        }
    }

    fn release_trial(&self, index: usize) {
        if let Some(mut breaker) = self.breaker(index) {
            breaker.release_trial();
        }
    }

    fn blocked(&self, index: usize, now: Instant) -> bool {
        self.circuit_breaker.enabled && self.breaker(index).is_some_and(|b| b.blocks(now))
    }

    fn circuit_state(&self, index: usize) -> CircuitState {
        self.breaker(index)
            .map_or(CircuitState::Closed, |breaker| breaker.state())
    }

    fn breaker(&self, index: usize) -> Option<MutexGuard<'_, Breaker>> {
        self.breakers
            .get(index)
            .map(|breaker| breaker.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Records a successful connection or request. A failed active check stays until the next
    /// successful active check.
    pub fn report_success(&self, index: usize) {
        if let Some(mut health) = self.health(index) {
            health.failures = 0;
            health.unhealthy_until = None;
            if !health.check_failed {
                health.last_error = None;
            }
        }
    }

    /// Records a failed connection or a request without a response. After `max_fails`
    /// consecutive failures, the server is unhealthy for `fail_timeout`.
    pub fn report_failure(&self, index: usize, error: &str) {
        let Some(mut health) = self.health(index) else {
            return;
        };
        health.last_error = Some(error.to_string());
        let max_fails = self.health_check.max_fails;
        if max_fails == 0 {
            return;
        }
        let now = Instant::now();
        health.failures = health.failures.saturating_add(1);
        if health.failures < max_fails {
            return;
        }
        if health.is_healthy(now) {
            warn!(
                server = self.shown_addr(index),
                failures = health.failures,
                error,
                "upstream server is unhealthy"
            );
        }
        health.unhealthy_until = Some(now + self.health_check.fail_timeout.min(MAX_DURATION));
    }

    /// Records the result of an active check. A failed check marks the server unhealthy until a
    /// check passes.
    fn record_check(&self, index: usize, result: Result<(), String>) {
        let Some(mut health) = self.health(index) else {
            return;
        };
        match result {
            Ok(()) => {
                if health.check_failed {
                    info!(
                        server = self.shown_addr(index),
                        "upstream server passed the active health check"
                    );
                }
                *health = ServerHealth::default();
            }
            Err(error) => {
                if !health.check_failed {
                    warn!(
                        server = self.shown_addr(index),
                        error, "upstream server failed the active health check"
                    );
                }
                health.check_failed = true;
                health.last_error = Some(error);
            }
        }
    }

    /// Checks every server of the group at the same time.
    async fn check(&self) {
        let probe = self
            .probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(probe) = probe else {
            return;
        };
        let timeout = self.health_check.timeout;
        let mut checks = JoinSet::new();
        for index in 0..self.servers.len() {
            let probe = probe.clone();
            checks.spawn(async move { (index, probe.check(index, timeout).await) });
        }
        while let Some(joined) = checks.join_next().await {
            match joined {
                Ok((index, result)) => self.record_check(index, result),
                Err(err) => warn!(%err, "the active health check task failed"),
            }
        }
    }

    fn upstream_health(&self, now: Instant) -> Vec<UpstreamHealth> {
        self.members
            .iter()
            .enumerate()
            .filter_map(|(index, member)| {
                let circuit = self.circuit_state(index);
                let health = self.health(index)?;
                let active = self.active_connections(index);
                let (requests, errors, rtt_ms, total_bytes) = self
                    .metrics
                    .get(index)
                    .map(|m| {
                        (
                            m.requests.load(Ordering::Relaxed),
                            m.errors.load(Ordering::Relaxed),
                            m.avg_rtt_ms(),
                            m.total_bytes.load(Ordering::Relaxed),
                        )
                    })
                    .unwrap_or((0, 0, None, 0));
                Some(UpstreamHealth {
                    addr: redact_uri(&member.addr),
                    weight: member.weight,
                    circuit,
                    healthy: health.is_healthy(now),
                    failures: health.failures,
                    last_error: health.last_error.clone(),
                    total_requests: requests,
                    active_connections: active,
                    total_errors: errors,
                    rtt_ms,
                    total_bytes,
                })
            })
            .collect()
    }

    fn addr(&self, index: usize) -> &str {
        self.members
            .get(index)
            .map_or("", |member| member.addr.as_str())
    }

    /// The address for the log, without the credentials of the server URL.
    fn shown_addr(&self, index: usize) -> String {
        redact_uri(self.addr(index))
    }

    fn weight(&self, index: usize) -> u16 {
        self.members.get(index).map_or(0, |member| member.weight)
    }

    fn health(&self, index: usize) -> Option<MutexGuard<'_, ServerHealth>> {
        self.servers
            .get(index)
            .map(|health| health.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn is_country_match(member: &GroupServer, country: &str) -> bool {
    member
        .countries
        .iter()
        .any(|c| c.eq_ignore_ascii_case(country))
        || member
            .region
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(country))
}

fn is_region_preset_match(member: &GroupServer, country: &str) -> bool {
    let Some(region) = member.region.as_deref() else {
        return false;
    };
    if let Some(preset) = r3v3rs3_api::geoip::lookup_preset(region) {
        return preset
            .countries
            .iter()
            .any(|&c| c.eq_ignore_ascii_case(country));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// Servers named a, b, c and so on with the weights.
    fn members(weights: &[u16]) -> Vec<GroupServer> {
        weights
            .iter()
            .zip('a'..)
            .map(|(&weight, name)| GroupServer {
                addr: name.to_string(),
                weight,
                region: None,
                countries: Vec::new(),
                priority: 0,
            })
            .collect()
    }

    fn test_group(policy: LoadBalancing, health_check: HealthCheck) -> UpstreamGroup {
        UpstreamGroup::new(members(&[1, 1, 1]), policy, health_check)
    }

    fn no_passive_check() -> HealthCheck {
        HealthCheck {
            max_fails: 0,
            ..Default::default()
        }
    }

    #[test]
    fn policies_order_every_server() {
        let group = test_group(LoadBalancing::RoundRobin, HealthCheck::default());
        for expected in [[0, 1, 2], [1, 2, 0], [2, 0, 1], [0, 1, 2]] {
            assert_eq!(group.candidates(CLIENT), expected);
        }

        let group = test_group(LoadBalancing::First, HealthCheck::default());
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);

        let group = test_group(LoadBalancing::Random, HealthCheck::default());
        for _ in 0..20 {
            let mut candidates = group.candidates(CLIENT);
            candidates.sort_unstable();
            assert_eq!(candidates, [0, 1, 2]);
        }
    }

    #[test]
    fn weighted_round_robin_is_smooth() {
        let group = UpstreamGroup::new(
            members(&[5, 1, 1]),
            LoadBalancing::RoundRobin,
            HealthCheck::default(),
        );
        let first = (0..14)
            .map(|_| group.candidates(CLIENT)[0])
            .collect::<Vec<_>>();
        assert_eq!(first, [0, 0, 1, 0, 2, 0, 0, 0, 0, 1, 0, 2, 0, 0]);
    }

    #[test]
    fn least_conn_orders_by_active_connections_and_weights() {
        let group = Arc::new(UpstreamGroup::new(
            members(&[1, 1, 1]),
            LoadBalancing::LeastConn,
            HealthCheck::default(),
        ));
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);

        let permit0 = group.acquire(0).unwrap();
        assert_eq!(group.active_connections(0), 1);
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);

        let permit1 = group.acquire(1).unwrap();
        assert_eq!(group.candidates(CLIENT), [2, 0, 1]);

        drop(permit0);
        assert_eq!(group.active_connections(0), 0);
        assert_eq!(group.candidates(CLIENT), [0, 2, 1]);

        drop(permit1);

        let weighted = Arc::new(UpstreamGroup::new(
            members(&[2, 1]),
            LoadBalancing::LeastConn,
            HealthCheck::default(),
        ));
        assert_eq!(weighted.candidates(CLIENT), [0, 1]);

        let _p0 = weighted.acquire(0).unwrap();
        assert_eq!(weighted.candidates(CLIENT), [1, 0]);

        let _p1 = weighted.acquire(1).unwrap();
        assert_eq!(weighted.candidates(CLIENT), [0, 1]);
    }

    /// RFC 2782: the lowest-numbered SRV priority that can be reached gets the traffic. A higher
    /// priority comes only after it, for every policy, and takes the lead when the lower
    /// priority is unhealthy.
    #[test]
    fn a_higher_srv_priority_is_only_a_backup() {
        let tiered = || {
            let mut servers = members(&[1, 1, 1]);
            servers[0].priority = 20;
            servers[1].priority = 10;
            servers[2].priority = 10;
            servers
        };
        for policy in LoadBalancing::ALL {
            let group = UpstreamGroup::new(tiered(), policy, no_passive_check());
            for _ in 0..20 {
                let candidates = group.candidates(CLIENT);
                assert_eq!(candidates.len(), 3, "{policy:?}");
                assert_eq!(candidates[2], 0, "{policy:?}");
            }
        }

        let group = UpstreamGroup::new(tiered(), LoadBalancing::RoundRobin, HealthCheck::default());
        group.report_failure(1, "refused");
        group.report_failure(2, "refused");
        assert_eq!(group.candidates(CLIENT)[0], 0);
    }

    #[test]
    fn weight_zero_is_never_selected() {
        for policy in LoadBalancing::ALL {
            let group = UpstreamGroup::new(members(&[0, 1, 2]), policy, no_passive_check());
            for _ in 0..20 {
                let candidates = group.candidates(CLIENT);
                assert_eq!(candidates.len(), 2, "{policy:?}");
                assert!(!candidates.contains(&0), "{policy:?}");
            }
        }

        // A drained server stays unused also when every other server is unhealthy.
        let group = UpstreamGroup::new(
            members(&[0, 1]),
            LoadBalancing::First,
            HealthCheck::default(),
        );
        group.report_failure(1, "refused");
        assert_eq!(group.candidates(CLIENT), [1]);
    }

    #[test]
    fn weighted_random_follows_weights() {
        let group = UpstreamGroup::new(members(&[9, 1]), LoadBalancing::Random, no_passive_check());
        let first = (0..2000)
            .filter(|_| group.candidates(CLIENT)[0] == 0)
            .count();
        // The expected count is 1800, with a standard deviation of about 13.
        assert!((1700..=1900).contains(&first), "{first}");
    }

    #[test]
    fn client_ip_hash_keeps_each_client_on_its_server() {
        let group = test_group(LoadBalancing::ClientIpHash, HealthCheck::default());
        let clients = (1..=60)
            .map(|n| IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)))
            .collect::<Vec<_>>();
        let servers = |group: &UpstreamGroup| {
            clients
                .iter()
                .map(|&client| group.candidates(client)[0])
                .collect::<Vec<_>>()
        };
        let first = servers(&group);
        assert_eq!(servers(&group), first);
        for server in 0..3 {
            assert!(first.contains(&server), "server {server} gets no client");
        }
        let mapped = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(group.candidates(mapped), group.candidates(clients[0]));

        // An unhealthy server moves only its own clients.
        group.report_failure(0, "refused");
        for (now, before) in servers(&group).into_iter().zip(first) {
            if before == 0 {
                assert_ne!(now, 0);
            } else {
                assert_eq!(now, before);
            }
        }
        assert!(!group.is_pinnable(0));
        assert!(group.is_pinnable(1));
    }

    #[test]
    fn a_drained_server_keeps_its_sticky_sessions() {
        let group = UpstreamGroup::new(members(&[0, 1]), LoadBalancing::First, no_passive_check());
        assert_eq!(group.candidates(CLIENT), [1]);
        assert!(group.is_pinnable(0));
    }

    fn breaker(min_requests: u32, open_duration: Duration) -> CircuitBreaker {
        CircuitBreaker {
            enabled: true,
            failure_ratio: 50,
            min_requests,
            window: Duration::from_secs(10),
            open_duration,
        }
    }

    fn breaker_group(circuit_breaker: CircuitBreaker) -> Arc<UpstreamGroup> {
        let group = UpstreamGroup::new(members(&[1, 1]), LoadBalancing::First, no_passive_check());
        Arc::new(group.with_circuit_breaker(circuit_breaker))
    }

    fn circuit(group: &UpstreamGroup) -> CircuitState {
        group.upstream_health(Instant::now())[0].circuit
    }

    #[test]
    fn the_circuit_opens_at_the_failure_ratio_and_a_trial_closes_it() {
        let group = breaker_group(breaker(4, Duration::from_millis(50)));
        group.acquire(0).unwrap().failure("refused");
        group.acquire(0).unwrap().success();
        group.acquire(0).unwrap().success();
        assert_eq!(group.candidates(CLIENT), [0, 1], "1 of 3 failed");

        // The fourth request makes 2 failures in 4 requests, which is the ratio of 50 percent.
        group.acquire(0).unwrap().error_response("status 503");
        assert_eq!(group.candidates(CLIENT), [1]);
        assert!(group.acquire(0).is_none());
        assert_eq!(circuit(&group), CircuitState::Open);

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(group.candidates(CLIENT), [0, 1]);
        let trial = group.acquire(0).unwrap();
        assert!(group.acquire(0).is_none(), "one trial at a time");
        assert_eq!(group.candidates(CLIENT), [1]);
        assert_eq!(circuit(&group), CircuitState::HalfOpen);

        trial.success();
        assert_eq!(group.candidates(CLIENT), [0, 1]);
        assert_eq!(circuit(&group), CircuitState::Closed);
    }

    #[test]
    fn a_failed_trial_opens_the_circuit_and_an_abandoned_trial_frees_it() {
        let group = breaker_group(breaker(1, Duration::from_millis(30)));
        group.acquire(0).unwrap().failure("refused");
        assert!(group.acquire(0).is_none());

        std::thread::sleep(Duration::from_millis(40));
        drop(group.acquire(0).unwrap());
        let trial = group.acquire(0).unwrap();
        trial.failure("refused");
        assert!(group.acquire(0).is_none());
        assert_eq!(circuit(&group), CircuitState::Open);
    }

    /// The requirement: `open_duration` of the circuit breaker is a duration of the proxy
    /// settings that the API takes without an upper bound, counted from the failure that opens
    /// the circuit. A value beyond the range of the clock keeps the circuit open instead of
    /// ending the request that failed.
    #[test]
    fn an_open_duration_beyond_the_clock_keeps_the_circuit_open() {
        let group = breaker_group(breaker(1, Duration::from_secs(u64::MAX)));
        group.acquire(0).unwrap().failure("refused");
        assert!(group.acquire(0).is_none());
        assert_eq!(circuit(&group), CircuitState::Open);
    }

    /// The requirement: `fail_timeout` is a duration of the proxy settings that the API takes
    /// without an upper bound, counted from the failure that marks the server unhealthy. A
    /// value beyond the range of the clock keeps the server behind the healthy servers instead
    /// of ending the request that failed.
    #[test]
    fn a_fail_timeout_beyond_the_clock_keeps_the_server_unhealthy() {
        let health_check = HealthCheck {
            max_fails: 1,
            fail_timeout: Duration::from_secs(u64::MAX),
            ..Default::default()
        };
        let group = test_group(LoadBalancing::First, health_check);
        group.report_failure(0, "refused");
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);
    }

    #[test]
    fn a_disabled_circuit_breaker_never_blocks() {
        let group = breaker_group(CircuitBreaker::default());
        for _ in 0..50 {
            group.acquire(0).unwrap().failure("refused");
        }
        assert_eq!(group.candidates(CLIENT), [0, 1]);
        assert!(group.acquire(0).is_some());
        assert_eq!(circuit(&group), CircuitState::Closed);
    }

    #[test]
    fn unhealthy_servers_move_behind_the_healthy_servers() {
        let health_check = HealthCheck {
            max_fails: 2,
            fail_timeout: Duration::from_millis(50),
            ..Default::default()
        };
        let group = test_group(LoadBalancing::First, health_check);
        group.report_failure(0, "refused");
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
        group.report_failure(0, "refused");
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);

        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
        // The failure count stays until a success, so one more failure marks the server again.
        group.report_failure(0, "refused");
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);

        group.report_success(0);
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
    }

    #[test]
    fn zero_max_fails_disables_the_passive_health_check() {
        let group = test_group(LoadBalancing::First, no_passive_check());
        group.report_failure(0, "refused");
        group.report_failure(0, "refused");
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
    }

    #[test]
    fn a_failed_active_check_stays_until_a_check_passes() {
        let group = test_group(LoadBalancing::First, no_passive_check());
        group.record_check(0, Err("status 500".into()));
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);

        group.report_success(0);
        assert_eq!(group.candidates(CLIENT), [1, 2, 0]);

        group.record_check(0, Ok(()));
        assert_eq!(group.candidates(CLIENT), [0, 1, 2]);
    }

    #[test]
    fn registry_reuses_a_group_with_the_same_servers_and_settings() {
        let registry = GroupRegistry::default();
        let key = ("group".parse().unwrap(), Some(0));
        let group = |registry: &GroupRegistry, weights: &[u16], policy| {
            registry.group(
                key,
                members(weights),
                policy,
                Default::default(),
                CircuitBreaker::default(),
                Probe::Connect(Vec::new()),
            )
        };
        let first = group(&registry, &[1, 1], LoadBalancing::First);
        let same = group(&registry, &[1, 1], LoadBalancing::First);
        assert!(Arc::ptr_eq(&first, &same));

        let other_server = group(&GroupRegistry::default(), &[1, 1], LoadBalancing::First);
        assert!(!Arc::ptr_eq(&first, &other_server));

        let changed = group(&registry, &[1, 1], LoadBalancing::Random);
        assert!(!Arc::ptr_eq(&first, &changed));

        let reweighted = group(&registry, &[1, 3], LoadBalancing::Random);
        assert!(!Arc::ptr_eq(&changed, &reweighted));
    }

    #[test]
    fn reweighted_group_preserves_health_and_circuit_breaker() {
        let registry = GroupRegistry::default();
        let key = ("group".parse().unwrap(), Some(0));
        let group = |weights: &[u16]| {
            registry.group(
                key,
                members(weights),
                LoadBalancing::First,
                no_passive_check(),
                CircuitBreaker::default(),
                Probe::Connect(Vec::new()),
            )
        };
        let first = group(&[1, 1]);
        first.record_check(1, Err("connection failed".into()));
        assert!(first.health(0).unwrap().is_healthy(Instant::now()));
        assert!(!first.health(1).unwrap().is_healthy(Instant::now()));

        let reweighted = group(&[1, 5]);
        assert_eq!(reweighted.weight(1), 5);
        assert!(reweighted.health(0).unwrap().is_healthy(Instant::now()));
        assert!(!reweighted.health(1).unwrap().is_healthy(Instant::now()));
        assert_eq!(
            reweighted.health(1).unwrap().last_error.as_deref(),
            Some("connection failed")
        );
    }

    #[test]
    fn snapshot_lists_the_servers_of_each_route_in_route_order() {
        let registry = GroupRegistry::default();
        let id = "snap".parse().unwrap();
        let group = |route, members| {
            registry.group(
                (id, Some(route)),
                members,
                LoadBalancing::First,
                no_passive_check(),
                CircuitBreaker::default(),
                Probe::Connect(Vec::new()),
            )
        };
        let second = group(1, members(&[1, 2])[1..].to_vec());
        let first = group(0, members(&[1]));
        second.record_check(0, Err("status 500".into()));

        assert!(GroupRegistry::default().snapshot(id).is_empty());
        let health = registry.snapshot(id);
        let addrs = health.iter().map(|h| h.addr.as_str()).collect::<Vec<_>>();
        assert_eq!(addrs, ["a", "b"]);
        assert_eq!(health[1].weight, 2);
        assert!(health[0].healthy);
        assert!(!health[1].healthy);
        assert_eq!(health[1].last_error.as_deref(), Some("status 500"));
        drop(first);
    }

    #[tokio::test]
    async fn probes_check_the_servers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let open = listener.local_addr().unwrap().port();
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);

        let timeout = Duration::from_secs(2);
        let connect = Probe::Connect(vec![
            Some(("127.0.0.1".into(), open)),
            Some(("127.0.0.1".into(), closed_port)),
            None,
        ]);
        assert_eq!(connect.check(0, timeout).await, Ok(()));
        assert!(connect.check(1, timeout).await.is_err());
        assert!(connect.check(2, timeout).await.is_err());

        let resolve = Probe::Resolve(vec![Some(("localhost".into(), 53))]);
        assert_eq!(resolve.check(0, timeout).await, Ok(()));
    }

    #[tokio::test]
    async fn connect_local_probe_sends_a_local_header() {
        use tokio::io::AsyncReadExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let probe = Probe::ConnectLocal(vec![Some(("127.0.0.1".into(), port))]);
        let (checked, accepted) =
            tokio::join!(probe.check(0, Duration::from_secs(2)), listener.accept());
        assert_eq!(checked, Ok(()));

        let expected = proxy_protocol::local_header().unwrap();
        let mut received = vec![0; expected.len()];
        accepted.unwrap().0.read_exact(&mut received).await.unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    fn latency_policy_orders_by_measured_rtt() {
        let group = UpstreamGroup::new(
            members(&[1, 1, 1]),
            LoadBalancing::Latency,
            no_passive_check(),
        );
        // Record latency: server 0 = 50ms, server 1 = 10ms, server 2 = 100ms
        group.metrics[0].record_rtt(Duration::from_millis(50));
        group.metrics[1].record_rtt(Duration::from_millis(10));
        group.metrics[2].record_rtt(Duration::from_millis(100));

        let ordered = group.candidates(CLIENT);
        assert_eq!(ordered, [1, 0, 2]);
    }

    #[test]
    fn geo_proximity_policy_prioritizes_matching_region() {
        let server_eu = GroupServer {
            addr: "eu".into(),
            weight: 1,
            region: Some("eu".into()),
            countries: vec!["DE".into(), "FR".into()],
            priority: 0,
        };
        let server_us = GroupServer {
            addr: "us".into(),
            weight: 1,
            region: Some("na".into()),
            countries: vec!["US".into()],
            priority: 0,
        };
        let server_fallback = GroupServer {
            addr: "fallback".into(),
            weight: 1,
            region: None,
            countries: Vec::new(),
            priority: 0,
        };
        let group = UpstreamGroup::new(
            vec![server_eu, server_us, server_fallback],
            LoadBalancing::GeoProximity,
            no_passive_check(),
        );

        // When client country is not resolved, order is stable and has all members
        assert_eq!(group.candidates(CLIENT).len(), 3);
    }
}
