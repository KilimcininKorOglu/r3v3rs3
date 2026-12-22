//! The proxies of the deployment platform. The platform sends them to the server as the snapshot
//! of the `Platform` discovery provider, and the server does not save them. The platform sends them
//! again after each start. The server puts the stored proxy settings of the app on each of them
//! ([`r3v3rs3_api::app_proxy::AppProxySettings`]).

use crate::discovery::{DiscoveredProxy, DiscoverySnapshot, ProxyDefinition};
use r3v3rs3_api::compression::{Compression, CompressionAlgorithm};
use r3v3rs3_api::container::ContainerName;
use r3v3rs3_api::discovery::{DiscoveryIssue, DiscoveryProvider, DiscoverySource, DiscoveryState};
use r3v3rs3_api::header_rules::HeaderRules;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppSpec, PlatformConfig};
use r3v3rs3_api::proxy::{HttpProxy, MaintenanceConfig, ProxyKind, Route, Server, ServerUrl};
use r3v3rs3_api::upstream::{
    CircuitBreaker, DEFAULT_REQUEST_TIMEOUT, HealthCheck, UpstreamTimeouts,
};
use r3v3rs3_api::vhost::VirtualHost;
use std::time::Duration;

/// The name of the container of one deployment.
pub fn container_name(app: ShortId, deployment: ShortId) -> anyhow::Result<ContainerName> {
    Ok(format!("r3v3rs3-{app}-{deployment}").parse()?)
}

/// A host server endpoint with its port on 127.0.0.1, its load balancing weight, and optional region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostServer {
    pub port: u16,
    pub weight: u16,
    pub region: Option<String>,
}

impl HostServer {
    pub const fn new(port: u16, weight: u16) -> Self {
        Self {
            port,
            weight,
            region: None,
        }
    }

    pub fn with_region(port: u16, weight: u16, region: Option<String>) -> Self {
        Self {
            port,
            weight,
            region,
        }
    }
}

impl From<u16> for HostServer {
    fn from(port: u16) -> Self {
        Self {
            port,
            weight: 1,
            region: None,
        }
    }
}

/// An app whose running containers listen on `host_ports` of 127.0.0.1.
pub struct LiveApp<'a> {
    pub id: ShortId,
    pub name: &'a str,
    pub spec: &'a AppSpec,
    pub host_ports: Vec<HostServer>,
}

/// The proxy of an app. An app without domains gets no proxy, because a proxy without virtual
/// hosts would answer every host name of its ports.
pub fn app_proxy(
    app: &LiveApp<'_>,
    config: &PlatformConfig,
) -> anyhow::Result<Option<DiscoveredProxy>> {
    if app.spec.domains.is_empty() || app.host_ports.is_empty() {
        return Ok(None);
    }
    let servers = app
        .host_ports
        .iter()
        .map(|host| {
            let url = format!("http://127.0.0.1:{}/", host.port).parse::<ServerUrl>()?;
            Ok(Server {
                url,
                weight: host.weight,
                region: host.region.clone(),
                countries: Vec::new(),
                srv_priority: 0,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let http = HttpProxy {
        health_check: app_health_check(app.spec, app.host_ports.len()),
        circuit_breaker: app_circuit_breaker(app.host_ports.len()),
        ..app_http(app.spec, servers)
    };
    Ok(Some(discovered(app.id, app.name, app.spec, config, http)))
}

/// The proxy of a stopped app: the same proxy without servers, which answers every request with
/// the 503 page of the error page theme. The key, the ports and the certificate stay, so the
/// domains keep their certificates and the proxy comes back unchanged at the start.
pub fn stopped_app_proxy(
    id: ShortId,
    name: &str,
    spec: &AppSpec,
    config: &PlatformConfig,
) -> Option<DiscoveredProxy> {
    if spec.domains.is_empty() {
        return None;
    }
    let http = HttpProxy {
        maintenance: MaintenanceConfig {
            enabled: true,
            error_page: true,
            ..Default::default()
        },
        ..app_http(spec, Vec::new())
    };
    Some(discovered(id, name, spec, config, http))
}

fn app_http(spec: &AppSpec, servers: Vec<Server>) -> HttpProxy {
    HttpProxy {
        vhosts: spec
            .domains
            .iter()
            .cloned()
            .map(VirtualHost::SubjectName)
            .collect(),
        // The other domains stay virtual hosts, so their certificates and TLS handshakes keep
        // working before the proxy redirects them.
        canonical_domain: spec.canonical_domain.clone(),
        routes: vec![Route {
            servers,
            ..Default::default()
        }],
        load_balancing: spec.load_balancing.unwrap_or_default(),
        sticky: spec.sticky.clone().unwrap_or_default(),
        bot_blocker: spec.bot_blocker,
        grpc_web: spec.grpc_web,
        // An app sees the domain that the browser opened, not the loopback port of its container.
        preserve_host: true,
        headers: if spec.frame_protection {
            HeaderRules::default_frame_protection()
        } else {
            HeaderRules::default()
        },
        compression: app_compression(spec),
        timeouts: UpstreamTimeouts {
            request: spec.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The proxy compresses the responses of the app itself: an upstream server such as nginx with
/// `gzip_proxied off` does not compress a request that carries the `Via` header of the proxy.
fn app_compression(spec: &AppSpec) -> Compression {
    if !spec.compression {
        return Compression::default();
    }
    Compression {
        algorithms: vec![
            CompressionAlgorithm::Zstd,
            CompressionAlgorithm::Brotli,
            CompressionAlgorithm::Gzip,
        ],
        ..Default::default()
    }
}

fn discovered(
    id: ShortId,
    name: &str,
    spec: &AppSpec,
    config: &PlatformConfig,
    http: HttpProxy,
) -> DiscoveredProxy {
    let key = id.to_string();
    DiscoveredProxy {
        key: key.clone(),
        source: DiscoverySource {
            app: Some(id),
            preview_of: spec.preview_of.as_ref().map(|preview| preview.parent_id),
            ..DiscoverySource::new(DiscoveryProvider::Platform, name)
        },
        definition: ProxyDefinition {
            key,
            name: name.to_string(),
            ports: if spec.ports.is_empty() {
                config.proxy_ports.clone()
            } else {
                spec.ports.clone()
            },
            active: true,
            acme: config.acme,
            kind: ProxyKind::Http(Box::new(http)),
        },
    }
}

fn app_health_check(spec: &AppSpec, host_count: usize) -> HealthCheck {
    if let Some(path) = &spec.health_check_path {
        HealthCheck {
            max_fails: 3,
            fail_timeout: Duration::from_secs(30),
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(5),
            path: path.clone(),
            grpc_service: None,
        }
    } else if host_count > 1 {
        HealthCheck {
            max_fails: 3,
            fail_timeout: Duration::from_secs(30),
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(5),
            path: String::new(),
            grpc_service: None,
        }
    } else {
        HealthCheck::default()
    }
}

fn app_circuit_breaker(host_count: usize) -> CircuitBreaker {
    if host_count > 1 {
        CircuitBreaker {
            enabled: true,
            min_requests: 3,
            failure_ratio: 50,
            window: Duration::from_secs(10),
            open_duration: Duration::from_secs(30),
        }
    } else {
        CircuitBreaker::default()
    }
}

/// The snapshot of a successful read. The issues name the apps that got no proxy.
pub fn snapshot(proxies: Vec<DiscoveredProxy>, issues: Vec<DiscoveryIssue>) -> DiscoverySnapshot {
    DiscoverySnapshot {
        provider: DiscoveryProvider::Platform,
        generation: 0,
        state: DiscoveryState::Running,
        error: None,
        proxies: Some(proxies),
        certs: Vec::new(),
        issues,
    }
}

/// The snapshot of a failed read. The server keeps the proxies of the previous snapshot.
pub fn error_snapshot(error: String) -> DiscoverySnapshot {
    DiscoverySnapshot {
        provider: DiscoveryProvider::Platform,
        generation: 0,
        state: DiscoveryState::Error,
        error: Some(error),
        proxies: None,
        certs: Vec::new(),
        issues: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use r3v3rs3_api::platform::AppSource;

    fn spec(domains: &[&str]) -> AppSpec {
        AppSpec {
            source: AppSource::Image {
                image: "nginx:1.27".parse().unwrap(),
            },
            port: 80,
            domains: domains.iter().map(|d| d.parse().unwrap()).collect(),
            canonical_domain: None,
            ports: Vec::new(),
            health_check_path: None,
            volumes: Vec::new(),
            restart: Default::default(),
            limits: Default::default(),
            host_port: None,
            database: None,
            uses_database: None,
            replica_of: None,
            auto_deploy: false,
            require_approval: false,
            deploy_window: None,
            tag_trigger: None,
            watch_paths: Vec::new(),
            host_ports: Vec::new(),
            store_app_id: None,
            targets: Vec::new(),
            load_balancing: None,
            alert_rules: None,
            sticky: None,
            git_config: None,
            env_groups: Vec::new(),
            preview: None,
            preview_of: None,
            buildkit: None,
            bot_blocker: false,
            grpc_web: false,
            frame_protection: true,
            compression: true,
            project_id: None,
            environment_id: None,
            lifecycle_hooks: None,
            request_timeout: None,
        }
    }

    /// The running and the stopped proxy of an app with `spec`.
    fn running_and_stopped(spec: &AppSpec) -> anyhow::Result<Vec<HttpProxy>> {
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let config = PlatformConfig::default();
        let running = app_proxy(&app, &config)?.context("a running proxy")?;
        let stopped =
            stopped_app_proxy(app.id, "shop", spec, &config).context("a stopped proxy")?;
        [running, stopped]
            .into_iter()
            .map(|proxy| match proxy.definition.kind {
                ProxyKind::Http(http) => Ok(*http),
                _ => anyhow::bail!("an HTTP proxy"),
            })
            .collect()
    }

    /// The requirement: the request timeout of an app becomes `timeouts.request` of its proxy,
    /// so an app that takes long uploads or answers slowly is not cut at the 60 s default. `0s`
    /// stays zero, which is no limit. The connect timeout keeps its default, no route replaces
    /// the value, and a stopped app keeps it for its start. An app without the value gets the
    /// default timeouts of a proxy.
    #[test]
    fn an_app_proxy_takes_the_request_timeout_of_the_app() -> anyhow::Result<()> {
        for request in [Duration::from_secs(300), Duration::ZERO] {
            let slow = AppSpec {
                request_timeout: Some(request),
                ..spec(&["shop.example.com"])
            };
            for http in running_and_stopped(&slow)? {
                let expected = UpstreamTimeouts {
                    request,
                    ..UpstreamTimeouts::default()
                };
                assert_eq!(http.timeouts, expected);
                assert!(http.routes.iter().all(|route| route.timeouts.is_none()));
            }
        }
        for http in running_and_stopped(&spec(&["shop.example.com"]))? {
            assert_eq!(http.timeouts, UpstreamTimeouts::default());
        }
        Ok(())
    }

    #[test]
    fn an_app_proxy_routes_its_domains_to_the_published_port() -> anyhow::Result<()> {
        let shop_spec = spec(&["shop.example.com", "www.shop.example.com"]);
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let config = PlatformConfig {
            proxy_ports: vec!["http".into(), "https".into()],
            acme: Some("acm-bcd".parse()?),
            ..Default::default()
        };
        let proxy = app_proxy(&app, &config)?.expect("a proxy");
        assert_eq!(proxy.key, "abc-def");
        assert_eq!(proxy.source.resource, "shop");
        assert_eq!(proxy.definition.ports, ["http", "https"]);
        assert_eq!(proxy.definition.acme, config.acme);
        let ProxyKind::Http(http) = &proxy.definition.kind else {
            panic!("an HTTP proxy");
        };
        let vhosts = http
            .vhosts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(vhosts, ["shop.example.com", "www.shop.example.com"]);
        assert!(http.preserve_host, "the app sees the domain of the browser");
        assert_eq!(
            crate::discovery::first_route_servers(&proxy),
            ["http://127.0.0.1:49153/"]
        );
        Ok(())
    }

    #[test]
    fn an_app_proxy_with_multiple_targets_sets_load_balancing() -> anyhow::Result<()> {
        let mut shop_spec = spec(&["shop.example.com"]);
        shop_spec.load_balancing = Some(r3v3rs3_api::upstream::LoadBalancing::ClientIpHash);
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![HostServer::from(49153), HostServer::from(49154)],
        };
        let config = PlatformConfig {
            proxy_ports: vec!["http".into()],
            ..Default::default()
        };
        let proxy = app_proxy(&app, &config)?.expect("a proxy");
        assert_eq!(
            crate::discovery::first_route_servers(&proxy),
            ["http://127.0.0.1:49153/", "http://127.0.0.1:49154/"]
        );
        let ProxyKind::Http(http) = &proxy.definition.kind else {
            panic!("an HTTP proxy");
        };
        assert_eq!(
            http.load_balancing,
            r3v3rs3_api::upstream::LoadBalancing::ClientIpHash
        );
        assert!(http.health_check.is_active());
        assert_eq!(http.circuit_breaker.failure_ratio, 50);
        Ok(())
    }

    #[test]
    fn an_app_proxy_preserves_server_weights() -> anyhow::Result<()> {
        let shop_spec = spec(&["shop.example.com"]);
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![
                HostServer::new(49153, 10),
                HostServer::new(49154, 5),
                HostServer::new(49155, 1),
            ],
        };
        let proxy = app_proxy(&app, &PlatformConfig::default())?.expect("a proxy");
        let ProxyKind::Http(http) = &proxy.definition.kind else {
            panic!("an HTTP proxy");
        };
        let weights = http.routes[0]
            .servers
            .iter()
            .map(|s| s.weight)
            .collect::<Vec<_>>();
        assert_eq!(weights, vec![10, 5, 1]);
        Ok(())
    }

    #[test]
    fn an_app_proxy_configures_active_health_check() -> anyhow::Result<()> {
        let mut shop_spec = spec(&["shop.example.com"]);
        shop_spec.health_check_path = Some("/status".into());
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let proxy = app_proxy(&app, &PlatformConfig::default())?.expect("a proxy");
        let ProxyKind::Http(http) = &proxy.definition.kind else {
            panic!("an HTTP proxy");
        };
        assert!(http.health_check.is_active());
        assert_eq!(http.health_check.path, "/status");
        Ok(())
    }

    #[test]
    fn the_ports_of_the_app_win_over_the_proxy_ports_of_the_config() -> anyhow::Result<()> {
        let mut app_spec = spec(&["shop.example.com"]);
        app_spec.ports = vec!["https".into()];
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &app_spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let config = PlatformConfig {
            proxy_ports: vec!["http".into()],
            ..Default::default()
        };
        let proxy = app_proxy(&app, &config)?.expect("a proxy");
        assert_eq!(proxy.definition.ports, ["https"]);
        Ok(())
    }

    #[test]
    fn an_app_without_domains_gets_no_proxy() -> anyhow::Result<()> {
        let spec = spec(&[]);
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &spec,
            host_ports: vec![HostServer::from(49153)],
        };
        assert!(app_proxy(&app, &PlatformConfig::default())?.is_none());
        Ok(())
    }

    #[test]
    fn a_container_name_joins_the_app_and_the_deployment() -> anyhow::Result<()> {
        let name = container_name("abc-def".parse()?, "ghj-klm".parse()?)?;
        assert_eq!(name.as_str(), "r3v3rs3-abc-def-ghj-klm");
        Ok(())
    }

    #[test]
    fn app_proxy_enforces_default_frame_protection() -> anyhow::Result<()> {
        let mut shop_spec = spec(&["shop.example.com"]);
        shop_spec.frame_protection = true;
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let config = PlatformConfig::default();
        let proxy = app_proxy(&app, &config)?.expect("a proxy");
        let ProxyKind::Http(http) = &proxy.definition.kind else {
            panic!("an HTTP proxy");
        };
        assert_eq!(http.headers, HeaderRules::default_frame_protection());

        let mut shop_spec2 = spec(&["shop.example.com"]);
        shop_spec2.frame_protection = false;
        let app2 = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec2,
            host_ports: vec![HostServer::from(49153)],
        };
        let proxy2 = app_proxy(&app2, &config)?.expect("a proxy");
        let ProxyKind::Http(http2) = &proxy2.definition.kind else {
            panic!("an HTTP proxy");
        };
        assert_eq!(http2.headers, HeaderRules::default());
        Ok(())
    }

    /// The HTTP settings of the proxy of a running app with `spec`.
    fn running_http(spec: &AppSpec) -> anyhow::Result<HttpProxy> {
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let proxy = app_proxy(&app, &PlatformConfig::default())?.context("a proxy")?;
        match proxy.definition.kind {
            ProxyKind::Http(http) => Ok(*http),
            other => anyhow::bail!("not an HTTP proxy: {other:?}"),
        }
    }

    /// The requirement: an app compresses by default, because an upstream server such as nginx
    /// with `gzip_proxied off` does not compress a request that carries the `Via` header of the
    /// proxy. An app that turns compression off gets the responses of its server unchanged.
    #[test]
    fn an_app_proxy_compresses_unless_the_app_turned_it_off() -> anyhow::Result<()> {
        let on = running_http(&spec(&["shop.example.com"]))?;
        assert_eq!(
            on.compression.algorithms,
            [
                CompressionAlgorithm::Zstd,
                CompressionAlgorithm::Brotli,
                CompressionAlgorithm::Gzip
            ]
        );
        assert!(on.compression.compresses_type("text/html; charset=utf-8"));
        let off = AppSpec {
            compression: false,
            ..spec(&["shop.example.com"])
        };
        assert!(running_http(&off)?.compression.is_disabled());
        Ok(())
    }

    /// The requirement: the other domains of an app redirect to its main domain, so the proxy
    /// carries the main domain and still serves every domain (for their certificates), whether
    /// the app runs or is stopped.
    #[test]
    fn an_app_proxy_redirects_to_the_main_domain_of_the_app() -> anyhow::Result<()> {
        let mut shop_spec = spec(&["shop.example.com", "www.shop.example.com"]);
        shop_spec.canonical_domain = Some("shop.example.com".parse()?);
        let app = LiveApp {
            id: "abc-def".parse()?,
            name: "shop",
            spec: &shop_spec,
            host_ports: vec![HostServer::from(49153)],
        };
        let config = PlatformConfig::default();
        let running = app_proxy(&app, &config)?.expect("a proxy");
        let stopped = stopped_app_proxy(app.id, "shop", &shop_spec, &config).expect("a proxy");
        for proxy in [running, stopped] {
            let ProxyKind::Http(http) = &proxy.definition.kind else {
                panic!("an HTTP proxy");
            };
            let main = http.canonical_domain.as_ref().map(ToString::to_string);
            assert_eq!(main.as_deref(), Some("shop.example.com"));
            let vhosts = http
                .vhosts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            assert_eq!(vhosts, ["shop.example.com", "www.shop.example.com"]);
            http.validate_canonical_domain()?;
        }
        Ok(())
    }
}
