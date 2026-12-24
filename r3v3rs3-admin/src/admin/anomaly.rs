//! Prometheus and runtime anomaly detection engine and admin API handlers.

use super::{AppError, AppState};
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::config::file::write_atomic;
use crate::stats;
use anyhow::Context as _;
use axum::{Extension, extract::State, response::Json};
use r3v3rs3_api::anomaly::{
    AnomalyAlert, AnomalyAlertRules, AnomalyKind, AnomalySeverity, SystemAnomaliesSnapshot,
};
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::webhook::WebhookEvent;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::info;

const COOLDOWN_DURATION: Duration = Duration::from_secs(300);
const RECENT_MAX_CAPACITY: usize = 50;

static ANOMALY_STATE: OnceLock<AnomalyMonitorState> = OnceLock::new();

pub struct AnomalyMonitorState {
    config_dir: PathBuf,
    rules: Mutex<AnomalyAlertRules>,
    /// Held while the rules are saved, so the file and the memory end with the same rules.
    saving: tokio::sync::Mutex<()>,
    active_anomalies: Mutex<Vec<AnomalyAlert>>,
    recent_anomalies: Mutex<VecDeque<AnomalyAlert>>,
    cooldowns: Mutex<HashMap<AnomalyKind, Instant>>,
    prev_stats: Mutex<Option<(u64, u64, Instant)>>,
    /// The metrics of the last evaluation cycle.
    last_metrics: Mutex<RealtimeMetrics>,
}

impl AnomalyMonitorState {
    pub fn new(config_dir: PathBuf) -> Self {
        let rules_path = config_dir.join("anomaly_rules.json");
        let rules = if rules_path.exists() {
            std::fs::read(&rules_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<AnomalyAlertRules>(&bytes).ok())
                .unwrap_or_default()
        } else {
            AnomalyAlertRules::default()
        };

        Self {
            config_dir,
            rules: Mutex::new(rules),
            saving: tokio::sync::Mutex::default(),
            active_anomalies: Mutex::new(Vec::new()),
            recent_anomalies: Mutex::new(VecDeque::new()),
            cooldowns: Mutex::new(HashMap::new()),
            prev_stats: Mutex::new(None),
            last_metrics: Mutex::default(),
        }
    }

    pub fn get_rules(&self) -> AnomalyAlertRules {
        *self.rules.lock().unwrap()
    }

    /// Writes the rules to the disk and then applies them, so a rule that a restart would lose is
    /// never reported as saved.
    pub async fn save_rules(&self, new_rules: AnomalyAlertRules) -> Result<(), AppError> {
        new_rules.validate()?;
        let bytes = serde_json::to_vec_pretty(&new_rules).map_err(anyhow::Error::from)?;
        let _saving = self.saving.lock().await;
        write_atomic(&self.config_dir.join("anomaly_rules.json"), bytes)
            .await
            .context("cannot save the anomaly alert rules")?;
        *self.rules.lock().unwrap() = new_rules;
        Ok(())
    }

    pub fn dismiss_all(&self) {
        self.active_anomalies.lock().unwrap().clear();
    }

    /// Measures the time since the last sample. Only the evaluation cycle calls it, because each
    /// call starts a new time window. `counted_at` is the time up to which the totals count. A
    /// worker reports its totals less often than a cycle runs, so the rates stay when no newer
    /// totals came.
    fn sample(&self, total_reqs: u64, total_5xx: u64, counted_at: Instant) -> RealtimeMetrics {
        let (_, _, p99) = stats::latency_quantiles();
        let previous = self
            .prev_stats
            .lock()
            .unwrap()
            .replace((total_reqs, total_5xx, counted_at));
        let (current_rps, error_rate_5xx_percent) =
            if previous.is_some_and(|(_, _, previous)| previous == counted_at) {
                let last = self.last_metrics();
                (last.current_rps, last.error_rate_5xx_percent)
            } else {
                rates_since(previous, total_reqs, total_5xx, counted_at)
            };
        let metrics = RealtimeMetrics {
            p99_latency_ms: p99 * 1000.0,
            error_rate_5xx_percent,
            current_rps,
            event_loop_lag_ms: crate::system_metrics::event_loop_lag_micros() as f64 / 1000.0,
        };
        *self.last_metrics.lock().unwrap() = metrics;
        metrics
    }

    fn last_metrics(&self) -> RealtimeMetrics {
        *self.last_metrics.lock().unwrap()
    }
}

pub fn get_or_init_state(config_dir: &Path) -> &'static AnomalyMonitorState {
    ANOMALY_STATE.get_or_init(|| AnomalyMonitorState::new(config_dir.to_path_buf()))
}

/// Spawns the anomaly detection ticker if not already running.
pub fn ensure_anomaly_monitor_running(state: AppState, config_dir: PathBuf) {
    let _ = get_or_init_state(&config_dir);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            interval.tick().await;
            run_evaluation_cycle(&state, &config_dir).await;
        }
    });
}

async fn run_evaluation_cycle(state: &AppState, config_dir: &Path) {
    let monitor = get_or_init_state(config_dir);
    let counted_at = stats::counted_at();
    let statuses = stats::snapshot_http_statuses();
    let total_reqs = statuses.iter().map(|(_, count)| count).sum();
    let total_5xx = statuses
        .iter()
        .find(|(class, _)| *class == "5xx")
        .map_or(0, |(_, count)| *count);
    // The snapshot shows the metrics also while the alerts are off.
    let metrics = monitor.sample(total_reqs, total_5xx, counted_at);

    let rules = monitor.get_rules();
    if !rules.enabled {
        monitor.active_anomalies.lock().unwrap().clear();
        return;
    }

    let detected = detect_anomalies(&rules, &metrics);

    update_active_and_recent_anomalies(monitor, detected, state).await;
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct RealtimeMetrics {
    p99_latency_ms: f64,
    error_rate_5xx_percent: f64,
    current_rps: f64,
    event_loop_lag_ms: f64,
}

/// The requests per second and the percentage of 5xx answers since the previous sample.
fn rates_since(
    previous: Option<(u64, u64, Instant)>,
    total_reqs: u64,
    total_5xx: u64,
    now: Instant,
) -> (f64, f64) {
    let Some((prev_reqs, prev_5xx, prev_time)) = previous else {
        return (0.0, 0.0);
    };
    let elapsed = now.duration_since(prev_time).as_secs_f64().max(0.1);
    let delta_reqs = total_reqs.saturating_sub(prev_reqs);
    let delta_5xx = total_5xx.saturating_sub(prev_5xx);

    let rps = delta_reqs as f64 / elapsed;
    let err_pct = if delta_reqs >= 5 {
        (delta_5xx as f64 / delta_reqs as f64) * 100.0
    } else {
        0.0
    };
    (rps, err_pct)
}

fn detect_anomalies(rules: &AnomalyAlertRules, m: &RealtimeMetrics) -> Vec<AnomalyAlert> {
    let now_ts = crate::clock::unix_ms() as i64;
    let mut alerts = Vec::new();

    if let Some(a) = check_latency_anomaly(rules, m.p99_latency_ms, now_ts) {
        alerts.push(a);
    }
    if let Some(a) = check_error_rate_anomaly(rules, m.error_rate_5xx_percent, now_ts) {
        alerts.push(a);
    }
    if let Some(a) = check_traffic_spike_anomaly(rules, m.current_rps, now_ts) {
        alerts.push(a);
    }
    if let Some(a) = check_event_loop_lag_anomaly(rules, m.event_loop_lag_ms, now_ts) {
        alerts.push(a);
    }

    alerts
}

fn check_latency_anomaly(
    rules: &AnomalyAlertRules,
    p99_ms: f64,
    now_ts: i64,
) -> Option<AnomalyAlert> {
    let max = rules.max_p99_latency_ms? as f64;
    if p99_ms > max {
        Some(AnomalyAlert {
            id: format!("latency-{now_ts}"),
            kind: AnomalyKind::HighLatency,
            severity: AnomalySeverity::Critical,
            summary: format!("High P99 latency anomaly: {p99_ms:.1} ms (threshold: {max:.0} ms)"),
            current_value: p99_ms,
            threshold_value: max,
            unit: "ms".to_string(),
            triggered_at: now_ts,
        })
    } else {
        None
    }
}

fn check_error_rate_anomaly(
    rules: &AnomalyAlertRules,
    err_pct: f64,
    now_ts: i64,
) -> Option<AnomalyAlert> {
    let max = rules.max_5xx_percent? as f64;
    if err_pct > max {
        Some(AnomalyAlert {
            id: format!("error-5xx-{now_ts}"),
            kind: AnomalyKind::HighErrorRate,
            severity: AnomalySeverity::Critical,
            summary: format!("High 5xx error rate: {err_pct:.1}% (threshold: {max:.0}%)"),
            current_value: err_pct,
            threshold_value: max,
            unit: "%".to_string(),
            triggered_at: now_ts,
        })
    } else {
        None
    }
}

fn check_traffic_spike_anomaly(
    rules: &AnomalyAlertRules,
    rps: f64,
    now_ts: i64,
) -> Option<AnomalyAlert> {
    let max = rules.max_request_rate_rps? as f64;
    if rps > max {
        Some(AnomalyAlert {
            id: format!("spike-{now_ts}"),
            kind: AnomalyKind::TrafficSpike,
            severity: AnomalySeverity::Warning,
            summary: format!("Traffic spike detected: {rps:.1} RPS (threshold: {max:.0} RPS)"),
            current_value: rps,
            threshold_value: max,
            unit: "RPS".to_string(),
            triggered_at: now_ts,
        })
    } else {
        None
    }
}

fn check_event_loop_lag_anomaly(
    rules: &AnomalyAlertRules,
    lag_ms: f64,
    now_ts: i64,
) -> Option<AnomalyAlert> {
    let max = rules.max_event_loop_lag_ms? as f64;
    if lag_ms > max {
        Some(AnomalyAlert {
            id: format!("lag-{now_ts}"),
            kind: AnomalyKind::EventLoopLag,
            severity: AnomalySeverity::Critical,
            summary: format!("Tokio event loop lag: {lag_ms:.1} ms (threshold: {max:.0} ms)"),
            current_value: lag_ms,
            threshold_value: max,
            unit: "ms".to_string(),
            triggered_at: now_ts,
        })
    } else {
        None
    }
}

async fn update_active_and_recent_anomalies(
    monitor: &AnomalyMonitorState,
    detected: Vec<AnomalyAlert>,
    state: &AppState,
) {
    {
        let mut active = monitor.active_anomalies.lock().unwrap();
        *active = detected.clone();
    }

    let mut to_dispatch = Vec::new();
    {
        let mut cooldowns = monitor.cooldowns.lock().unwrap();
        let mut recent = monitor.recent_anomalies.lock().unwrap();
        let now = Instant::now();

        for alert in &detected {
            let should_notify = if let Some(&last) = cooldowns.get(&alert.kind)
                && now.duration_since(last) < COOLDOWN_DURATION
            {
                false
            } else {
                cooldowns.insert(alert.kind, now);
                true
            };

            if should_notify {
                if recent.len() >= RECENT_MAX_CAPACITY {
                    recent.pop_back();
                }
                recent.push_front(alert.clone());
                to_dispatch.push(alert.clone());
            }
        }
    }

    for alert in to_dispatch {
        dispatch_anomaly_webhook(state, &alert).await;
    }
}

async fn dispatch_anomaly_webhook(state: &AppState, alert: &AnomalyAlert) {
    let event = match alert.kind {
        AnomalyKind::HighLatency => WebhookEvent::SystemHighLatency,
        AnomalyKind::HighErrorRate => WebhookEvent::SystemHighErrorRate,
        AnomalyKind::TrafficSpike => WebhookEvent::SystemTrafficSpike,
        AnomalyKind::EventLoopLag => WebhookEvent::SystemEventLoopLag,
    };

    let payload = serde_json::json!({
        "anomaly_id": alert.id,
        "kind": alert.kind.as_str(),
        "severity": format!("{:?}", alert.severity).to_lowercase(),
        "summary": alert.summary,
        "current_value": alert.current_value,
        "threshold_value": alert.threshold_value,
        "unit": alert.unit,
        "triggered_at": alert.triggered_at,
    });

    info!(kind = alert.kind.as_str(), summary = %alert.summary, "dispatching anomaly alert webhook");

    let platform_handle = state.data.lock().await.platform.clone();
    if let Ok(platform) = platform_handle.get() {
        platform
            .dispatch_webhook_event(event, alert.summary.clone(), payload)
            .await;
    }
}

/// Retrieves the current system anomaly detection snapshot and live metrics.
#[utoipa::path(
    get,
    path = "",
    tag = "system",
    operation_id = "get_system_anomalies",
    responses(
        (status = 200, description = "Current anomaly detection snapshot.", body = SystemAnomaliesSnapshot),
        (status = 401, description = "Unauthorized.")
    )
)]
pub async fn get_snapshot(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<SystemAnomaliesSnapshot>, AppError> {
    caller.authorize(Permission::Read).map_err(AppError::from)?;

    let config_dir = {
        let data = state.data.lock().await;
        data.app_info.config_path.clone()
    };
    let monitor = get_or_init_state(&config_dir);
    let rules = monitor.get_rules();
    let metrics = monitor.last_metrics();
    let active = monitor.active_anomalies.lock().unwrap().clone();
    let recent = monitor
        .recent_anomalies
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect();

    Ok(Json(SystemAnomaliesSnapshot {
        rules,
        active_anomalies: active,
        recent_anomalies: recent,
        p99_latency_ms: metrics.p99_latency_ms,
        error_rate_5xx_percent: metrics.error_rate_5xx_percent,
        current_rps: metrics.current_rps,
        event_loop_lag_ms: metrics.event_loop_lag_ms,
    }))
}

/// Retrieves current anomaly detection alert rules.
#[utoipa::path(
    get,
    path = "/rules",
    tag = "system",
    operation_id = "get_anomaly_rules",
    responses(
        (status = 200, description = "Current anomaly alert rules.", body = AnomalyAlertRules),
        (status = 401, description = "Unauthorized.")
    )
)]
pub async fn get_rules(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<AnomalyAlertRules>, AppError> {
    caller.authorize(Permission::Read).map_err(AppError::from)?;
    let config_dir = {
        let data = state.data.lock().await;
        data.app_info.config_path.clone()
    };
    let monitor = get_or_init_state(&config_dir);
    Ok(Json(monitor.get_rules()))
}

/// Updates anomaly detection alert rules.
#[utoipa::path(
    put,
    path = "/rules",
    tag = "system",
    operation_id = "update_anomaly_rules",
    request_body = AnomalyAlertRules,
    responses(
        (status = 200, description = "Anomaly alert rules updated.", body = AnomalyAlertRules),
        (status = 400, description = "Invalid anomaly alert rules."),
        (status = 401, description = "Unauthorized.")
    )
)]
pub async fn update_rules(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Json(rules): Json<AnomalyAlertRules>,
) -> Result<Json<AnomalyAlertRules>, AppError> {
    caller.authorize(Permission::Edit).map_err(AppError::from)?;
    let config_dir = {
        let data = state.data.lock().await;
        data.app_info.config_path.clone()
    };
    let monitor = get_or_init_state(&config_dir);
    monitor.save_rules(rules).await?;

    let record = AuditRecord::new(AuditAction::UpdateAnomalyRules).summary(format!(
        "Updated anomaly alert rules (enabled: {})",
        rules.enabled
    ));
    state
        .record_audit(&caller.username, caller.client, record)
        .await;

    Ok(Json(rules))
}

/// Dismisses all active anomaly alerts.
#[utoipa::path(
    post,
    path = "/dismiss",
    tag = "system",
    operation_id = "dismiss_anomalies",
    responses(
        (status = 200, description = "Active anomalies dismissed."),
        (status = 401, description = "Unauthorized.")
    )
)]
pub async fn dismiss(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
) -> Result<StatusCodeJson, AppError> {
    caller.authorize(Permission::Edit).map_err(AppError::from)?;
    let config_dir = {
        let data = state.data.lock().await;
        data.app_info.config_path.clone()
    };
    let monitor = get_or_init_state(&config_dir);
    monitor.dismiss_all();
    Ok(StatusCodeJson)
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct StatusCodeJson;

impl axum::response::IntoResponse for StatusCodeJson {
    fn into_response(self) -> axum::response::Response {
        axum::http::StatusCode::OK.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source: GET is a safe method (RFC 9110 section 9.2.1), so a reader of the snapshot must not
    /// change what the monitor measures. 300 requests with 30 errors in 10 seconds are 30 requests
    /// per second and 10 percent.
    #[test]
    fn a_reader_does_not_change_the_measured_window() {
        let monitor = AnomalyMonitorState::new(std::env::temp_dir().join("r3-anomaly-window"));
        let start = Instant::now();
        let window = Duration::from_secs(10);
        monitor.sample(0, 0, start);
        let first = monitor.sample(100, 0, start + window);
        assert_eq!(first.current_rps, 10.0);

        for _ in 0..3 {
            assert_eq!(monitor.last_metrics(), first);
        }

        let second = monitor.sample(400, 30, start + 2 * window);
        assert_eq!(second.current_rps, 30.0);
        assert_eq!(second.error_rate_5xx_percent, 10.0);
        assert_eq!(monitor.last_metrics(), second);
    }

    /// Requirement: the monitor measures the traffic that a worker serves. The worker reports every
    /// 15 seconds and a cycle runs every 10 seconds, so 150 requests with 15 errors between two
    /// reports are 10 requests per second and 10 percent, also in the cycle without a new report.
    #[test]
    fn a_cycle_without_a_new_worker_report_keeps_the_rates() {
        let monitor = AnomalyMonitorState::new(std::env::temp_dir().join("r3-anomaly-worker"));
        let first_report = Instant::now();
        let second_report = first_report + Duration::from_secs(15);
        monitor.sample(0, 0, first_report);
        for _ in 0..2 {
            let metrics = monitor.sample(150, 15, second_report);
            assert_eq!(metrics.current_rps, 10.0);
            assert_eq!(metrics.error_rate_5xx_percent, 10.0);
        }
    }

    /// The requirement: rules that do not reach the disk are lost at the next start, so the save
    /// fails and the old rules stay. A file in the place of the config directory refuses the write.
    #[tokio::test]
    async fn rules_that_cannot_be_written_are_not_applied() {
        let dir = std::env::temp_dir().join(format!("r3-anomaly-save-{}", std::process::id()));
        std::fs::write(&dir, b"a file").unwrap();
        let monitor = AnomalyMonitorState::new(dir.clone());
        let before = monitor.get_rules();
        let mut changed = before;
        changed.enabled = !before.enabled;

        let refused = monitor.save_rules(changed).await;
        assert!(matches!(refused, Err(AppError::Anyhow(_))));
        assert_eq!(monitor.get_rules(), before);

        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(monitor.save_rules(changed).await.is_ok());
        assert_eq!(monitor.get_rules(), changed);
        let restarted = AnomalyMonitorState::new(dir.clone()).get_rules();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(restarted, changed);
    }
}
