//! Keeps the `inet r3v3rs3` table equal to the ports of the server. The server loop only hands
//! the wanted ports to a background task, so a slow or missing `nft` never holds up the loop.

use crate::firewall::{FirewallRules, render, render_removal, run_nft, ssh_ports};
use r3v3rs3_api::firewall::{FirewallConfig, FirewallStatus, HostPort, Transport};
use r3v3rs3_api::multiaddr::Multiaddr;
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};
use tokio::sync::watch;
use tokio::time::MissedTickBehavior;
use tracing::{error, info};

/// The environment variable that overrides `[firewall] enabled`.
pub const ENABLED_ENV: &str = "R3V3RS3_FIREWALL_ENABLED";

/// How often the warnings about other firewalls are read again while the table is in place, so
/// a firewall that the operator stops or starts shows up without a change of the settings.
const WARNING_REFRESH: Duration = Duration::from_secs(60);

/// The wait before a table that nft refused is applied again. Each further failure doubles
/// the wait, up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// What the task reaches the host through.
struct Host<D, N> {
    /// Reads the warnings about the other firewalls of the host.
    detect: D,
    /// Runs an nft script.
    nft: N,
    refresh_every: Duration,
    retry_first: Duration,
}

/// The next try of a table that nft refused, and the wait that led to it.
type Retry = Option<(tokio::time::Instant, Duration)>;

/// What the table should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    /// No update was asked yet.
    Nothing,
    Apply(Vec<HostPort>),
    /// The firewall was turned off: the table goes.
    Remove,
}

/// The handle of the firewall task.
pub struct FirewallControl {
    wanted: watch::Sender<Wanted>,
    status: Arc<Mutex<FirewallStatus>>,
}

impl FirewallControl {
    /// Starts the task. `ssh_dir` holds `sshd_config`.
    pub fn spawn(ssh_dir: PathBuf) -> Self {
        let (wanted, receiver) = watch::channel(Wanted::Nothing);
        let status = Arc::new(Mutex::new(FirewallStatus::default()));
        let host = Host {
            detect: crate::firewall_conflicts::detect,
            nft: |script: String| async move { run_nft(&script).await },
            refresh_every: WARNING_REFRESH,
            retry_first: RETRY_FIRST,
        };
        tokio::spawn(run(receiver, status.clone(), ssh_dir, host));
        Self { wanted, status }
    }

    /// Asks for the table of `config` and the listening addresses of the ports. `was_enabled`
    /// tells whether the previous config managed the table, so turning it off removes it.
    pub fn update<'a>(
        &self,
        config: &FirewallConfig,
        listens: impl Iterator<Item = &'a Multiaddr>,
        app_ports: &[HostPort],
        was_enabled: bool,
    ) {
        let next = match enabled(config) {
            Ok(true) => Wanted::Apply(wanted_ports(config, listens, app_ports)),
            Ok(false) if was_enabled => Wanted::Remove,
            Ok(false) => return,
            Err(err) => {
                error!(%err, "the firewall setting is invalid");
                self.set_error(err);
                return;
            }
        };
        self.wanted.send_if_modified(|current| {
            let changed = *current != next;
            *current = next;
            changed
        });
    }

    pub fn status(&self) -> FirewallStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn set_error(&self, err: String) {
        if let Ok(mut status) = self.status.lock() {
            status.error = Some(err);
        }
    }
}

/// `[firewall] enabled`, or the value of [`ENABLED_ENV`] when it is set.
pub fn enabled(config: &FirewallConfig) -> Result<bool, String> {
    match std::env::var(ENABLED_ENV) {
        Ok(value) => parse_bool(&value)
            .ok_or_else(|| format!("{ENABLED_ENV} must be true or false, not {value:?}")),
        Err(_) => Ok(config.enabled),
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// The ports that clients outside the host reach: every listening address that is not a
/// loopback address, as TCP or as UDP for UDP and QUIC ports, plus the extra ports and the
/// host ports of the running apps.
pub fn wanted_ports<'a>(
    config: &FirewallConfig,
    listens: impl Iterator<Item = &'a Multiaddr>,
    app_ports: &[HostPort],
) -> Vec<HostPort> {
    let ports = listens.filter_map(|addr| {
        let loopback = addr.ip_addr().is_ok_and(|ip| ip.is_loopback());
        let transport = match addr.is_udp() || addr.is_quic() {
            true => Transport::Udp,
            false => Transport::Tcp,
        };
        let span = addr.port_range().ok()?;
        (!loopback).then_some(HostPort {
            transport,
            first: span.first,
            last: span.last,
        })
    });
    let mut all: Vec<HostPort> = ports
        .chain(config.extra_ports.iter().copied())
        .chain(app_ports.iter().copied())
        .collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// Applies each wanted table, applies a table that nft refused again until it is in place, and
/// reads the warnings again every `refresh_every` while the table is in place.
async fn run<D, F, N, R>(
    mut receiver: watch::Receiver<Wanted>,
    status: Arc<Mutex<FirewallStatus>>,
    ssh_dir: PathBuf,
    host: Host<D, N>,
) where
    D: Fn() -> F,
    F: Future<Output = Vec<String>>,
    N: Fn(String) -> R,
    R: Future<Output = anyhow::Result<()>>,
{
    let mut refresh = tokio::time::interval(host.refresh_every);
    refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut retry: Retry = None;
    loop {
        let last_wait = tokio::select! {
            changed = receiver.changed() => {
                if changed.is_err() {
                    return;
                }
                None
            }
            _ = retry_time(retry) => retry.map(|(_, wait)| wait),
            _ = refresh.tick() => {
                refresh_warnings(&status, &host.detect).await;
                continue;
            }
        };
        // The same wanted ports send no new change, so only a new try brings a refused table
        // into place.
        let wanted = receiver.borrow_and_update().clone();
        let applied = apply(&wanted, &status, &ssh_dir, &host).await;
        retry = next_retry(applied, last_wait, host.retry_first);
    }
}

/// Waits for the next try of a refused table, and forever when no table was refused.
async fn retry_time(retry: Retry) {
    match retry {
        Some((at, _)) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The next try after an update: none when it worked, else after `first`, or after twice the
/// last wait when a retry failed again.
fn next_retry(applied: bool, last_wait: Option<Duration>, first: Duration) -> Retry {
    if applied {
        return None;
    }
    let wait = last_wait.map_or(first, |last| (last * 2).min(RETRY_MAX));
    Some((tokio::time::Instant::now() + wait, wait))
}

/// Puts the wanted table in place. `false` tells that nft refused it.
async fn apply<D, F, N, R>(
    wanted: &Wanted,
    status: &Mutex<FirewallStatus>,
    ssh_dir: &Path,
    host: &Host<D, N>,
) -> bool
where
    D: Fn() -> F,
    F: Future<Output = Vec<String>>,
    N: Fn(String) -> R,
    R: Future<Output = anyhow::Result<()>>,
{
    let (script, enabled, ports) = match wanted {
        Wanted::Nothing => return true,
        Wanted::Remove => (render_removal(), false, Vec::new()),
        Wanted::Apply(ports) => {
            let rules = FirewallRules::new(ports.iter().copied(), &ssh_ports(ssh_dir));
            (render(&rules), true, rules.ports.into_iter().collect())
        }
    };
    let result = (host.nft)(script).await;
    let applied = result.is_ok();
    match &result {
        Ok(()) => info!(enabled, ports = ports.len(), "updated the firewall table"),
        Err(err) => error!(%err, "failed to update the firewall table"),
    }
    let warnings = match enabled {
        true => (host.detect)().await,
        false => Vec::new(),
    };
    if let Ok(mut current) = status.lock() {
        *current = next_status(&current, enabled, ports, result);
        current.warnings = warnings;
    }
    applied
}

/// Reads the warnings again while the status says the table is in place.
async fn refresh_warnings<D, F>(status: &Mutex<FirewallStatus>, detect: &D)
where
    D: Fn() -> F,
    F: Future<Output = Vec<String>>,
{
    if !status.lock().is_ok_and(|current| current.enabled) {
        return;
    }
    let warnings = detect().await;
    if let Ok(mut current) = status.lock()
        && current.enabled
    {
        current.warnings = warnings;
    }
}

/// A failed update keeps the ports of the table that nft left in place.
fn next_status(
    current: &FirewallStatus,
    enabled: bool,
    ports: Vec<HostPort>,
    result: anyhow::Result<()>,
) -> FirewallStatus {
    let updated_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64);
    match result {
        Ok(()) => FirewallStatus {
            enabled,
            ports,
            warnings: current.warnings.clone(),
            error: None,
            updated_at,
        },
        Err(err) => FirewallStatus {
            error: Some(format!("{err:#}")),
            updated_at,
            ..current.clone()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> Multiaddr {
        text.parse().unwrap()
    }

    /// Only addresses that clients outside the host reach need a hole: a loopback listener
    /// stays closed, and UDP and QUIC listeners open UDP ports.
    #[test]
    fn only_outside_listeners_and_extra_ports_are_opened() {
        let listens = [
            addr("/ip4/0.0.0.0/tcp/443/https"),
            addr("/ip6/::/udp/443/quic/http"),
            addr("/ip4/0.0.0.0/udp/3478"),
            addr("/ip4/0.0.0.0/tcp/8000-8010"),
            addr("/ip4/10.0.0.5/tcp/5349/tls"),
            addr("/ip4/127.0.0.1/tcp/8080/http"),
            addr("/ip6/::1/tcp/9090"),
        ];
        let config = FirewallConfig {
            enabled: true,
            extra_ports: vec!["udp/51820".parse().unwrap(), "tcp/443".parse().unwrap()],
        };
        // A TURN server on the host network needs its relay range open.
        let app = ["udp/49160-49240".parse().unwrap()];
        let ports: Vec<String> = wanted_ports(&config, listens.iter(), &app)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            ports,
            [
                "tcp/443",
                "tcp/5349",
                "tcp/8000-8010",
                "udp/443",
                "udp/3478",
                "udp/49160-49240",
                "udp/51820"
            ]
        );
    }

    #[test]
    fn only_clear_words_turn_the_firewall_on_or_off() {
        for on in ["true", "1", "yes", " TRUE "] {
            assert_eq!(parse_bool(on), Some(true), "{on:?}");
        }
        for off in ["false", "0", "no"] {
            assert_eq!(parse_bool(off), Some(false), "{off:?}");
        }
        for bad in ["", "on", "enabled", "2"] {
            assert_eq!(parse_bool(bad), None, "{bad:?}");
        }
    }

    /// configuration.md "Host firewall": the status lists the other firewalls of the host. An
    /// operator who stops firewalld changes no setting, so the warning must still go away; a
    /// status without the table must not run the detector at all.
    #[tokio::test]
    async fn the_warnings_follow_the_host_without_a_settings_change() -> anyhow::Result<()> {
        let firewalld = "firewalld is active: ports opened by r3v3rs3 can still be blocked";
        let answer = Arc::new(Mutex::new(vec![firewalld.to_string()]));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let detect = {
            let (answer, calls) = (answer.clone(), calls.clone());
            move || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let now = answer.lock().map(|a| a.clone()).unwrap_or_default();
                async move { now }
            }
        };
        let status = Arc::new(Mutex::new(FirewallStatus {
            enabled: true,
            warnings: vec![firewalld.to_string()],
            ..FirewallStatus::default()
        }));
        let (_wanted, receiver) = watch::channel(Wanted::Nothing);
        let every = Duration::from_millis(20);
        let host = Host {
            detect,
            nft: |_script: String| async { Ok(()) },
            refresh_every: every,
            retry_first: RETRY_FIRST,
        };
        let task = tokio::spawn(run(receiver, status.clone(), PathBuf::new(), host));

        // The operator runs `systemctl disable --now firewalld`.
        answer.lock().map_err(|e| anyhow::anyhow!("{e}"))?.clear();
        let cleared = wait_for(|| status.lock().is_ok_and(|s| s.warnings.is_empty())).await;
        assert!(
            cleared,
            "the firewalld warning stayed after firewalld stopped"
        );

        status.lock().map_err(|e| anyhow::anyhow!("{e}"))?.enabled = false;
        tokio::time::sleep(every * 3).await;
        let before = calls.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(every * 5).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before);
        task.abort();
        Ok(())
    }

    /// Polls `done` for at most two seconds.
    async fn wait_for(done: impl Fn() -> bool) -> bool {
        for _ in 0..200 {
            if done() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// A table that nft refuses must reach the host without a change of the settings: the same
    /// wanted ports send no new update, so a refused table would otherwise stay out of date
    /// until the next restart. Here nft is busy twice, as with a held nftables lock.
    #[tokio::test]
    async fn a_refused_table_is_applied_again_until_it_is_in_place() -> anyhow::Result<()> {
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let nft = {
            let runs = runs.clone();
            move |_script: String| {
                let run = runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    anyhow::ensure!(run >= 2, "nft failed: Resource busy");
                    Ok(())
                }
            }
        };
        let host = Host {
            detect: || async { Vec::new() },
            nft,
            refresh_every: Duration::from_secs(60),
            retry_first: Duration::from_millis(10),
        };
        let status = Arc::new(Mutex::new(FirewallStatus::default()));
        let (wanted, receiver) = watch::channel(Wanted::Nothing);
        let task = tokio::spawn(run(receiver, status.clone(), PathBuf::new(), host));

        let open: HostPort = "tcp/8443".parse()?;
        wanted.send(Wanted::Apply(vec![open]))?;
        let in_place = wait_for(|| status.lock().is_ok_and(|s| s.ports.contains(&open))).await;
        task.abort();
        assert!(in_place, "the refused table was never applied");
        let current = status.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
        assert_eq!(current.error, None);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 3);
        Ok(())
    }

    /// The waits between the tries grow, so a host without nft is not asked every few
    /// seconds, and they stop growing at the longest wait.
    #[tokio::test]
    async fn the_wait_between_two_tries_doubles_up_to_the_longest_wait() {
        let first = Duration::from_secs(5);
        assert!(next_retry(true, Some(first), first).is_none());
        let wait = |retry: Retry| retry.map(|(_, wait)| wait);
        assert_eq!(wait(next_retry(false, None, first)), Some(first));
        assert_eq!(wait(next_retry(false, Some(first), first)), Some(first * 2));
        assert_eq!(
            wait(next_retry(false, Some(RETRY_MAX), first)),
            Some(RETRY_MAX)
        );
    }

    /// A failed nft run leaves the previous table, so the status must keep its ports and say
    /// why the update failed.
    #[test]
    fn a_failed_update_keeps_the_ports_of_the_previous_table() {
        let open: Vec<HostPort> = vec!["tcp/22".parse().unwrap()];
        let applied = next_status(&FirewallStatus::default(), true, open.clone(), Ok(()));
        assert_eq!(applied.ports, open);
        assert!(applied.error.is_none());
        let failed = next_status(
            &applied,
            true,
            vec!["tcp/80".parse().unwrap()],
            Err(anyhow::anyhow!("nft failed: Operation not permitted")),
        );
        assert_eq!(failed.ports, open);
        assert!(failed.enabled);
        assert!(failed.error.unwrap().contains("Operation not permitted"));
    }
}
