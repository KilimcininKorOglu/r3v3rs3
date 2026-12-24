//! Limits password guessing per client address and username, per client address, and per username
//! over all addresses.

use super::login_attempts::{AttemptKey, LoginAttemptKey, LoginAttempts, Refusal};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, futures::Notified};

/// How many times the limit of one address the failures of an account over all addresses may reach.
const ACCOUNT_LIMIT_FACTOR: u32 = 10;

/// Maximum number of addresses remembered for each account.
const MAX_KNOWN_ADDRESSES: usize = 128;

/// Counts the wrong passwords. An address that signed in to an account before has only the limit of
/// that address and account, so guesses from elsewhere cannot lock the account's owner out.
pub struct CredentialAttempts {
    max: u32,
    reset: Duration,
    counters: Mutex<Counters>,
    settled: Notify,
}

#[derive(Default)]
struct Counters {
    pairs: LoginAttempts,
    addresses: LoginAttempts<IpAddr>,
    accounts: LoginAttempts<String>,
    /// The last sign-in of each address that signed in to an account.
    known: HashMap<String, HashMap<IpAddr, Instant>>,
}

impl CredentialAttempts {
    pub fn new(max: u32, reset: Duration) -> Self {
        Self {
            max,
            reset,
            counters: Mutex::default(),
            settled: Notify::new(),
        }
    }

    /// The remaining time of the block that applies to the key.
    pub fn blocked(&self, key: &LoginAttemptKey, now: Instant) -> Option<Duration> {
        match self.refusal(&self.lock(), key, now) {
            Some(Refusal::Blocked(remaining)) => Some(remaining),
            _ => None,
        }
    }

    /// Reserves an attempt before the password check.
    pub fn reserve(
        &self,
        key: &LoginAttemptKey,
        now: Instant,
    ) -> Result<CredentialReservation<'_>, Refusal> {
        let mut counters = self.lock();
        if let Some(refusal) = self.refusal(&counters, key, now) {
            return Err(refusal);
        }
        counters.pairs.begin(key, self.reset, now);
        counters.addresses.begin(&key.0, self.reset, now);
        counters.accounts.begin(&key.1, self.reset, now);
        Ok(CredentialReservation {
            attempts: self,
            key: key.clone(),
            settled: false,
        })
    }

    /// Completes when a running attempt ends.
    pub fn settled(&self) -> Notified<'_> {
        self.settled.notified()
    }

    /// Remembers the address of a request whose credentials passed a check before. The failures
    /// stay, because a browser sends its credentials with every request, and each one would
    /// otherwise clear the count of a client that guesses behind the same address.
    pub fn remember(&self, key: &LoginAttemptKey, now: Instant) {
        self.lock().remember(key, now);
    }

    fn refusal(&self, counters: &Counters, key: &LoginAttemptKey, now: Instant) -> Option<Refusal> {
        let (max, reset) = (self.max, self.reset);
        let pair = counters.pairs.refusal(key, max, reset, now);
        if pair.is_some() || counters.is_known(key) {
            return pair;
        }
        let account_max = max.saturating_mul(ACCOUNT_LIMIT_FACTOR);
        let address = counters.addresses.refusal(&key.0, max, reset, now);
        address.or_else(|| counters.accounts.refusal(&key.1, account_max, reset, now))
    }

    fn lock(&self) -> MutexGuard<'_, Counters> {
        self.counters.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Counters {
    fn is_known(&self, (address, account): &LoginAttemptKey) -> bool {
        self.known
            .get(&account.bounded())
            .is_some_and(|addresses| addresses.contains_key(address))
    }

    fn remember(&mut self, (address, account): &LoginAttemptKey, now: Instant) {
        let addresses = self.known.entry(account.bounded()).or_default();
        if !addresses.contains_key(address) && addresses.len() >= MAX_KNOWN_ADDRESSES {
            let oldest = addresses.iter().min_by_key(|(_, last)| **last);
            if let Some(oldest) = oldest.map(|(address, _)| *address) {
                addresses.remove(&oldest);
            }
        }
        addresses.insert(*address, now);
    }
}

/// A reserved attempt. Without a result the drop gives the attempt back, for example when the
/// client hangs up during the password check.
pub struct CredentialReservation<'a> {
    attempts: &'a CredentialAttempts,
    key: LoginAttemptKey,
    settled: bool,
}

impl CredentialReservation<'_> {
    /// Counts the attempt as a wrong password.
    pub fn fail(mut self, now: Instant) {
        self.settled = true;
        let (max, reset) = (self.attempts.max, self.attempts.reset);
        let account_max = max.saturating_mul(ACCOUNT_LIMIT_FACTOR);
        let (address, account) = self.key.clone();
        let mut counters = self.attempts.lock();
        counters
            .pairs
            .record_failure(self.key.clone(), max, reset, now);
        counters.addresses.record_failure(address, max, reset, now);
        counters
            .accounts
            .record_failure(account, account_max, reset, now);
    }

    /// Counts the attempt as a sign-in: forgets the failures of the address for the account, and
    /// remembers the address. The failures of the address for other accounts and of other
    /// addresses stay.
    pub fn succeed(self, now: Instant) {
        let mut counters = self.attempts.lock();
        counters.pairs.clear(&self.key);
        counters.remember(&self.key, now);
    }
}

impl Drop for CredentialReservation<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let mut counters = self.attempts.lock();
            counters.pairs.release(&self.key);
            counters.addresses.release(&self.key.0);
            counters.accounts.release(&self.key.1);
        }
        self.attempts.settled.notify_waiters();
    }
}
