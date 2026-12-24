//! Sign-in sessions of the admin API and of the session authentication of the proxies.

use crate::clock::unix_ms;
use r3v3rs3_api::app::AdminConfig;
use r3v3rs3_api::error::Error;
use rand::distr::{Alphanumeric, SampleString};
use serde_derive::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// The shortest session lifetime. A shorter `session_expiry` uses this lifetime.
pub const MINIMUM_SESSION_EXPIRY: Duration = Duration::from_secs(5 * 60);

/// Name of the session cookie of the panel. The name is the panel's own, so the proxy removes it
/// from every request to another upstream and leaves the cookies of the apps alone.
pub const ADMIN_SESSION_COOKIE: &str = "r3v3rs3_token";

const TOKEN_LENGTH: usize = 32;

/// The lifetime of the admin and proxy sessions.
pub fn expiry(config: &AdminConfig) -> Duration {
    config.session_expiry.max(MINIMUM_SESSION_EXPIRY)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionScope {
    /// A sign-in to the admin API that waits for the TOTP code.
    Login,
    Admin,
    /// A sign-in through the session authentication of a proxy.
    Proxy,
}

impl SessionScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Admin => "admin",
            Self::Proxy => "proxy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    /// The user name of an admin session, or the host of a proxy session.
    pub subject: String,
    /// The start of the session in seconds since the Unix epoch. The nodes of a cluster share the
    /// record, so the start is a wall-clock time.
    pub started_at: u64,
    /// The account that started a proxy session. A proxy session without an account is invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Binds a proxy session to the authenticator that started it: the proxy id, the auth method,
    /// and for OIDC the identity of the provider config. A session is valid only for a request
    /// whose authenticator computes the same binding, so a token minted by one proxy, route or
    /// auth method is refused elsewhere. `None` for admin and login sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
}

impl SessionRecord {
    pub fn new(subject: &str) -> Self {
        Self {
            subject: subject.to_string(),
            started_at: unix_now(),
            account: None,
            binding: None,
        }
    }

    /// A session that the account starts on the host of a proxy, bound to its authenticator.
    pub fn proxy(host: &str, account: &str, binding: &str) -> Self {
        Self {
            account: Some(account.to_string()),
            binding: Some(binding.to_string()),
            ..Self::new(host)
        }
    }

    pub fn is_active(&self, expiry: Duration) -> bool {
        unix_now() < self.ends_at(expiry)
    }

    /// The end of a session that lives for `expiry`, in milliseconds since the Unix epoch.
    fn ends_at(&self, expiry: Duration) -> u64 {
        let started = if self.started_at < 10_000_000_000 {
            self.started_at * 1000
        } else {
            self.started_at
        };
        started.saturating_add(expiry.as_millis() as u64)
    }
}

pub fn new_token() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), TOKEN_LENGTH)
}

fn unix_now() -> u64 {
    unix_ms()
}

#[async_trait::async_trait]
pub trait SessionBackend: Send + Sync {
    /// Starts a session that lives for `expiry` and returns its token. The lifetime belongs to
    /// this session only: a sign-in step of five minutes and a session of an hour end each at
    /// their own time.
    async fn create(
        &self,
        scope: SessionScope,
        record: SessionRecord,
        expiry: Duration,
    ) -> Result<String, Error>;

    async fn get(&self, scope: SessionScope, token: &str) -> Result<Option<SessionRecord>, Error>;

    async fn remove(&self, scope: SessionScope, token: &str) -> Result<(), Error>;

    /// Removes the sessions whose lifetime ended.
    async fn remove_expired(&self) -> Result<(), Error>;
}

/// A session and the end of its own lifetime, in milliseconds since the Unix epoch.
struct Stored {
    record: SessionRecord,
    ends_at: u64,
}

type LocalMap = HashMap<(SessionScope, String), Stored>;

/// The sessions of a server without a cluster, in memory.
#[derive(Default)]
pub struct LocalSessions {
    sessions: Mutex<LocalMap>,
}

impl LocalSessions {
    fn sessions(&self) -> MutexGuard<'_, LocalMap> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait::async_trait]
impl SessionBackend for LocalSessions {
    /// Also drops the expired sessions, so the map does not grow without a limit.
    async fn create(
        &self,
        scope: SessionScope,
        record: SessionRecord,
        expiry: Duration,
    ) -> Result<String, Error> {
        let token = new_token();
        let ends_at = record.ends_at(expiry);
        let now = unix_now();
        let mut sessions = self.sessions();
        sessions.retain(|_, stored| stored.ends_at > now);
        sessions.insert((scope, token.clone()), Stored { record, ends_at });
        Ok(token)
    }

    async fn get(&self, scope: SessionScope, token: &str) -> Result<Option<SessionRecord>, Error> {
        let now = unix_now();
        let sessions = self.sessions();
        let stored = sessions.get(&(scope, token.to_string()));
        Ok(stored
            .filter(|stored| stored.ends_at > now)
            .map(|stored| stored.record.clone()))
    }

    async fn remove(&self, scope: SessionScope, token: &str) -> Result<(), Error> {
        self.sessions().remove(&(scope, token.to_string()));
        Ok(())
    }

    async fn remove_expired(&self) -> Result<(), Error> {
        let now = unix_now();
        self.sessions().retain(|_, stored| stored.ends_at > now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn a_session_is_found_only_in_its_scope_until_it_is_removed() -> Result<(), Error> {
        let sessions = LocalSessions::default();
        let token = sessions
            .create(SessionScope::Admin, SessionRecord::new("admin"), HOUR)
            .await?;

        let record = sessions.get(SessionScope::Admin, &token).await?;
        assert_eq!(
            record.map(|record| record.subject).as_deref(),
            Some("admin")
        );
        assert_eq!(sessions.get(SessionScope::Login, &token).await?, None);
        assert_eq!(sessions.get(SessionScope::Admin, "other").await?, None);

        sessions.remove(SessionScope::Admin, &token).await?;
        assert_eq!(sessions.get(SessionScope::Admin, &token).await?, None);
        Ok(())
    }

    const SIGN_IN_STEP: Duration = Duration::from_secs(300);

    /// A record of `subject` that started `age` ago.
    fn started_before(subject: &str, age: Duration) -> SessionRecord {
        SessionRecord {
            started_at: unix_now() - age.as_millis() as u64,
            ..SessionRecord::new(subject)
        }
    }

    #[tokio::test]
    async fn expired_sessions_are_removed() -> Result<(), Error> {
        let sessions = LocalSessions::default();
        let record = SessionRecord::proxy("example.com", "admin", "session:web");
        let live = sessions.create(SessionScope::Proxy, record, HOUR).await?;
        let old = started_before("admin", Duration::from_secs(2 * 3600));
        let ended = sessions.create(SessionScope::Admin, old, HOUR).await?;
        // A session past its lifetime is gone for a reader before the cleanup runs.
        assert_eq!(sessions.get(SessionScope::Admin, &ended).await?, None);
        sessions.remove_expired().await?;
        assert!(sessions.get(SessionScope::Proxy, &live).await?.is_some());
        assert_eq!(sessions.sessions().len(), 1);
        Ok(())
    }

    /// The attack: an account with TOTP starts the sign-in on a site, which stores a step that
    /// lives for five minutes. That step must not end the panel and site sessions that are
    /// older than five minutes and still inside their own lifetime of an hour.
    #[tokio::test]
    async fn a_short_sign_in_step_keeps_the_longer_sessions() -> Result<(), Error> {
        let sessions = LocalSessions::default();
        let ten_minutes = Duration::from_secs(600);
        let admin = started_before("admin", ten_minutes);
        let admin = sessions.create(SessionScope::Admin, admin, HOUR).await?;
        let site = SessionRecord {
            started_at: unix_now() - ten_minutes.as_millis() as u64,
            ..SessionRecord::proxy("example.com", "admin", "session:web")
        };
        let site = sessions.create(SessionScope::Proxy, site, HOUR).await?;

        let step = SessionRecord::new("admin");
        let step = sessions.create(SessionScope::Login, step, SIGN_IN_STEP);
        step.await?;

        assert!(sessions.get(SessionScope::Admin, &admin).await?.is_some());
        assert!(sessions.get(SessionScope::Proxy, &site).await?.is_some());
        Ok(())
    }

    /// A sign-in step lives for five minutes. A session with a longer lifetime that starts
    /// later must not keep the step alive.
    #[tokio::test]
    async fn a_sign_in_step_ends_at_its_own_time() -> Result<(), Error> {
        let sessions = LocalSessions::default();
        let step = started_before("admin", Duration::from_secs(360));
        let step = sessions.create(SessionScope::Login, step, SIGN_IN_STEP);
        let step = step.await?;

        let admin = SessionRecord::new("admin");
        sessions.create(SessionScope::Admin, admin, HOUR).await?;

        assert_eq!(sessions.get(SessionScope::Login, &step).await?, None);
        assert_eq!(sessions.sessions().len(), 1, "the ended step stayed stored");
        Ok(())
    }

    #[test]
    fn a_record_is_active_for_its_expiry() {
        let old = SessionRecord {
            subject: "admin".into(),
            started_at: unix_now() - 120 * 1000,
            account: None,
            binding: None,
        };
        assert!(old.is_active(Duration::from_secs(180)));
        assert!(!old.is_active(Duration::from_secs(60)));
        let config = AdminConfig {
            session_expiry: Duration::from_secs(1),
            ..Default::default()
        };
        assert_eq!(expiry(&config), MINIMUM_SESSION_EXPIRY);
    }
}
