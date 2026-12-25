//! Login throttling: failed logins per client IP and username and per username over all
//! addresses, and failed TOTP codes per session and account. The admin sign-in and the session
//! authentication of the proxies of one process share the counters of the failed logins.

use crate::clock::MAX_DURATION;
use std::{
    collections::HashMap,
    hash::Hash,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

pub type LoginAttemptKey = (IpAddr, String);

pub const MAX_LOGIN_USERNAME_LEN: usize = 128;
pub const MAX_LOGIN_ATTEMPTS_ENTRIES: usize = 10_000;

/// How many times the limit of one address the failures of an account over all addresses may reach.
pub const ACCOUNT_LIMIT_FACTOR: u32 = 10;

/// Maximum number of addresses remembered for each account.
const MAX_KNOWN_ADDRESSES: usize = 128;

/// What failed logins are counted for.
pub trait AttemptKey: Clone + Eq + Hash {
    /// The key with its username cut to `MAX_LOGIN_USERNAME_LEN` bytes.
    fn bounded(&self) -> Self;
}

impl AttemptKey for IpAddr {
    fn bounded(&self) -> Self {
        *self
    }
}

impl AttemptKey for String {
    fn bounded(&self) -> Self {
        self[..self.floor_char_boundary(MAX_LOGIN_USERNAME_LEN)].to_string()
    }
}

impl AttemptKey for LoginAttemptKey {
    fn bounded(&self) -> Self {
        (self.0, self.1.bounded())
    }
}

/// Why a login attempt cannot start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The limit is reached. The block ends after this time.
    Blocked(Duration),
    /// The attempts that still run could reach the limit.
    Busy,
}

impl Refusal {
    /// The time after which an attempt can start again. The attempts that still run end within
    /// one password check.
    pub fn wait(self) -> Duration {
        match self {
            Self::Blocked(wait) => wait,
            Self::Busy => Duration::from_secs(1),
        }
    }
}

/// The whole seconds that a client waits, never zero: `Retry-After: 0` asks for a request at
/// once (RFC 9110 section 10.2.3).
pub fn retry_after_seconds(wait: Duration) -> u64 {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    seconds.max(1)
}

#[derive(Debug, Clone, Copy)]
struct LoginAttempt {
    failures: u32,
    in_flight: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
}

/// Counts failed logins, per client IP and username unless another key is named.
pub struct LoginAttempts<K = LoginAttemptKey> {
    entries: HashMap<K, LoginAttempt>,
}

impl<K> Default for LoginAttempts<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<K: AttemptKey> LoginAttempts<K> {
    /// Attempts to acquire an in-flight login attempt slot in O(1) time.
    pub fn acquire(&mut self, key: &K, max_attempts: u32, reset: Duration, now: Instant) -> bool {
        let free = self.refusal(key, max_attempts, reset, now).is_none();
        if free {
            self.begin(key, reset, now);
        }
        free
    }

    /// Why the key gets no attempt now, or `None` when one is free.
    pub fn refusal(
        &self,
        key: &K,
        max_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> Option<Refusal> {
        let attempt = self.entries.get(&key.bounded())?;
        if !attempt.is_active(reset, now) {
            return None;
        }
        if let Some(until) = attempt.blocked_until.filter(|until| *until > now) {
            return Some(Refusal::Blocked(until - now));
        }
        let used = attempt.failures.saturating_add(attempt.in_flight);
        (used >= max_attempts.max(1)).then_some(Refusal::Busy)
    }

    /// Counts an attempt that starts now, without a check of the limit.
    pub fn begin(&mut self, key: &K, reset: Duration, now: Instant) {
        self.get_or_insert_attempt(key.bounded(), reset, now)
            .in_flight += 1;
    }

    /// Releases an in-flight attempt slot without recording a failure.
    pub fn release(&mut self, key: &K) {
        if let Some(attempt) = self.entries.get_mut(&key.bounded()) {
            attempt.in_flight = attempt.in_flight.saturating_sub(1);
        }
    }

    /// Returns true while the key is blocked. O(1) lookup without scanning the whole map.
    pub fn is_blocked(&self, key: &K, reset: Duration, now: Instant) -> bool {
        matches!(
            self.refusal(key, u32::MAX, reset, now),
            Some(Refusal::Blocked(_))
        )
    }

    pub fn record_failure(&mut self, key: K, max_attempts: u32, reset: Duration, now: Instant) {
        let key = key.bounded();
        let attempt = self.get_or_insert_attempt(key, reset, now);
        attempt.in_flight = attempt.in_flight.saturating_sub(1);
        attempt.failures += 1;
        if attempt.failures >= max_attempts.max(1) {
            attempt.blocked_until = Some(now + reset.min(MAX_DURATION));
        }
    }

    pub fn clear(&mut self, key: &K) {
        self.entries.remove(&key.bounded());
    }

    /// Forgets the failures of the matching keys. Returns whether one of the keys was blocked.
    fn end_blocks(&mut self, matches: impl Fn(&K) -> bool, now: Instant) -> bool {
        let mut blocked = false;
        self.entries.retain(|key, attempt| {
            let ends = matches(key);
            blocked |= ends && attempt.is_blocked(now);
            !ends
        });
        blocked
    }

    fn any_blocked(&self, now: Instant) -> bool {
        self.entries.values().any(|attempt| attempt.is_blocked(now))
    }

    /// Prunes expired attempt entries outside the request path.
    pub fn prune_expired(&mut self, reset: Duration, now: Instant) {
        self.entries
            .retain(|_, attempt| attempt.is_active(reset, now));
    }

    /// Removes the oldest entry with the fewest failures, so invented usernames that fill the map
    /// do not end the block of an account.
    fn prune_oldest(&mut self) {
        if let Some(oldest) = self
            .entries
            .iter()
            .min_by_key(|(_, attempt)| {
                (
                    attempt.in_flight > 0,
                    attempt.failures,
                    attempt.window_start,
                )
            })
            .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
    }

    fn get_or_insert_attempt(
        &mut self,
        key: K,
        reset: Duration,
        now: Instant,
    ) -> &mut LoginAttempt {
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_LOGIN_ATTEMPTS_ENTRIES {
            self.prune_expired(reset, now);
            if self.entries.len() >= MAX_LOGIN_ATTEMPTS_ENTRIES {
                self.prune_oldest();
            }
        }
        let attempt = self
            .entries
            .entry(key)
            .or_insert_with(|| LoginAttempt::new(now));
        if !attempt.is_active(reset, now) {
            *attempt = LoginAttempt::new(now);
        }
        attempt
    }
}

/// The addresses that signed in to each account, with the time of their last sign-in.
#[derive(Default)]
pub struct KnownAddresses(HashMap<String, HashMap<IpAddr, Instant>>);

impl KnownAddresses {
    pub fn contains(&self, (address, account): &LoginAttemptKey) -> bool {
        self.0
            .get(&account.bounded())
            .is_some_and(|addresses| addresses.contains_key(address))
    }

    pub fn remember(&mut self, (address, account): &LoginAttemptKey, now: Instant) {
        let addresses = self.0.entry(account.bounded()).or_default();
        if !addresses.contains_key(address) && addresses.len() >= MAX_KNOWN_ADDRESSES {
            let oldest = addresses.iter().min_by_key(|(_, last)| **last);
            if let Some(oldest) = oldest.map(|(address, _)| *address) {
                addresses.remove(&oldest);
            }
        }
        addresses.insert(*address, now);
    }
}

#[derive(Default)]
struct LoginCounters {
    pairs: LoginAttempts,
    accounts: LoginAttempts<String>,
    known: KnownAddresses,
    /// The addresses that an administrator released, with the end of their exemption from the
    /// limit of the accounts.
    released: HashMap<IpAddr, Instant>,
    /// The wrong TOTP codes of the accounts.
    totp: TotpAttempts,
}

impl LoginCounters {
    /// Why the key gets no attempt now. The limit of the account over all addresses does not
    /// hold for an address that signed in to it before, so guesses from elsewhere cannot lock the
    /// owner of the account out.
    fn refusal(
        &self,
        key: &LoginAttemptKey,
        max: u32,
        reset: Duration,
        now: Instant,
    ) -> Option<Refusal> {
        if let Some(refusal) = self.pairs.refusal(key, max, reset, now) {
            return Some(refusal);
        }
        let released = self.released.get(&key.0).is_some_and(|until| *until > now);
        if released || self.known.contains(key) {
            return None;
        }
        let account_max = max.saturating_mul(ACCOUNT_LIMIT_FACTOR);
        self.accounts.refusal(&key.1, account_max, reset, now)
    }
}

/// The failed logins behind a lock that no caller holds across an await.
#[derive(Clone, Default)]
pub struct SharedLoginAttempts(Arc<Mutex<LoginCounters>>);

impl SharedLoginAttempts {
    /// Reserves an attempt before the password check, or returns `None` while the address or the
    /// account is blocked.
    pub fn reserve(
        &self,
        key: &LoginAttemptKey,
        max_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> Option<LoginReservation> {
        let mut counters = self.lock();
        if counters.refusal(key, max_attempts, reset, now).is_some() {
            return None;
        }
        counters.pairs.begin(key, reset, now);
        counters.accounts.begin(&key.1, reset, now);
        Some(LoginReservation {
            attempts: self.clone(),
            key: key.clone(),
            max_attempts,
            reset,
            settled: false,
        })
    }

    /// Why the key gets no attempt now, so the answer to a refused client can name the wait.
    pub fn refusal(
        &self,
        key: &LoginAttemptKey,
        max_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> Option<Refusal> {
        self.lock().refusal(key, max_attempts, reset, now)
    }

    /// The rest of the block that the wrong TOTP codes of the account caused.
    pub fn totp_block(&self, username: &str, now: Instant) -> Option<Duration> {
        let counters = self.lock();
        let until = counters.totp.accounts.get(username)?.blocked_until?;
        until
            .checked_duration_since(now)
            .filter(|rest| !rest.is_zero())
    }

    /// Ends the blocks of the address, and exempts it from the limit of the accounts for the reset
    /// time when an account is closed for new addresses. Returns whether a block held the address.
    pub fn release_address(&self, address: IpAddr, reset: Duration, now: Instant) -> bool {
        let mut counters = self.lock();
        let pair_blocked = counters.pairs.end_blocks(|key| key.0 == address, now);
        let released = counters.released.get(&address);
        let account_blocked =
            released.is_none_or(|until| *until <= now) && counters.accounts.any_blocked(now);
        if account_blocked {
            let until = now + reset.min(MAX_DURATION);
            counters.released.insert(address, until);
        }
        pair_blocked || account_blocked
    }

    pub fn prune_expired(&self, reset: Duration, now: Instant) {
        let mut counters = self.lock();
        counters.pairs.prune_expired(reset, now);
        counters.accounts.prune_expired(reset, now);
        counters.released.retain(|_, until| *until > now);
    }

    /// Runs `f` on the wrong TOTP codes. The admin sign-in and the sign-in pages of the proxies
    /// count them together, so a code that is guessed on one of them uses up the limit of both.
    pub fn totp<T>(&self, f: impl FnOnce(&mut TotpAttempts) -> T) -> T {
        f(&mut self.lock().totp)
    }

    /// Reserves the check of a TOTP code of the account, for the sign-in step `session` when the
    /// code belongs to one. Returns `None` when the account or the step has no code left.
    pub fn reserve_totp(
        &self,
        session: Option<&str>,
        username: &str,
        max_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> Option<TotpReservation> {
        let mut counters = self.lock();
        let reserved = counters
            .totp
            .begin(session, username, max_attempts, reset, now);
        reserved.then(|| TotpReservation {
            attempts: self.clone(),
            session: session.map(str::to_string),
            username: username.to_string(),
            max_attempts,
            reset,
            settled: false,
        })
    }

    fn lock(&self) -> MutexGuard<'_, LoginCounters> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A reserved login attempt. Without a result the drop gives the attempt back, so a client that
/// hangs up during the password check does not use up the attempts of its address.
pub struct LoginReservation {
    attempts: SharedLoginAttempts,
    key: LoginAttemptKey,
    max_attempts: u32,
    reset: Duration,
    settled: bool,
}

impl LoginReservation {
    /// Counts the attempt as a failed login.
    pub fn fail(mut self, now: Instant) {
        self.settled = true;
        let (max, reset) = (self.max_attempts, self.reset);
        let account_max = max.saturating_mul(ACCOUNT_LIMIT_FACTOR);
        let mut counters = self.attempts.lock();
        counters
            .pairs
            .record_failure(self.key.clone(), max, reset, now);
        counters
            .accounts
            .record_failure(self.key.1.clone(), account_max, reset, now);
    }

    /// Counts the attempt as a complete sign-in: forgets the failed logins of the address for the
    /// account and remembers the address. The failures of other addresses stay, because a sign-in
    /// of the owner would otherwise give the guessing addresses new attempts.
    pub fn succeed(self, now: Instant) {
        let mut counters = self.attempts.lock();
        counters.pairs.clear(&self.key);
        counters.known.remember(&self.key, now);
    }
}

impl Drop for LoginReservation {
    fn drop(&mut self) {
        if !self.settled {
            let mut counters = self.attempts.lock();
            counters.pairs.release(&self.key);
            counters.accounts.release(&self.key.1);
        }
    }
}

impl SessionCodes {
    /// False for a used-up sign-in step whose count is old and that no check holds.
    fn is_kept(&self, now: Instant) -> bool {
        let fresh = self
            .exhausted_at
            .is_none_or(|at| now.saturating_duration_since(at) < EXHAUSTED_SESSION_RETENTION);
        fresh || self.in_flight > 0
    }
}

impl LoginAttempt {
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            in_flight: 0,
            window_start: now,
            blocked_until: None,
        }
    }

    fn is_blocked(&self, now: Instant) -> bool {
        self.blocked_until.is_some_and(|until| until > now)
    }

    fn is_active(&self, reset: Duration, now: Instant) -> bool {
        if self.in_flight > 0 {
            return true;
        }
        match self.blocked_until {
            Some(until) => until > now,
            None => now.duration_since(self.window_start) < reset,
        }
    }
}

pub const MAX_SESSION_TOTP_ATTEMPTS: u32 = 3;

/// How long the count of a sign-in step that used up its codes stays. The caller deletes the step
/// right after, and the count refuses the requests that arrive before that.
const EXHAUSTED_SESSION_RETENTION: Duration = Duration::from_secs(60);

/// The codes of one sign-in step: the wrong ones, and the ones whose check still runs.
#[derive(Default)]
struct SessionCodes {
    failures: u32,
    in_flight: u32,
    exhausted_at: Option<Instant>,
}

#[derive(Default)]
pub struct TotpAttempts {
    sessions: HashMap<String, SessionCodes>,
    accounts: HashMap<String, LoginAttempt>,
}

/// A reserved check of a TOTP code. Without a result the drop gives it back, so a client that
/// hangs up during the check does not use up the codes of the account.
pub struct TotpReservation {
    attempts: SharedLoginAttempts,
    session: Option<String>,
    username: String,
    max_attempts: u32,
    reset: Duration,
    settled: bool,
}

impl TotpReservation {
    /// The sign-in step that the code belongs to.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Counts a wrong code. Returns true when the sign-in step has no code left.
    pub fn fail(mut self, now: Instant) -> bool {
        self.settled = true;
        let mut counters = self.attempts.lock();
        let totp = &mut counters.totp;
        totp.end(self.session.as_deref(), &self.username);
        let (max, reset) = (self.max_attempts, self.reset);
        match &self.session {
            Some(session) => totp.record_failure(session, &self.username, max, reset, now),
            None => {
                totp.record_account_failure(&self.username, max, reset, now);
                false
            }
        }
    }

    /// Forgets the wrong codes of the account, and of the sign-in step, after a right code.
    pub fn succeed(mut self) {
        self.settled = true;
        let mut counters = self.attempts.lock();
        let totp = &mut counters.totp;
        totp.end(self.session.as_deref(), &self.username);
        match &self.session {
            Some(session) => totp.clear(session, &self.username),
            None => totp.clear_account(&self.username),
        }
    }
}

impl Drop for TotpReservation {
    fn drop(&mut self) {
        if !self.settled {
            let mut counters = self.attempts.lock();
            counters.totp.end(self.session.as_deref(), &self.username);
        }
    }
}

impl TotpAttempts {
    /// Reserves the check of one code in one step, so requests that arrive together cannot all
    /// pass a count that none of them raised yet. Returns false when the wrong codes together
    /// with the checks that still run reach the limit of the account or of the sign-in step.
    fn begin(
        &mut self,
        session: Option<&str>,
        username: &str,
        max_account_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> bool {
        if self.is_account_blocked(username, reset, now) {
            return false;
        }
        self.sessions.retain(|_, codes| codes.is_kept(now));
        let account = self.accounts.get(username);
        let account_used = account.map_or(0, |attempt| attempt.failures + attempt.in_flight);
        let session_used = session
            .and_then(|session| self.sessions.get(session))
            .map_or(0, |codes| codes.failures + codes.in_flight);
        if account_used >= max_account_attempts.max(1) || session_used >= MAX_SESSION_TOTP_ATTEMPTS
        {
            return false;
        }
        if let Some(session) = session {
            self.sessions
                .entry(session.to_string())
                .or_default()
                .in_flight += 1;
        }
        let account = self.accounts.entry(username.to_string());
        account.or_insert(LoginAttempt::new(now)).in_flight += 1;
        true
    }

    /// Gives a reserved check back.
    fn end(&mut self, session: Option<&str>, username: &str) {
        if let Some(account) = self.accounts.get_mut(username) {
            account.in_flight = account.in_flight.saturating_sub(1);
        }
        if let Some(codes) = session.and_then(|session| self.sessions.get_mut(session)) {
            codes.in_flight = codes.in_flight.saturating_sub(1);
        }
    }

    pub fn record_failure(
        &mut self,
        session_token: &str,
        username: &str,
        max_account_attempts: u32,
        reset: Duration,
        now: Instant,
    ) -> bool {
        let codes = self.sessions.entry(session_token.to_string()).or_default();
        codes.failures += 1;
        let session_exhausted = codes.failures >= MAX_SESSION_TOTP_ATTEMPTS;
        if session_exhausted {
            codes.exhausted_at = Some(now);
        }
        self.record_account_failure(username, max_account_attempts, reset, now);
        session_exhausted
    }

    /// Counts a failed code of an account that is signed in already, so no sign-in step holds it.
    pub fn record_account_failure(
        &mut self,
        username: &str,
        max_account_attempts: u32,
        reset: Duration,
        now: Instant,
    ) {
        let max = max_account_attempts.max(1);
        let attempt = self
            .accounts
            .entry(username.to_string())
            .or_insert(LoginAttempt {
                failures: 0,
                in_flight: 0,
                window_start: now,
                blocked_until: None,
            });
        attempt.failures += 1;
        if attempt.failures >= max {
            attempt.blocked_until = Some(now + reset.min(MAX_DURATION));
        }
    }

    pub fn is_account_blocked(&mut self, username: &str, reset: Duration, now: Instant) -> bool {
        self.accounts
            .retain(|_, attempt| attempt.is_active(reset, now));
        self.accounts
            .get(username)
            .and_then(|attempt| attempt.blocked_until)
            .is_some_and(|until| until > now)
    }

    pub fn clear(&mut self, session_token: &str, username: &str) {
        self.sessions.remove(session_token);
        self.clear_account(username);
    }

    pub fn clear_account(&mut self, username: &str) {
        self.accounts.remove(username);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use r3v3rs3_api::client_ip::canonical_client_ip;
    use std::net::Ipv4Addr;

    fn key(name: &str) -> LoginAttemptKey {
        (IpAddr::V4(Ipv4Addr::LOCALHOST), name.to_string())
    }

    #[test]
    fn blocks_after_max_failures_until_reset() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        attempts.record_failure(key("admin"), 2, reset, now);
        assert!(!attempts.is_blocked(&key("admin"), reset, now));

        attempts.record_failure(key("admin"), 2, reset, now);
        assert!(attempts.is_blocked(&key("admin"), reset, now));
        assert!(!attempts.is_blocked(&key("other"), reset, now));

        let later = now + reset + Duration::from_secs(1);
        assert!(!attempts.is_blocked(&key("admin"), reset, later));
    }

    /// The requirement: the block lasts the `login_attempts_reset` setting, which an
    /// administrator sets as any duration. A value beyond the range of the clock blocks the
    /// account instead of ending the sign-in request that failed.
    #[test]
    fn a_reset_beyond_the_clock_blocks_the_account() {
        let reset = Duration::from_secs(u64::MAX);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        attempts.record_failure(key("admin"), 1, reset, now);
        assert!(attempts.is_blocked(&key("admin"), reset, now));
    }

    #[test]
    fn failures_outside_window_are_forgotten() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        attempts.record_failure(key("admin"), 2, reset, now);
        let later = now + reset + Duration::from_secs(1);
        assert!(!attempts.is_blocked(&key("admin"), reset, later));

        attempts.record_failure(key("admin"), 2, reset, later);
        assert!(!attempts.is_blocked(&key("admin"), reset, later));
    }

    #[test]
    fn clear_resets_failures() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        attempts.record_failure(key("admin"), 2, reset, now);
        attempts.clear(&key("admin"));
        attempts.record_failure(key("admin"), 2, reset, now);
        assert!(!attempts.is_blocked(&key("admin"), reset, now));
    }

    #[test]
    fn in_flight_attempts_block_concurrent_burst_exceeding_threshold() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        assert!(attempts.acquire(&key("admin"), 2, reset, now));
        assert!(attempts.acquire(&key("admin"), 2, reset, now));
        assert!(!attempts.acquire(&key("admin"), 2, reset, now));

        attempts.release(&key("admin"));
        assert!(attempts.acquire(&key("admin"), 2, reset, now));
    }

    /// The attack: a client without an account sends an oversized username whose bytes put the
    /// length limit inside a character. The sign-in must count the failure and block the client,
    /// not end with a panic.
    #[test]
    fn a_long_multibyte_username_is_counted() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        for name in [
            format!("a{}", "ş".repeat(MAX_LOGIN_USERNAME_LEN)),
            "€".repeat(MAX_LOGIN_USERNAME_LEN),
            "😀".repeat(MAX_LOGIN_USERNAME_LEN),
        ] {
            let mut attempts = LoginAttempts::default();
            assert!(attempts.acquire(&key(&name), 1, reset, now));
            attempts.record_failure(key(&name), 1, reset, now);
            assert!(attempts.is_blocked(&key(&name), reset, now));
        }
    }

    /// The attack: a client invents usernames until the map is full, to push out the entry that
    /// blocks an account.
    #[test]
    fn invented_usernames_do_not_end_a_block() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();
        for _ in 0..2 {
            attempts.record_failure(key("admin"), 2, reset, now);
        }
        let later = now + Duration::from_secs(1);
        for n in 0..=MAX_LOGIN_ATTEMPTS_ENTRIES {
            attempts.record_failure(key(&format!("invented{n}")), 2, reset, later);
        }
        assert!(attempts.is_blocked(&key("admin"), reset, later));
    }

    /// Reaches the limit of the account `admin` with one failure from each of ten addresses.
    fn close_account(attempts: &SharedLoginAttempts, net: u8, reset: Duration, now: Instant) {
        for host in 1..=ACCOUNT_LIMIT_FACTOR as u8 {
            let key = (IpAddr::from([198, 51, net, host]), "admin".to_string());
            attempts.reserve(&key, 1, reset, now).unwrap().fail(now);
        }
    }

    /// The requirement: guesses from many addresses close an account for the reset time only, so
    /// they do not lock a new address out for good.
    #[test]
    fn a_closed_account_opens_after_the_reset_time() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let attempts = SharedLoginAttempts::default();
        close_account(&attempts, 100, reset, now);

        let last = now + reset - Duration::from_secs(1);
        assert!(attempts.reserve(&key("admin"), 1, reset, last).is_none());
        let later = now + reset + Duration::from_secs(1);
        assert!(attempts.reserve(&key("admin"), 1, reset, later).is_some());
    }

    /// The requirement: a release by an administrator exempts the address for the reset time only.
    /// After that a closed account refuses the address again.
    #[test]
    fn the_exemption_of_a_released_address_ends_after_the_reset_time() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let attempts = SharedLoginAttempts::default();
        close_account(&attempts, 100, reset, now);
        assert!(attempts.release_address(key("admin").0, reset, now));
        assert!(attempts.reserve(&key("admin"), 1, reset, now).is_some());

        let later = now + reset + Duration::from_secs(1);
        close_account(&attempts, 101, reset, later);
        assert!(attempts.reserve(&key("admin"), 1, reset, later).is_none());
    }

    #[test]
    fn failures_from_same_ipv6_prefix_share_attempts() {
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let mut attempts = LoginAttempts::default();

        let ip1: IpAddr = "2001:db8::1".parse().unwrap();
        let ip2: IpAddr = "2001:db8::2".parse().unwrap();
        let key1 = (canonical_client_ip(ip1), "admin".to_string());
        let key2 = (canonical_client_ip(ip2), "admin".to_string());

        attempts.record_failure(key1.clone(), 2, reset, now);
        assert!(!attempts.is_blocked(&key1, reset, now));
        assert!(!attempts.is_blocked(&key2, reset, now));

        attempts.record_failure(key2.clone(), 2, reset, now);
        assert!(attempts.is_blocked(&key1, reset, now));
        assert!(attempts.is_blocked(&key2, reset, now));
    }

    #[test]
    fn totp_attempts_limit_and_account_blocking() {
        let mut totp = TotpAttempts::default();
        let reset = Duration::from_secs(60);
        let now = Instant::now();

        // 1st and 2nd failed attempt on session_1 do not exhaust it
        assert!(!totp.record_failure("token_1", "admin", 5, reset, now));
        assert!(!totp.record_failure("token_1", "admin", 5, reset, now));
        assert!(!totp.is_account_blocked("admin", reset, now));

        // 3rd failed attempt on session_1 exhausts the session
        assert!(totp.record_failure("token_1", "admin", 5, reset, now));

        // Another session for the same user fails 2 more times (total 5 for user)
        assert!(!totp.record_failure("token_2", "admin", 5, reset, now));
        assert!(!totp.record_failure("token_2", "admin", 5, reset, now));

        // Now user is blocked across all sessions and source IPs
        assert!(totp.is_account_blocked("admin", reset, now));

        // Clear resets both
        totp.clear("token_2", "admin");
        assert!(!totp.is_account_blocked("admin", reset, now));
    }

    /// The requirement: the TOTP block of an account lasts the `login_attempts_reset` setting,
    /// which an administrator sets as any duration. A value beyond the range of the clock
    /// blocks the account instead of ending the sign-in request that failed.
    #[test]
    fn a_totp_reset_beyond_the_clock_blocks_the_account() {
        let mut totp = TotpAttempts::default();
        let reset = Duration::from_secs(u64::MAX);
        let now = Instant::now();

        totp.record_failure("token_1", "admin", 1, reset, now);
        assert!(totp.is_account_blocked("admin", reset, now));
    }

    /// The attack: an attacker with the password sends many TOTP codes of one sign-in step at
    /// the same time, before the check of any of them ends. A step allows
    /// `MAX_SESSION_TOTP_ATTEMPTS` codes (the brute-force limit of RFC 6238 section 5.2), so
    /// only that many checks may run, and after they fail no check starts.
    #[test]
    fn concurrent_codes_of_a_sign_in_step_cannot_pass_its_limit() {
        let attempts = SharedLoginAttempts::default();
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let reserve = || attempts.reserve_totp(Some("step"), "admin", 20, reset, now);

        let running: Vec<_> = (0..10).filter_map(|_| reserve()).collect();
        assert_eq!(running.len(), MAX_SESSION_TOTP_ATTEMPTS as usize);
        let exhausted: Vec<bool> = running.into_iter().map(|code| code.fail(now)).collect();
        assert_eq!(exhausted, [false, false, true]);
        assert!(reserve().is_none(), "a used-up step checks one more code");
    }

    /// The same attack on the limit of the account: codes of many sign-in steps, and of a
    /// signed-in session without a step, arrive together. The limit of the account holds over
    /// all of them.
    #[test]
    fn concurrent_codes_of_an_account_cannot_pass_its_limit() {
        let attempts = SharedLoginAttempts::default();
        let reset = Duration::from_secs(60);
        let now = Instant::now();

        let steps = ["step-1", "step-2", "step-3", "step-4"];
        let mut running: Vec<_> = steps
            .iter()
            .filter_map(|step| attempts.reserve_totp(Some(step), "admin", 3, reset, now))
            .collect();
        running.extend(attempts.reserve_totp(None, "admin", 3, reset, now));
        assert_eq!(running.len(), 3);
        for code in running {
            code.fail(now);
        }
        assert!(attempts.totp(|totp| totp.is_account_blocked("admin", reset, now)));
        let next = attempts.reserve_totp(Some("step-5"), "admin", 3, reset, now);
        assert!(next.is_none(), "a blocked account checks one more code");
    }

    /// A client that hangs up during the check gives its code back, and a right code forgets
    /// the wrong ones: both leave the account and the step with their full limit.
    #[test]
    fn a_dropped_or_right_code_uses_up_no_attempt() {
        let attempts = SharedLoginAttempts::default();
        let reset = Duration::from_secs(60);
        let now = Instant::now();
        let reserve = || attempts.reserve_totp(Some("step"), "admin", 3, reset, now);

        for _ in 0..10 {
            drop(reserve().expect("a dropped check used up a code"));
        }
        assert!(!reserve().expect("the step has codes left").fail(now));
        reserve().expect("the step has codes left").succeed();
        let running: Vec<_> = (0..10).filter_map(|_| reserve()).collect();
        assert_eq!(running.len(), 3, "the right code did not reset the counts");
    }
}
