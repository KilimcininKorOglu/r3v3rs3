//! IP brute-force ban tracker: fail2ban-like layer for login attempts.
//! Bans an IP address when repeated failures occur within a reset window,
//! independent of the attempted username.

use crate::clock::{MAX_DURATION, unix_ms};
use r3v3rs3_api::{app::AdminConfig, auth::BannedIpEntry, error::Error};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// The shortest ban of an address, also when the failed sign-ins are forgotten earlier.
const MIN_BAN_DURATION: Duration = Duration::from_secs(300);

/// The time until the ban of a refused address ends, or one second for another error.
pub fn ban_wait(err: &Error) -> Duration {
    match err {
        Error::IpBanned { seconds } => Duration::from_secs(*seconds),
        _ => Duration::from_secs(1),
    }
}

#[derive(Debug, Clone)]
struct IpAttempt {
    failures: u32,
    window_start: Instant,
    banned_until: Option<Instant>,
    banned_until_unix_ms: u64,
}

#[derive(Default)]
pub struct IpBanTracker {
    entries: HashMap<IpAddr, IpAttempt>,
}

impl IpBanTracker {
    pub fn check_banned(&mut self, ip: &IpAddr, now: Instant) -> Result<(), Error> {
        if ip.is_loopback() {
            return Ok(());
        }
        self.cleanup(now);
        if let Some(attempt) = self.entries.get(ip)
            && let Some(until) = attempt.banned_until
            && until > now
        {
            let remaining = until.duration_since(now).as_secs();
            return Err(Error::IpBanned {
                seconds: remaining.max(1),
            });
        }
        Ok(())
    }

    pub fn record_failure(
        &mut self,
        ip: IpAddr,
        max_attempts: u32,
        reset: Duration,
        ban_duration: Duration,
        now: Instant,
    ) {
        if ip.is_loopback() {
            return;
        }
        let attempt = self.entries.entry(ip).or_insert_with(|| IpAttempt {
            failures: 0,
            window_start: now,
            banned_until: None,
            banned_until_unix_ms: 0,
        });

        if now.duration_since(attempt.window_start) >= reset && attempt.banned_until.is_none() {
            attempt.failures = 0;
            attempt.window_start = now;
        }

        attempt.failures += 1;
        if attempt.failures >= max_attempts.max(1) {
            let ban_duration = ban_duration.min(MAX_DURATION);
            attempt.banned_until = Some(now + ban_duration);
            let millis = u64::try_from(ban_duration.as_millis()).unwrap_or(u64::MAX);
            attempt.banned_until_unix_ms = unix_ms().saturating_add(millis);
        }
    }

    pub fn clear(&mut self, ip: &IpAddr) {
        self.entries.remove(ip);
    }

    pub fn unban(&mut self, ip: &IpAddr) -> bool {
        self.entries.remove(ip).is_some()
    }

    pub fn banned_ips(&mut self, now: Instant) -> Vec<BannedIpEntry> {
        self.cleanup(now);
        let mut list = Vec::new();
        for (ip, attempt) in &self.entries {
            if let Some(until) = attempt.banned_until
                && until > now
            {
                let remaining = until.duration_since(now).as_secs().max(1);
                list.push(BannedIpEntry {
                    ip: *ip,
                    failures: attempt.failures,
                    banned_until: attempt.banned_until_unix_ms,
                    remaining_seconds: remaining,
                });
            }
        }
        list.sort_by_key(|e| e.banned_until);
        list
    }

    fn cleanup(&mut self, now: Instant) {
        self.entries
            .retain(|_, attempt| match attempt.banned_until {
                Some(until) => until > now,
                None => now.duration_since(attempt.window_start) < Duration::from_secs(3600),
            });
    }
}

/// The bans that the sign-in pages of the proxies and the admin API of this process share, behind
/// a lock that no caller holds across an await.
#[derive(Clone, Default)]
pub struct SharedIpBans(Arc<Mutex<IpBanTracker>>);

impl SharedIpBans {
    pub fn check_banned(&self, ip: &IpAddr, now: Instant) -> Result<(), Error> {
        self.lock().check_banned(ip, now)
    }

    /// Counts a failure of the address. The limits of the sign-in set when and how long it is
    /// banned.
    pub fn record_failure(&self, ip: IpAddr, config: &AdminConfig, now: Instant) {
        self.lock().record_failure(
            ip,
            config.max_login_attempts.saturating_mul(2).max(5),
            config.login_attempts_reset,
            config.login_attempts_reset.max(MIN_BAN_DURATION),
            now,
        );
    }

    pub fn clear(&self, ip: &IpAddr) {
        self.lock().clear(ip);
    }

    pub fn unban(&self, ip: &IpAddr) -> bool {
        self.lock().unban(ip)
    }

    pub fn banned_ips(&self, now: Instant) -> Vec<BannedIpEntry> {
        self.lock().banned_ips(now)
    }

    fn lock(&self) -> MutexGuard<'_, IpBanTracker> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ban_tracker_bans_ip_across_different_usernames() {
        let mut tracker = IpBanTracker::default();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let now = Instant::now();
        let reset = Duration::from_secs(60);
        let ban_dur = Duration::from_secs(300);

        assert!(tracker.check_banned(&ip, now).is_ok());
        tracker.record_failure(ip, 2, reset, ban_dur, now);
        assert!(tracker.check_banned(&ip, now).is_ok());
        tracker.record_failure(ip, 2, reset, ban_dur, now);
        assert!(tracker.check_banned(&ip, now).is_err());

        assert_eq!(tracker.banned_ips(now).len(), 1);
        assert!(tracker.unban(&ip));
        assert!(tracker.check_banned(&ip, now).is_ok());
    }

    #[test]
    fn loopback_is_never_banned() {
        let mut tracker = IpBanTracker::default();
        let loopback = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        let now = Instant::now();
        let reset = Duration::from_secs(60);
        let ban_dur = Duration::from_secs(300);

        for _ in 0..10 {
            tracker.record_failure(loopback, 1, reset, ban_dur, now);
        }
        assert!(tracker.check_banned(&loopback, now).is_ok());
        assert_eq!(tracker.banned_ips(now).len(), 0);
    }

    /// The requirement: the ban lasts the `login_attempts_reset` setting, which an
    /// administrator sets as any duration. A value beyond the range of the clock bans the
    /// address instead of ending the sign-in request that failed.
    #[test]
    fn a_ban_beyond_the_clock_bans_the_address() {
        let mut tracker = IpBanTracker::default();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let now = Instant::now();
        let ban_dur = Duration::from_secs(u64::MAX);

        tracker.record_failure(ip, 1, Duration::from_secs(60), ban_dur, now);
        assert!(tracker.check_banned(&ip, now).is_err());
        assert_eq!(tracker.banned_ips(now).len(), 1);
    }
}
