//! Certificate Transparency (CT) log monitor and rogue certificate detection engine.

use super::{AppError, AppState};
use crate::config::file::write_atomic;
use crate::server::rpc::acme::GetAcmeList;
use crate::server::rpc::certs::GetCertList;
use anyhow::Context as _;
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::ct::{
    CtAlertStatus, CtEntriesQuery, CtLogEntry, CtMonitorConfig, CtMonitorStatus, parse_crt_sh_entry,
};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::webhook::{WebhookEvent, is_restricted_ip};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_derive::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;
use tracing::{debug, error, warn};

static CT_STATES: Mutex<Option<HashMap<PathBuf, Arc<CtMonitorState>>>> = Mutex::new(None);
const MAX_ENTRIES_CAPACITY: usize = 500;
/// Every account with Read permission sees this text, so the path and the reason are in the log.
const NOT_SAVED: &str = "the results were not saved to the disk, see the server log";
/// A shorter interval of the settings counts as this one, so the public CT log is not queried
/// all the time.
const MIN_CHECK_INTERVAL_SECS: u64 = 300;
/// The time limits of a CT log query.
#[derive(Debug, Clone, Copy)]
struct CtHttpLimits {
    /// The whole query, up to the end of the JSON body.
    total: Duration,
    /// The connection to the CT log server, which fails fast when the server is unreachable.
    connect: Duration,
}

/// crt.sh needed 20.29 s for one query when measured from a test host, so the limit leaves
/// room for a slow answer and its large JSON body.
const CT_LIMITS: CtHttpLimits = CtHttpLimits {
    total: Duration::from_secs(120),
    connect: Duration::from_secs(10),
};

/// The longest JSON body of a CT log answer in bytes. Four queries run at the same time and
/// each body is parsed in memory, so a log server must not be able to send a body without an end.
const MAX_CT_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct CtPersistedData {
    config: CtMonitorConfig,
    entries: Vec<CtLogEntry>,
    last_check_at: Option<i64>,
}

pub struct CtMonitorState {
    config_dir: PathBuf,
    config: Mutex<CtMonitorConfig>,
    entries: Mutex<Vec<CtLogEntry>>,
    /// Held while the state is saved, so the file and the memory end with the same state.
    saving: tokio::sync::Mutex<()>,
    status: Mutex<CtMonitorStatus>,
    /// The one permit of the running check. A check that ends early gives it back too.
    check_permit: Semaphore,
}

impl CtMonitorState {
    pub fn new(config_dir: PathBuf) -> Self {
        let file_path = config_dir.join("ct_monitor.json");
        let (config, entries, last_check_at) = load_persisted_data(&file_path);
        let active_rogues = count_active_rogues(&entries);
        let domains = config.monitored_domains.clone();
        let total_count = entries.len();

        let status = CtMonitorStatus {
            enabled: config.enabled,
            last_check_at,
            next_check_at: None,
            monitored_domains: domains,
            total_entries_count: total_count,
            active_rogue_alerts_count: active_rogues,
            last_check_status: "idle".to_string(),
            last_error: None,
        };

        Self {
            config_dir,
            config: Mutex::new(config),
            entries: Mutex::new(entries),
            saving: tokio::sync::Mutex::default(),
            status: Mutex::new(status),
            check_permit: Semaphore::new(1),
        }
    }

    pub fn get_config(&self) -> CtMonitorConfig {
        self.config.lock().unwrap().clone()
    }

    /// Writes the settings to the disk and then applies them, so a setting that a restart would
    /// lose is never reported as saved.
    pub async fn save_config(&self, new_config: CtMonitorConfig) -> Result<(), AppError> {
        new_config.validate()?;
        let _saving = self.saving.lock().await;
        let entries = self.entries.lock().unwrap().clone();
        self.write_to_disk(new_config.clone(), entries).await?;

        let mut st = self.status.lock().unwrap();
        st.enabled = new_config.enabled;
        st.monitored_domains = new_config.monitored_domains.clone();
        drop(st);
        *self.config.lock().unwrap() = new_config;
        Ok(())
    }

    pub fn get_status(&self) -> CtMonitorStatus {
        let mut st = self.status.lock().unwrap().clone();
        let entries = self.entries.lock().unwrap();
        st.active_rogue_alerts_count = count_active_rogues(&entries);
        st.total_entries_count = entries.len();
        if self.check_permit.available_permits() == 0 {
            st.last_check_status = "checking".to_string();
        }
        st
    }

    pub fn list_entries(&self, query: CtEntriesQuery) -> Vec<CtLogEntry> {
        let entries = self.entries.lock().unwrap();
        let domain_filter = query.domain.as_deref().map(|d| d.to_lowercase());
        let rogue_only = query.rogue_only.unwrap_or(false);
        let limit = query.limit.unwrap_or(100).min(MAX_ENTRIES_CAPACITY);

        entries
            .iter()
            .filter(|e| filter_entry(e, domain_filter.as_deref(), rogue_only))
            .take(limit)
            .cloned()
            .collect()
    }

    /// Writes the new state of the alert to the disk and then applies it. A check can add entries
    /// during the write, so only the state of this entry changes in the memory.
    pub async fn dismiss_alert(
        &self,
        id: &str,
        status: Option<CtAlertStatus>,
    ) -> Result<(), AppError> {
        let status = status.unwrap_or(CtAlertStatus::Dismissed);
        let _saving = self.saving.lock().await;
        let mut entries = self.entries.lock().unwrap().clone();
        set_entry_status(&mut entries, id, status)?;
        self.write_to_disk(self.get_config(), entries).await?;
        set_entry_status(&mut self.entries.lock().unwrap(), id, status)?;
        Ok(())
    }

    /// Queries the CT log and returns the number of new rogue certificates. Only one check runs at
    /// a time; a second one gets [`Error::CtCheckRunning`].
    pub async fn run_check(
        &self,
        state: &AppState,
        specific_domain: Option<&str>,
    ) -> Result<usize, Error> {
        let _permit = self
            .check_permit
            .try_acquire()
            .map_err(|_| Error::CtCheckRunning)?;
        let config = self.get_config();
        let domains = collect_target_domains(state, &config, specific_domain).await;
        if domains.is_empty() {
            return Ok(0);
        }

        let client = build_http_client().map_err(|reason| Error::CtCheckFailed { reason })?;

        let mut newly_discovered_rogues = Vec::new();
        let mut fetch_errors = Vec::new();

        for (domain, result) in fetch_all_domains(&client, &domains, &config).await {
            match result {
                Ok(found) => {
                    let mut rogues = self.integrate_entries(found);
                    newly_discovered_rogues.append(&mut rogues);
                }
                Err(err) => {
                    warn!(domain = %domain, error = %err, "failed to query CT log for domain");
                    fetch_errors.push(format!("{domain}: {err}"));
                }
            }
        }

        let now_unix = current_unix_timestamp();
        self.finalize_status(now_unix, &fetch_errors);
        if specific_domain.is_none() {
            self.finish_full_check(now_unix, &config, domains);
        }

        let new_rogues = newly_discovered_rogues.len();
        // The entries are known from now on, so no later check reports them again. A task of its
        // own sends the alerts also when the caller of this check leaves.
        let state = state.clone();
        tokio::spawn(async move {
            dispatch_rogue_notifications(&state, &newly_discovered_rogues).await;
            if !fetch_errors.is_empty() && newly_discovered_rogues.is_empty() {
                dispatch_failure_notification(&state, &fetch_errors.join(", ")).await;
            }
        });
        self.save_check_results().await;

        Ok(new_rogues)
    }

    /// Writes the results of a check to the disk. The results stay in use when that fails, so the
    /// status tells that the next start loses them.
    async fn save_check_results(&self) {
        let _saving = self.saving.lock().await;
        let entries = self.entries.lock().unwrap().clone();
        let Err(err) = self.write_to_disk(self.get_config(), entries).await else {
            return;
        };
        error!("{err:#}");
        let mut st = self.status.lock().unwrap();
        st.last_check_status = "partial_error".to_string();
        let failures = [st.last_error.take(), Some(NOT_SAVED.to_string())];
        st.last_error = Some(
            failures
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; "),
        );
    }

    fn integrate_entries(&self, found: Vec<CtLogEntry>) -> Vec<CtLogEntry> {
        let mut entries = self.entries.lock().unwrap();
        let mut new_rogues = Vec::new();
        let existing_map: HashMap<String, CtAlertStatus> =
            entries.iter().map(|e| (e.id.clone(), e.status)).collect();

        for mut item in found {
            if let Some(&prev_status) = existing_map.get(&item.id) {
                item.status = prev_status;
            } else if item.is_rogue && item.status == CtAlertStatus::Investigating {
                new_rogues.push(item.clone());
            }
            if !entries.iter().any(|e| e.id == item.id) {
                entries.insert(0, item);
            }
        }

        if entries.len() > MAX_ENTRIES_CAPACITY {
            entries.truncate(MAX_ENTRIES_CAPACITY);
        }
        new_rogues
    }

    /// Records the checked domains and the time of the next scheduled check. A check of one domain
    /// does not get here, because it leaves the other domains unchecked.
    fn finish_full_check(&self, now: i64, config: &CtMonitorConfig, domains: Vec<String>) {
        let mut st = self.status.lock().unwrap();
        let interval = config.check_interval_secs.max(MIN_CHECK_INTERVAL_SECS);
        st.next_check_at = Some(now.saturating_add_unsigned(interval));
        st.monitored_domains = domains;
    }

    fn finalize_status(&self, now: i64, errors: &[String]) {
        let mut st = self.status.lock().unwrap();
        st.last_check_at = Some(now);
        if errors.is_empty() {
            st.last_check_status = "ok".to_string();
            st.last_error = None;
        } else {
            st.last_check_status = "partial_error".to_string();
            st.last_error = Some(errors.join("; "));
        }
    }

    /// The caller holds `saving`, so an older state never replaces a newer one.
    async fn write_to_disk(
        &self,
        config: CtMonitorConfig,
        entries: Vec<CtLogEntry>,
    ) -> anyhow::Result<()> {
        let data = CtPersistedData {
            config,
            entries,
            last_check_at: self.status.lock().unwrap().last_check_at,
        };
        let bytes = serde_json::to_vec_pretty(&data)?;
        write_atomic(&self.config_dir.join("ct_monitor.json"), bytes)
            .await
            .context("cannot save the state of the Certificate Transparency monitor")
    }
}

fn set_entry_status(
    entries: &mut [CtLogEntry],
    id: &str,
    status: CtAlertStatus,
) -> Result<(), Error> {
    let entry = entries
        .iter_mut()
        .find(|e| e.id == id)
        .ok_or_else(|| Error::CtEntryNotFound { id: id.to_string() })?;
    entry.status = status;
    Ok(())
}

fn wildcard_base_matches(wildcard_name: &str, other: &str) -> bool {
    if let Some(base) = wildcard_name.strip_prefix("*.") {
        other == base || other.ends_with(&format!(".{base}"))
    } else {
        false
    }
}

fn domain_matches(candidate: &str, target: &str) -> bool {
    let cand = candidate.trim().to_lowercase();
    let tgt = target.trim().to_lowercase();
    if cand.is_empty() || tgt.is_empty() {
        return false;
    }
    cand == tgt
        || cand.ends_with(&format!(".{tgt}"))
        || wildcard_base_matches(&cand, &tgt)
        || wildcard_base_matches(&tgt, &cand)
}

fn entry_matches_domain(entry: &CtLogEntry, domain: &str) -> bool {
    domain_matches(&entry.domain, domain)
        || domain_matches(&entry.common_name, domain)
        || entry.san.iter().any(|s| domain_matches(s, domain))
}

fn filter_entry(entry: &CtLogEntry, domain_filter: Option<&str>, rogue_only: bool) -> bool {
    if rogue_only && (!entry.is_rogue || entry.status == CtAlertStatus::Dismissed) {
        return false;
    }
    if let Some(domain) = domain_filter
        && !entry_matches_domain(entry, domain)
    {
        return false;
    }
    true
}

fn count_active_rogues(entries: &[CtLogEntry]) -> usize {
    entries
        .iter()
        .filter(|e| e.is_rogue && e.status != CtAlertStatus::Dismissed)
        .count()
}

fn load_persisted_data(file_path: &Path) -> (CtMonitorConfig, Vec<CtLogEntry>, Option<i64>) {
    if !file_path.exists() {
        return (CtMonitorConfig::default(), Vec::new(), None);
    }
    let Ok(bytes) = std::fs::read(file_path) else {
        return (CtMonitorConfig::default(), Vec::new(), None);
    };
    let Ok(data) = serde_json::from_slice::<CtPersistedData>(&bytes) else {
        return (CtMonitorConfig::default(), Vec::new(), None);
    };
    (data.config, data.entries, data.last_check_at)
}

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn build_http_client() -> Result<reqwest::Client, String> {
    build_http_client_with(CT_LIMITS)
}

/// Builds the client of the CT log queries. A redirect or a proxy of the environment would
/// connect to an address that the URL check did not see, so the client uses neither, and it
/// connects only to public addresses of the host name.
fn build_http_client_with(limits: CtHttpLimits) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(limits.total)
        .connect_timeout(limits.connect)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(PublicResolver)
        .user_agent("r3v3rs3-ct-monitor/1.0")
        .build()
        .map_err(|e| e.to_string())
}

/// Resolves the host name of the CT log with the resolver of the system.
struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((name.as_str(), 0)).await?;
            public_addrs(addrs.collect())
        })
    }
}

/// Refuses a DNS answer that leads into the network of the server, so a public host name
/// cannot point a query at a loopback, private, link-local or cloud metadata address.
fn public_addrs(addrs: Vec<SocketAddr>) -> Result<Addrs, Box<dyn std::error::Error + Send + Sync>> {
    if addrs.iter().any(|addr| is_restricted_ip(addr.ip())) {
        return Err("the host name of the CT log leads into the network of the server".into());
    }
    Ok(Box::new(addrs.into_iter()))
}

/// Reads the body of an answer up to `limit` bytes. A longer body is an error, not a cut one,
/// because half a JSON list would hide certificates.
async fn read_ct_body(mut res: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("read error: {e}"))? {
        if body.len() + chunk.len() > limit {
            return Err(format!("the answer is longer than {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn collect_target_domains(
    state: &AppState,
    config: &CtMonitorConfig,
    specific: Option<&str>,
) -> Vec<String> {
    if let Some(d) = specific {
        let trimmed = d.trim().to_string();
        return if trimmed.is_empty() {
            vec![]
        } else {
            vec![trimmed]
        };
    }

    let mut set = HashSet::new();
    for d in &config.monitored_domains {
        let t = d.trim().to_string();
        if !t.is_empty() {
            set.insert(t);
        }
    }

    if config.auto_discover_domains {
        discover_active_domains(state, &mut set).await;
    }

    set.into_iter().collect()
}

async fn discover_active_domains(state: &AppState, set: &mut HashSet<String>) {
    let dummy_caller = crate::accounts::Caller {
        username: "system".to_string(),
        role: Role::Admin,
        proxies: None,
        client: None,
    };
    if let Ok(certs) = state.call(&dummy_caller, GetCertList).await {
        for c in certs.iter() {
            for san in &c.san {
                add_domain_if_valid(set, &san.to_string());
            }
        }
    }
    if let Ok(acmes) = state.call(&dummy_caller, GetAcmeList).await {
        for a in acmes.iter() {
            for id in &a.identifiers {
                add_domain_if_valid(set, id);
            }
        }
    }
}

fn add_domain_if_valid(set: &mut HashSet<String>, domain: &str) {
    let clean = domain.trim().trim_start_matches("*.").to_string();
    // A certificate can name an IP address, which no CT log query takes.
    if clean.contains('.') && r3v3rs3_api::ct::is_dns_name(&clean) {
        set.insert(clean);
    }
}

/// The CT log queries that run at the same time. A query may take up to `CT_LIMITS.total`, so
/// one query after the other would hold a check of many domains for many minutes.
const PARALLEL_CT_QUERIES: usize = 4;

/// Queries the CT log for every domain, `PARALLEL_CT_QUERIES` at a time.
async fn fetch_all_domains(
    client: &reqwest::Client,
    domains: &[String],
    config: &CtMonitorConfig,
) -> Vec<(String, Result<Vec<CtLogEntry>, String>)> {
    use futures::StreamExt;
    let queries = domains.iter().cloned().map(|domain| {
        let (client, config) = (client.clone(), config.clone());
        async move {
            let result = fetch_entries_for_domain(&client, &domain, &config).await;
            (domain, result)
        }
    });
    futures::stream::iter(queries)
        .buffer_unordered(PARALLEL_CT_QUERIES)
        .collect()
        .await
}

async fn fetch_entries_for_domain(
    client: &reqwest::Client,
    domain: &str,
    config: &CtMonitorConfig,
) -> Result<Vec<CtLogEntry>, String> {
    let template = config
        .ct_api_url
        .as_deref()
        .unwrap_or("https://crt.sh/?q={domain}&output=json");
    let url = r3v3rs3_api::ct::ct_query_url(template, domain).map_err(|e| e.to_string())?;

    let res = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request error: {e}"))?;

    if !res.status().is_success() {
        return Err(format!("http status {}", res.status()));
    }

    let body = read_ct_body(res, MAX_CT_BODY).await?;
    let json_val: serde_json::Value =
        serde_json::from_slice(&body).map_err(|e| format!("json parse error: {e}"))?;

    let arr = json_val
        .as_array()
        .ok_or_else(|| "response is not an array".to_string())?;

    let entries: Vec<CtLogEntry> = arr
        .iter()
        .filter_map(|item| {
            parse_crt_sh_entry(
                item,
                domain,
                &config.allowed_issuers,
                config.alert_on_unknown_issuer,
            )
        })
        .collect();

    Ok(entries)
}

async fn dispatch_rogue_notifications(state: &AppState, rogues: &[CtLogEntry]) {
    if rogues.is_empty() {
        return;
    }
    let platform_handle = state.data.lock().await.platform.clone();
    let Ok(platform) = platform_handle.get() else {
        return;
    };

    for rogue in rogues {
        let summary = format!(
            "Rogue or suspicious certificate detected for {}: issuer {}",
            rogue.domain, rogue.issuer_name
        );
        let payload = serde_json::json!({
            "id": rogue.id,
            "domain": rogue.domain,
            "issuer_name": rogue.issuer_name,
            "common_name": rogue.common_name,
            "san": rogue.san,
            "serial_number": rogue.serial_number,
            "logged_at": rogue.logged_at,
            "not_before": rogue.not_before,
            "not_after": rogue.not_after,
            "rogue_reason": rogue.rogue_reason,
            "status": "investigating",
        });
        platform
            .dispatch_webhook_event(WebhookEvent::CertRogueDetected, summary, payload)
            .await;
    }
}

async fn dispatch_failure_notification(state: &AppState, reason: &str) {
    let platform_handle = state.data.lock().await.platform.clone();
    let Ok(platform) = platform_handle.get() else {
        return;
    };
    let summary = format!("Certificate Transparency log check failed: {reason}");
    let payload = serde_json::json!({
        "reason": reason,
    });
    platform
        .dispatch_webhook_event(WebhookEvent::CertCtCheckFailed, summary, payload)
        .await;
}

pub fn get_or_init_state(config_dir: &Path) -> Arc<CtMonitorState> {
    let mut guard = CT_STATES.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(state) = map.get(config_dir) {
        state.clone()
    } else {
        let state = Arc::new(CtMonitorState::new(config_dir.to_path_buf()));
        map.insert(config_dir.to_path_buf(), state.clone());
        state
    }
}

/// Spawns the background monitor loop if not already running.
pub fn ensure_ct_monitor_running(state: AppState, config_dir: PathBuf) {
    let _ = get_or_init_state(&config_dir);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            check_scheduled_tick(&state, &config_dir).await;
        }
    });
}

async fn check_scheduled_tick(state: &AppState, config_dir: &Path) {
    let monitor = get_or_init_state(config_dir);
    let config = monitor.get_config();
    if !config.enabled {
        return;
    }

    let status = monitor.get_status();
    let now = current_unix_timestamp();
    let should_run = match status.next_check_at {
        Some(next) => now >= next,
        None => true,
    };

    if should_run && let Err(err) = monitor.run_check(state, None).await {
        debug!(error = %err, "the scheduled CT check did not run; the next tick tries again");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A CT log server that answers `[]` after `delay`, on a local port.
    async fn slow_ct_log(delay: Duration) -> CtMonitorConfig {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        r3v3rs3_api::ct::allow_local_ct_urls_for_tests();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0u8; 1024];
                    let _ = stream.read(&mut request).await;
                    tokio::time::sleep(delay).await;
                    let response = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n[]";
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        CtMonitorConfig {
            ct_api_url: Some(format!("http://127.0.0.1:{port}/?q={{domain}}")),
            ..Default::default()
        }
    }

    /// A local server that sends `response` to every request and counts the requests.
    async fn answering(response: String) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let response = response.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 1024];
                    let _ = stream.read(&mut request).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        (port, hits)
    }

    fn json_answer(body: &str) -> String {
        let length = body.len();
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}"
        )
    }

    /// The attack: the CT log address passes the URL check and then redirects the query to an
    /// address inside the network of the server.
    /// Source: OWASP Server-Side Request Forgery Prevention, do not follow redirects.
    #[tokio::test]
    async fn a_ct_query_follows_no_redirect() {
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        r3v3rs3_api::ct::allow_local_ct_urls_for_tests();
        let (internal, hits) = answering(json_answer("[]")).await;
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{internal}/\r\ncontent-length: 0\r\n\r\n"
        );
        let (port, _) = answering(redirect).await;
        let config = CtMonitorConfig {
            ct_api_url: Some(format!("http://127.0.0.1:{port}/?q={{domain}}")),
            ..Default::default()
        };
        let client = build_http_client().unwrap();
        let result = fetch_entries_for_domain(&client, "example.com", &config).await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The attack: the host name of the CT log address resolves to an address of the server
    /// itself. The query must not reach it, also when the URL check is off for the tests.
    #[tokio::test]
    async fn a_ct_query_connects_to_no_name_inside_the_network_of_the_server() {
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        r3v3rs3_api::ct::allow_local_ct_urls_for_tests();
        let (port, hits) = answering(json_answer("[]")).await;
        let config = CtMonitorConfig {
            ct_api_url: Some(format!("http://localhost:{port}/?q={{domain}}")),
            ..Default::default()
        };
        let client = build_http_client().unwrap();
        let result = fetch_entries_for_domain(&client, "example.com", &config).await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The attack: a CT log server sends a body without an end, and four queries hold four such
    /// bodies in memory. A body within the limit is read whole.
    #[tokio::test]
    async fn a_ct_answer_longer_than_the_limit_is_refused() {
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        let body = format!("[{}]", " ".repeat(4094));
        let (port, _) = answering(json_answer(&body)).await;
        let client = build_http_client().unwrap();
        let get = || client.get(format!("http://127.0.0.1:{port}/")).send();
        let whole = read_ct_body(get().await.unwrap(), 4096).await;
        assert_eq!(whole.map(|read| read.len()), Ok(4096));
        let refused = read_ct_body(get().await.unwrap(), 4095).await;
        assert!(refused.is_err(), "{refused:?}");
    }

    /// The attack: a public host name of the CT log whose DNS record holds an address inside
    /// the network of the server (DNS rebinding).
    #[test]
    fn a_ct_log_name_that_leads_into_the_network_of_the_server_is_refused() {
        let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let answer = public_addrs(vec![public]).map(|addrs| addrs.collect::<Vec<_>>());
        assert_eq!(answer.map_err(|err| err.to_string()), Ok(vec![public]));
        for internal in [
            "127.0.0.1:443",
            "10.0.0.7:443",
            "169.254.169.254:443",
            "[::1]:443",
            "[::ffff:192.168.1.1]:443",
        ] {
            let answer = public_addrs(vec![public, internal.parse().unwrap()]);
            assert!(answer.is_err(), "{internal}");
        }
    }

    /// A query may take up to the 120 s limit, so the domains of one check must not wait for
    /// each other: four domains of a log that answers in 400 ms end well before 4 × 400 ms.
    #[tokio::test]
    async fn the_domains_of_a_check_are_queried_at_the_same_time() {
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        let delay = Duration::from_millis(400);
        let config = slow_ct_log(delay).await;
        let client = build_http_client().unwrap();
        let domains: Vec<String> = [
            "a.example.com",
            "b.example.com",
            "c.example.com",
            "d.example.com",
        ]
        .map(String::from)
        .to_vec();
        let started = Instant::now();
        let results = fetch_all_domains(&client, &domains, &config).await;
        assert!(started.elapsed() < delay * 2, "{:?}", started.elapsed());
        assert_eq!(results.len(), 4);
        assert!(results.iter().all(|(_, result)| result == &Ok(Vec::new())));
    }

    /// crt.sh answered a query in 20.29 s when measured from a test host, so the limit of a
    /// query must be longer than that, and the client must apply the limit it is given.
    #[tokio::test]
    async fn a_ct_query_waits_for_a_slow_log_within_its_limit() {
        // The server installs the provider at start; another test may have installed it already.
        let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
        assert!(CT_LIMITS.total > Duration::from_millis(20_290));
        let slow = Duration::from_millis(300);
        let patient = CtHttpLimits {
            total: Duration::from_secs(5),
            connect: Duration::from_secs(1),
        };
        let client = build_http_client_with(patient).unwrap();
        let config = slow_ct_log(slow).await;
        let entries = fetch_entries_for_domain(&client, "example.com", &config).await;
        assert_eq!(entries, Ok(Vec::new()));

        let hasty = CtHttpLimits {
            total: Duration::from_millis(100),
            connect: Duration::from_secs(1),
        };
        let client = build_http_client_with(hasty).unwrap();
        let config = slow_ct_log(slow).await;
        assert!(
            fetch_entries_for_domain(&client, "example.com", &config)
                .await
                .is_err()
        );
    }

    /// The API documents a shortest interval of 300 seconds. A shorter one queries the public CT
    /// log every minute, and so does a value that overflows the time of the next check.
    #[test]
    fn the_next_check_keeps_the_shortest_interval() {
        let now = 1_700_000_000;
        for (interval, earliest) in [(0, 300), (299, 300), (7200, 7200), (u64::MAX, 7200)] {
            let monitor = CtMonitorState::new(std::env::temp_dir().join("r3-ct-interval"));
            let config = CtMonitorConfig {
                check_interval_secs: interval,
                ..Default::default()
            };
            monitor.finish_full_check(now, &config, Vec::new());
            let next = monitor.get_status().next_check_at.unwrap();
            assert!(next >= now + earliest, "{interval}: {next}");
        }
    }

    /// The requirement: a setting or a dismissed alert that does not reach the disk is lost at the
    /// next start, so the save fails and the old state stays. The results of a check stay in use,
    /// and the status tells that they are not saved. A file in the place of the config directory
    /// refuses the write.
    #[tokio::test]
    async fn a_state_that_cannot_be_written_is_not_reported_as_saved() {
        let dir = std::env::temp_dir().join(format!("r3-ct-save-{}", std::process::id()));
        std::fs::write(&dir, b"a file").unwrap();
        let monitor = CtMonitorState::new(dir.clone());
        let entry = CtLogEntry {
            id: "1".into(),
            domain: "example.com".into(),
            issuer_name: "CN=Unknown CA".into(),
            common_name: "example.com".into(),
            san: Vec::new(),
            serial_number: "01".into(),
            logged_at: None,
            not_before: None,
            not_after: None,
            is_rogue: true,
            rogue_reason: None,
            status: CtAlertStatus::Investigating,
        };
        assert_eq!(monitor.integrate_entries(vec![entry]).len(), 1);
        let before = monitor.get_config();
        let changed = CtMonitorConfig {
            enabled: !before.enabled,
            ..before.clone()
        };
        let state_of =
            |monitor: &CtMonitorState| monitor.list_entries(CtEntriesQuery::default())[0].status;

        let refused = monitor.save_config(changed.clone()).await;
        assert!(matches!(refused, Err(AppError::Anyhow(_))));
        assert_eq!(monitor.get_config(), before);
        assert_eq!(monitor.get_status().enabled, before.enabled);
        let refused = monitor.dismiss_alert("1", None).await;
        assert!(matches!(refused, Err(AppError::Anyhow(_))));
        assert_eq!(state_of(&monitor), CtAlertStatus::Investigating);
        monitor.save_check_results().await;
        assert_eq!(monitor.get_status().last_error.as_deref(), Some(NOT_SAVED));
        assert_eq!(state_of(&monitor), CtAlertStatus::Investigating);

        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(monitor.save_config(changed.clone()).await.is_ok());
        assert!(monitor.dismiss_alert("1", None).await.is_ok());
        let restarted = CtMonitorState::new(dir.clone());
        std::fs::remove_dir_all(&dir).unwrap();
        for monitor in [&monitor, &restarted] {
            assert_eq!(monitor.get_config(), changed);
            assert_eq!(state_of(monitor), CtAlertStatus::Dismissed);
        }
    }

    #[test]
    fn test_domain_matches() {
        assert!(domain_matches("example.com", "example.com"));
        assert!(domain_matches("api.example.com", "example.com"));
        assert!(domain_matches("*.example.com", "example.com"));
        assert!(domain_matches("*.example.com", "api.example.com"));

        assert!(!domain_matches("attacker-example.com", "example.com"));
        assert!(!domain_matches("myexample.com", "example.com"));
        assert!(!domain_matches("notexample.com", "example.com"));
        assert!(!domain_matches("example.com.attacker.com", "example.com"));
    }
}
