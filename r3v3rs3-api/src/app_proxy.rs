//! The proxy settings of a platform app that the app settings do not hold, such as the IP filter
//! and the authentication. The server stores them with the app and puts them on the generated
//! proxy each time the platform publishes it.

use crate::cache::CacheConfig;
use crate::client_ip::ClientIpConfig;
use crate::error::Error;
use crate::header_rules::{HeaderRule, HeaderRules};
use crate::id::ShortId;
use crate::policy::{AuthPolicy, ConcurrencyLimit, IpFilter, RateLimit};
use crate::priority::StreamPriorityConfig;
use crate::proxy::{CustomErrorPage, HttpProxy, MaintenanceConfig, Proxy, ProxyKind};
use crate::redirect::RedirectRule;
use crate::upstream::{CircuitBreaker, HealthCheck, RetryPolicy};
use serde_derive::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::time::Duration;

/// The settings that differ from the generated proxy of the app. A setting without a value follows
/// the generated proxy.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppProxySettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_insecure: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<ClientIpConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_filter: Option<IpFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency_limit: Option<ConcurrencyLimit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_list: Option<ShortId>,
    /// The header rules without the rules of the generated proxy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<HeaderRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h2c: Option<bool>,
    #[serde(
        with = "crate::duration::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub connect_timeout: Option<Duration>,
    pub health_check: AppHealthCheckSettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub circuit_breaker: Option<CircuitBreaker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_body_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirects: Option<Vec<RedirectRule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<MaintenanceConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_page_theme: Option<ShortId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_pages: Option<Vec<CustomErrorPage>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hide_branding: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_priority: Option<StreamPriorityConfig>,
}

/// The health check settings that do not come from the app. The path does.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppHealthCheckSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_fails: Option<u32>,
    #[serde(
        with = "crate::duration::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub fail_timeout: Option<Duration>,
    #[serde(
        with = "crate::duration::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub interval: Option<Duration>,
    #[serde(
        with = "crate::duration::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
}

impl AppHealthCheckSettings {
    fn apply(&self, check: &mut HealthCheck) {
        put(&self.max_fails, &mut check.max_fails);
        put(&self.fail_timeout, &mut check.fail_timeout);
        put(&self.interval, &mut check.interval);
        put(&self.timeout, &mut check.timeout);
    }

    fn changed(&self, from: &Change<'_>) -> Self {
        let check = |http: &HttpProxy| http.health_check.clone();
        let (base, shown, new) = (check(from.base), check(from.shown), check(from.new));
        Self {
            max_fails: pick(
                &self.max_fails,
                &base.max_fails,
                &shown.max_fails,
                &new.max_fails,
            ),
            fail_timeout: pick(
                &self.fail_timeout,
                &base.fail_timeout,
                &shown.fail_timeout,
                &new.fail_timeout,
            ),
            interval: pick(
                &self.interval,
                &base.interval,
                &shown.interval,
                &new.interval,
            ),
            timeout: pick(&self.timeout, &base.timeout, &shown.timeout, &new.timeout),
        }
    }
}

/// The proxies of one update: the generated proxy, the proxy that the caller saw and the proxy
/// that the caller sends.
struct Change<'a> {
    base: &'a HttpProxy,
    shown: &'a HttpProxy,
    new: &'a HttpProxy,
}

impl AppProxySettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Puts the settings on the generated proxy of the app.
    pub fn apply(&self, generated: &mut ProxyKind) {
        if let ProxyKind::Http(http) = generated {
            self.apply_http(http);
        }
    }

    /// Names every field of the proxy, so a new field compiles only after it gets its place here.
    /// The fields with `_` come from the app and are read-only in the proxy.
    fn apply_http(&self, http: &mut HttpProxy) {
        let HttpProxy {
            vhosts: _,
            routes: _,
            compression: _,
            client_cert: _,
            load_balancing: _,
            sticky: _,
            canonical_domain: _,
            bot_blocker: _,
            grpc_web: _,
            preserve_host: _,
            upgrade_insecure,
            client_ip,
            ip_filter,
            rate_limit,
            concurrency_limit,
            auth,
            access_list,
            headers,
            cache,
            h2c,
            timeouts,
            health_check,
            circuit_breaker,
            retry,
            max_body_size,
            redirects,
            maintenance,
            error_page_theme,
            error_pages,
            hide_branding,
            stream_priority,
        } = http;
        put(&self.upgrade_insecure, upgrade_insecure);
        put(&self.client_ip, client_ip);
        put(&self.ip_filter, ip_filter);
        put(&self.rate_limit, rate_limit);
        put(&self.concurrency_limit, concurrency_limit);
        put(&self.auth, auth);
        put(&self.access_list.map(Some), access_list);
        put_headers(&self.headers, headers);
        put(&self.cache, cache);
        put(&self.h2c, h2c);
        put(&self.connect_timeout, &mut timeouts.connect);
        self.health_check.apply(health_check);
        put(&self.circuit_breaker, circuit_breaker);
        put(&self.retry, retry);
        put(&self.max_body_size, max_body_size);
        put(&self.redirects, redirects);
        // The maintenance mode of a stopped app always wins: it has no server that could answer.
        if !maintenance.enabled {
            put(&self.maintenance, maintenance);
        }
        put(&self.error_page_theme.map(Some), error_page_theme);
        put(&self.error_pages, error_pages);
        put(&self.hide_branding, hide_branding);
        put(&self.stream_priority, stream_priority);
    }

    /// The settings after an update of the app proxy. `base` is the generated proxy, `shown` the
    /// proxy with the present settings and `new` the proxy of the update. A setting that the update
    /// does not change stays as it is, so it keeps following the generated proxy. Refuses a change
    /// of a field that comes from the app.
    pub fn updated(&self, base: &ProxyKind, shown: &Proxy, new: &Proxy) -> Result<Self, Error> {
        let (ProxyKind::Http(base_http), ProxyKind::Http(shown_http), ProxyKind::Http(new_http)) =
            (base, &shown.kind, &new.kind)
        else {
            return Err(locked("protocol"));
        };
        let settings = self.changed(&Change {
            base: base_http,
            shown: shown_http,
            new: new_http,
        });
        let mut expected = Proxy {
            kind: base.clone(),
            ..shown.clone()
        };
        settings.apply(&mut expected.kind);
        match changed_field(&expected, new) {
            Some(field) => Err(locked(&field)),
            None => Ok(settings),
        }
    }

    fn changed(&self, from: &Change<'_>) -> Self {
        let Change { base, shown, new } = from;
        macro_rules! picked {
            ($field:ident) => {
                pick(&self.$field, &base.$field, &shown.$field, &new.$field)
            };
        }
        macro_rules! picked_id {
            ($field:ident) => {
                pick(
                    &self.$field.map(Some),
                    &base.$field,
                    &shown.$field,
                    &new.$field,
                )
                .flatten()
            };
        }
        Self {
            upgrade_insecure: picked!(upgrade_insecure),
            client_ip: picked!(client_ip),
            ip_filter: picked!(ip_filter),
            rate_limit: picked!(rate_limit),
            concurrency_limit: picked!(concurrency_limit),
            auth: picked!(auth),
            access_list: picked_id!(access_list),
            headers: pick_headers(&self.headers, from),
            cache: picked!(cache),
            h2c: picked!(h2c),
            connect_timeout: pick(
                &self.connect_timeout,
                &base.timeouts.connect,
                &shown.timeouts.connect,
                &new.timeouts.connect,
            ),
            health_check: self.health_check.changed(from),
            circuit_breaker: picked!(circuit_breaker),
            retry: picked!(retry),
            max_body_size: picked!(max_body_size),
            redirects: picked!(redirects),
            maintenance: pick_maintenance(&self.maintenance, from),
            error_page_theme: picked_id!(error_page_theme),
            error_pages: picked!(error_pages),
            hide_branding: picked!(hide_branding),
            stream_priority: picked!(stream_priority),
        }
    }
}

/// Copies the fields that come from the app from `shown` to `edited`. An edit form uses it, because
/// a form does not hold every value of a generated proxy, such as the routes of a stopped app.
pub fn copy_app_fields(shown: &Proxy, edited: &mut Proxy) {
    edited.active = shown.active;
    edited.name.clone_from(&shown.name);
    edited.ports.clone_from(&shown.ports);
    if let (ProxyKind::Http(shown), ProxyKind::Http(edited)) = (&shown.kind, &mut edited.kind) {
        copy_app_http_fields(shown, edited);
    }
}

/// The part of [`copy_app_fields`] for the HTTP settings.
pub fn copy_app_http_fields(shown: &HttpProxy, edited: &mut HttpProxy) {
    edited.vhosts.clone_from(&shown.vhosts);
    edited.routes.clone_from(&shown.routes);
    edited.compression.clone_from(&shown.compression);
    edited.client_cert = shown.client_cert;
    edited.load_balancing = shown.load_balancing;
    edited.sticky.clone_from(&shown.sticky);
    edited.canonical_domain.clone_from(&shown.canonical_domain);
    edited.bot_blocker = shown.bot_blocker;
    edited.grpc_web = shown.grpc_web;
    edited.preserve_host = shown.preserve_host;
    edited.timeouts.request = shown.timeouts.request;
    edited
        .health_check
        .path
        .clone_from(&shown.health_check.path);
    edited
        .health_check
        .grpc_service
        .clone_from(&shown.health_check.grpc_service);
}

fn locked(field: &str) -> Error {
    Error::AppProxyFieldLocked {
        field: field.into(),
    }
}

fn put<T: Clone>(value: &Option<T>, target: &mut T) {
    if let Some(value) = value {
        target.clone_from(value);
    }
}

fn pick<T: PartialEq + Clone>(stored: &Option<T>, base: &T, shown: &T, new: &T) -> Option<T> {
    if new == shown {
        stored.clone()
    } else if new == base {
        None
    } else {
        Some(new.clone())
    }
}

/// The forced maintenance mode of a stopped app is never stored, or the app would stay in
/// maintenance mode after its start.
fn pick_maintenance(
    stored: &Option<MaintenanceConfig>,
    from: &Change<'_>,
) -> Option<MaintenanceConfig> {
    if from.base.maintenance.enabled {
        return stored.clone();
    }
    pick(
        stored,
        &from.base.maintenance,
        &from.shown.maintenance,
        &from.new.maintenance,
    )
}

fn pick_headers(stored: &Option<HeaderRules>, from: &Change<'_>) -> Option<HeaderRules> {
    if from.new.headers == from.shown.headers {
        return stored.clone();
    }
    let rules = HeaderRules {
        request: without(&from.new.headers.request, &from.base.headers.request),
        response: without(&from.new.headers.response, &from.base.headers.response),
    };
    (!rules.is_empty()).then_some(rules)
}

fn without(rules: &[HeaderRule], base: &[HeaderRule]) -> Vec<HeaderRule> {
    let own = |rule: &&HeaderRule| !base.contains(rule);
    rules.iter().filter(own).cloned().collect()
}

fn put_headers(own: &Option<HeaderRules>, headers: &mut HeaderRules) {
    if let Some(own) = own {
        put_rules(&own.request, &mut headers.request);
        put_rules(&own.response, &mut headers.response);
    }
}

/// An own rule that sets or removes a header replaces the generated rule of the same header.
fn put_rules(own: &[HeaderRule], rules: &mut Vec<HeaderRule>) {
    rules.retain(|rule| !own.iter().any(|other| replaces(other, rule)));
    rules.extend_from_slice(own);
}

fn replaces(own: &HeaderRule, rule: &HeaderRule) -> bool {
    !matches!(own, HeaderRule::Append { .. }) && own.name().eq_ignore_ascii_case(rule.name())
}

/// The name of the first field of `new` that differs from `expected`. The order of the ports and of
/// the header rules does not count, and neither do the server addresses, which every deployment
/// changes.
fn changed_field(expected: &Proxy, new: &Proxy) -> Option<String> {
    let mut new = new.clone();
    if port_set(expected) == port_set(&new) {
        new.ports.clone_from(&expected.ports);
    }
    if let (ProxyKind::Http(expected), ProxyKind::Http(new)) = (&expected.kind, &mut new.kind) {
        for (route, other) in new.routes.iter_mut().zip(&expected.routes) {
            route.servers.clone_from(&other.servers);
        }
        if same_rules(&expected.headers, &new.headers) {
            new.headers.clone_from(&expected.headers);
        }
    }
    if *expected == new {
        return None;
    }
    // Any other difference refuses the update too, even when no field name is found.
    Some(first_difference(&fields(expected), &fields(&new)).unwrap_or_else(|| "proxy".into()))
}

fn port_set(proxy: &Proxy) -> BTreeSet<String> {
    proxy.ports.iter().map(ToString::to_string).collect()
}

fn same_rules(a: &HeaderRules, b: &HeaderRules) -> bool {
    sorted(&a.request) == sorted(&b.request) && sorted(&a.response) == sorted(&b.response)
}

fn sorted(rules: &[HeaderRule]) -> Vec<String> {
    let mut lines: Vec<_> = rules.iter().map(ToString::to_string).collect();
    lines.sort();
    lines
}

fn fields(proxy: &Proxy) -> Map<String, Value> {
    match serde_json::to_value(proxy) {
        Ok(Value::Object(fields)) => fields,
        _ => Map::new(),
    }
}

fn first_difference(a: &Map<String, Value>, b: &Map<String, Value>) -> Option<String> {
    let names: BTreeSet<_> = a.keys().chain(b.keys()).collect();
    let name = names
        .into_iter()
        .find(|name| a.get(*name) != b.get(*name))?;
    let nested = match (a.get(name), b.get(name)) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => first_difference(a, b),
        _ => None,
    };
    Some(match nested {
        Some(nested) => format!("{name}.{nested}"),
        None => name.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(name: &str, value: &str) -> HeaderRule {
        HeaderRule::Set {
            name: name.into(),
            value: value.into(),
        }
    }

    fn proxy(response: Vec<HeaderRule>) -> Proxy {
        let headers = HeaderRules {
            request: Vec::new(),
            response,
        };
        Proxy {
            ports: vec!["port-a".parse().unwrap(), "port-b".parse().unwrap()],
            kind: ProxyKind::Http(Box::new(HttpProxy {
                headers,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn response_rules(settings: &AppProxySettings, mut generated: Proxy) -> Vec<HeaderRule> {
        settings.apply(&mut generated.kind);
        match generated.kind {
            ProxyKind::Http(http) => http.headers.response,
            _ => panic!("not an HTTP proxy"),
        }
    }

    /// The app turns its frame protection on and off. The rules of the user stay in both cases,
    /// and a rule of the user for the same header wins, so the header never has two values.
    #[test]
    fn a_header_rule_of_the_user_stays_when_the_app_changes_its_own_rules() {
        let frame = set("X-Frame-Options", "SAMEORIGIN");
        let (deny, team) = (set("x-frame-options", "DENY"), set("X-Team", "shop"));
        let base = proxy(vec![frame.clone()]);

        let added = proxy(vec![frame.clone(), team.clone()]);
        let settings = AppProxySettings::default()
            .updated(&base.kind, &base, &added)
            .unwrap();
        assert_eq!(
            response_rules(&settings, base.clone()),
            [frame, team.clone()]
        );
        let without_frame = response_rules(&settings, proxy(vec![]));
        assert_eq!(without_frame, std::slice::from_ref(&team));

        let replaced = proxy(vec![deny.clone(), team.clone()]);
        let settings = settings.updated(&base.kind, &added, &replaced).unwrap();
        assert_eq!(
            response_rules(&settings, base),
            [deny.clone(), team.clone()]
        );
        assert_eq!(response_rules(&settings, proxy(vec![])), [deny, team]);
    }

    /// The ports are a set, so a client that sends them in another order changes nothing.
    #[test]
    fn the_order_of_the_ports_is_not_a_change() {
        let base = proxy(vec![]);
        let mut reordered = base.clone();
        reordered.ports.reverse();
        let settings = AppProxySettings::default()
            .updated(&base.kind, &base, &reordered)
            .unwrap();
        assert!(settings.is_empty());
    }
}
