//! The request counts and the durations of the admin API, by method, route and status class.
//!
//! The route label is the route template of the router (`/api/apps/{id}`), never the path of the
//! request, and an unknown method is one label. So a client cannot create series, and no ID or
//! secret of a path reaches the metrics.

use crate::stats::HISTOGRAM_BUCKETS;
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const STATUS_CLASSES: [&str; 5] = ["1xx", "2xx", "3xx", "4xx", "5xx"];

#[derive(Default, Clone)]
struct RouteStats {
    statuses: [u64; STATUS_CLASSES.len()],
    buckets: [u64; HISTOGRAM_BUCKETS.len()],
    sum_micros: u64,
    count: u64,
}

static ROUTES: Mutex<BTreeMap<(&'static str, String), RouteStats>> = Mutex::new(BTreeMap::new());

/// The label of a request method. A client can send any token as the method, so every method
/// that the API does not use shares one label.
fn method_label(method: &Method) -> &'static str {
    const KNOWN: [(Method, &str); 7] = [
        (Method::GET, "GET"),
        (Method::POST, "POST"),
        (Method::PUT, "PUT"),
        (Method::PATCH, "PATCH"),
        (Method::DELETE, "DELETE"),
        (Method::HEAD, "HEAD"),
        (Method::OPTIONS, "OPTIONS"),
    ];
    KNOWN
        .iter()
        .find(|(known, _)| known == method)
        .map_or("other", |(_, label)| label)
}

fn status_class(status: StatusCode) -> usize {
    let class = usize::from(status.as_u16() / 100).clamp(1, STATUS_CLASSES.len());
    class - 1
}

fn observe(method: &'static str, route: String, status: StatusCode, duration: Duration) {
    let seconds = duration.as_secs_f64();
    let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
    let mut routes = ROUTES.lock().unwrap_or_else(PoisonError::into_inner);
    let stats = routes.entry((method, route)).or_default();
    stats.statuses[status_class(status)] += 1;
    for (bucket, limit) in stats.buckets.iter_mut().zip(HISTOGRAM_BUCKETS) {
        if seconds <= limit {
            *bucket += 1;
        }
    }
    stats.sum_micros = stats.sum_micros.saturating_add(micros);
    stats.count += 1;
}

/// Counts a request that matched a route, and the time until its response starts. A request
/// that matched no route (a file of the WebUI, an unknown path) is not counted.
pub(super) async fn record(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned());
    let method = method_label(req.method());
    let start = Instant::now();
    let res = next.run(req).await;
    if let Some(route) = route {
        observe(method, route, res.status(), start.elapsed());
    }
    res
}

fn format_counts(out: &mut String, method: &str, route: &str, stats: &RouteStats) {
    for (class, count) in STATUS_CLASSES.iter().zip(stats.statuses) {
        if count > 0 {
            out.push_str(&format!(
                "r3v3rs3_admin_requests_total{{method=\"{method}\",route=\"{route}\",status=\"{class}\"}} {count}\n"
            ));
        }
    }
}

fn format_durations(out: &mut String, method: &str, route: &str, stats: &RouteStats) {
    let name = "r3v3rs3_admin_request_duration_seconds";
    let labels = format!("method=\"{method}\",route=\"{route}\"");
    for (limit, count) in HISTOGRAM_BUCKETS.iter().zip(stats.buckets) {
        out.push_str(&format!(
            "{name}_bucket{{{labels},le=\"{limit}\"}} {count}\n"
        ));
    }
    let count = stats.count;
    let sum = Duration::from_micros(stats.sum_micros).as_secs_f64();
    out.push_str(&format!("{name}_bucket{{{labels},le=\"+Inf\"}} {count}\n"));
    out.push_str(&format!("{name}_sum{{{labels}}} {sum:.6}\n"));
    out.push_str(&format!("{name}_count{{{labels}}} {count}\n"));
}

/// Writes the two metric families in the Prometheus text format. The series tell what every
/// account does in the API, so an account with a proxy list (`all` false) gets none.
pub(super) fn format(out: &mut String, all: bool) {
    let routes = match all {
        true => ROUTES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        false => BTreeMap::new(),
    };
    out.push_str("# HELP r3v3rs3_admin_requests_total The requests of the admin API by method, route template and status class.\n");
    out.push_str("# TYPE r3v3rs3_admin_requests_total counter\n");
    for ((method, route), stats) in &routes {
        format_counts(
            out,
            method,
            &super::metrics::escape_label_value(route),
            stats,
        );
    }
    out.push_str("# HELP r3v3rs3_admin_request_duration_seconds The time until an admin API response starts, in seconds.\n");
    out.push_str("# TYPE r3v3rs3_admin_request_duration_seconds histogram\n");
    for ((method, route), stats) in &routes {
        format_durations(
            out,
            method,
            &super::metrics::escape_label_value(route),
            stats,
        );
    }
}
