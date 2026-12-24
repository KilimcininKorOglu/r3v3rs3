//! The proxy counters that the worker processes report. A worker serves the ports and counts in its
//! own process, and the master adds these counters to its own, so the metrics and the anomaly
//! monitor see the traffic that the workers serve.

use serde_derive::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// The metric that counts what runs now. It ends with its process, unlike a counter.
pub const OPEN_CONNECTIONS_METRIC: &str = "r3v3rs3_open_connections";

/// The proxy counters of one process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessCounters {
    /// The counters without a label, by the name of their metric.
    pub totals: BTreeMap<String, u64>,
    pub upstream_errors: BTreeMap<String, u64>,
    pub http_statuses: BTreeMap<String, u64>,
    pub resources: BTreeMap<String, u64>,
    /// The counters of each route, by the proxy and the path of the route.
    pub routes: BTreeMap<String, BTreeMap<String, RouteCounts>>,
    pub requests: Durations,
    pub tls_handshakes: Durations,
}

/// The counters of one route.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteCounts {
    pub requests: u64,
    pub upstream_errors: u64,
    pub durations: Durations,
}

/// A histogram of durations with the last samples.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Durations {
    pub buckets: Vec<u64>,
    pub sum_micros: u64,
    pub count: u64,
    pub samples: Vec<u32>,
}

impl Durations {
    fn add(&mut self, other: &Self) {
        if self.buckets.len() < other.buckets.len() {
            self.buckets.resize(other.buckets.len(), 0);
        }
        for (own, count) in self.buckets.iter_mut().zip(&other.buckets) {
            *own = own.saturating_add(*count);
        }
        self.sum_micros = self.sum_micros.saturating_add(other.sum_micros);
        self.count = self.count.saturating_add(other.count);
        self.samples.extend(&other.samples);
    }
}

impl RouteCounts {
    fn add(&mut self, other: &Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.upstream_errors = self.upstream_errors.saturating_add(other.upstream_errors);
        self.durations.add(&other.durations);
    }
}

fn add_counts(own: &mut BTreeMap<String, u64>, other: &BTreeMap<String, u64>) {
    for (name, count) in other {
        let total = own.entry(name.clone()).or_default();
        *total = total.saturating_add(*count);
    }
}

impl ProcessCounters {
    pub fn add(&mut self, other: &Self) {
        add_counts(&mut self.totals, &other.totals);
        add_counts(&mut self.upstream_errors, &other.upstream_errors);
        add_counts(&mut self.http_statuses, &other.http_statuses);
        add_counts(&mut self.resources, &other.resources);
        for (proxy, routes) in &other.routes {
            let own = self.routes.entry(proxy.clone()).or_default();
            for (route, counts) in routes {
                own.entry(route.clone()).or_default().add(counts);
            }
        }
        self.requests.add(&other.requests);
        self.tls_handshakes.add(&other.tls_handshakes);
    }
}

#[derive(Default)]
struct Workers {
    /// The counters of the workers that ended. A counter never goes back when a worker restarts.
    ended: ProcessCounters,
    /// The last report of each worker, by its process id.
    running: BTreeMap<u32, ProcessCounters>,
    reported_at: Option<Instant>,
}

impl Workers {
    fn report(&mut self, pid: u32, counters: ProcessCounters, at: Instant) {
        self.running.insert(pid, counters);
        self.reported_at = Some(at);
    }

    fn end(&mut self, pid: u32) {
        let Some(mut counters) = self.running.remove(&pid) else {
            return;
        };
        counters.totals.remove(OPEN_CONNECTIONS_METRIC);
        counters.requests.samples.clear();
        counters.tls_handshakes.samples.clear();
        self.ended.add(&counters);
    }

    fn total(&self) -> ProcessCounters {
        let mut total = self.ended.clone();
        for counters in self.running.values() {
            total.add(counters);
        }
        total
    }
}

static WORKERS: LazyLock<Mutex<Workers>> = LazyLock::new(Mutex::default);

fn workers() -> MutexGuard<'static, Workers> {
    WORKERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces the counters of the worker with this process id by its new report.
pub fn report(pid: u32, counters: ProcessCounters) {
    workers().report(pid, counters, Instant::now());
}

/// Keeps the counters of a worker that ended, without its open connections and its samples.
pub fn end(pid: u32) {
    workers().end(pid);
}

/// The sum of the counters of all workers.
pub fn total() -> ProcessCounters {
    workers().total()
}

/// When a worker reported last. `None` when no worker reported.
pub fn reported_at() -> Option<Instant> {
    workers().reported_at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(requests: u64, open: u64) -> ProcessCounters {
        let route = RouteCounts {
            requests,
            upstream_errors: 1,
            durations: Durations {
                buckets: vec![0, requests],
                sum_micros: 10 * requests,
                count: requests,
                samples: vec![10],
            },
        };
        ProcessCounters {
            totals: BTreeMap::from([
                ("requests".to_string(), requests),
                (OPEN_CONNECTIONS_METRIC.to_string(), open),
            ]),
            requests: route.durations.clone(),
            routes: BTreeMap::from([(
                "proxy".to_string(),
                BTreeMap::from([("/".to_string(), route)]),
            )]),
            ..Default::default()
        }
    }

    /// Source: a Prometheus counter only goes up (Prometheus documentation, metric types), so the
    /// requests of a worker that ended still count. Its connections ended with it.
    #[test]
    fn a_restarted_worker_does_not_take_the_counters_back() {
        let mut workers = Workers::default();
        let now = Instant::now();
        workers.report(1, counters(5, 2), now);
        // A report holds the totals since the start of the worker, so it replaces the last one.
        workers.report(1, counters(7, 3), now);
        assert_eq!(workers.total().totals["requests"], 7);

        workers.end(1);
        workers.report(2, counters(4, 1), now);
        let total = workers.total();
        assert_eq!(total.totals["requests"], 11);
        assert_eq!(total.totals[OPEN_CONNECTIONS_METRIC], 1);
        let route = &total.routes["proxy"]["/"];
        assert_eq!((route.requests, route.upstream_errors), (11, 2));
        assert_eq!(total.requests.buckets, [0, 11]);
        assert_eq!((total.requests.count, total.requests.sum_micros), (11, 110));
        assert_eq!(total.requests.samples, [10]);
    }
}
