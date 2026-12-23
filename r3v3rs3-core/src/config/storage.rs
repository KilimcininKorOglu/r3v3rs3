use crate::audit::AuditStore;
use crate::cdn::CdnRanges;
use crate::certs::{Cert, acme::AcmeEntry, challenges::ServedChallenges};
use crate::config::cache_share::SharedCacheStore;
use crate::config::rate_share::RateCountExchange;
use crate::sessions::{LocalSessions, SessionBackend};
use r3v3rs3_api::{
    access_list::AccessListEntry,
    acme::{DnsCredentialInfo, DnsProvider},
    app::AppConfig,
    app_proxy::AppProxySettings,
    auth::{Account, LoginRequest, LoginResponse, Role},
    error::Error,
    git_connection::PublicUrl,
    id::ShortId,
    port::PortEntry,
    proxy::ProxyEntry,
    store::StoreCatalog,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A change of the accounts by their user names. It returns whether it changed one.
pub type AccountEdit<'a> =
    Box<dyn FnOnce(&mut HashMap<String, Account>) -> Result<bool, Error> + Send + 'a>;

#[async_trait::async_trait]
pub trait Storage: Send + Sync + 'static {
    /// Fails when the storage cannot save a change now. The server calls it before a change
    /// through the admin API, so a change that cannot be saved is not applied.
    async fn ensure_writable(&self) -> Result<(), Error> {
        Ok(())
    }

    /// Returns the underlying SQLite pool if this storage backend is backed by SQLite.
    fn sqlite_pool(&self) -> Option<sqlx::SqlitePool> {
        None
    }

    async fn save_app_config(&self, config: &AppConfig) -> Result<(), Error>;
    async fn load_app_config(&self) -> AppConfig;
    async fn save_ports(&self, entries: &[PortEntry]) -> Result<(), Error>;
    async fn load_ports(&self) -> Vec<PortEntry>;
    async fn load_proxies(&self) -> Vec<ProxyEntry>;
    async fn save_proxies(&self, proxies: &[ProxyEntry]) -> Result<(), Error>;

    /// The stored proxy settings of the platform apps by app id. Settings that cannot be read are
    /// an error, because an app proxy without them could lose its authentication.
    async fn load_app_proxy_settings(&self) -> Result<HashMap<ShortId, AppProxySettings>, Error> {
        Ok(HashMap::new())
    }

    /// Replaces the stored proxy settings of one app. Empty settings remove them.
    async fn save_app_proxy_settings(
        &self,
        _app: ShortId,
        _settings: &AppProxySettings,
    ) -> Result<(), Error> {
        Err(Error::FailedToSaveConfig)
    }

    /// The access lists in their saved order. A list that cannot be loaded is left out.
    async fn load_access_lists(&self) -> Vec<AccessListEntry>;
    async fn save_access_lists(&self, lists: &[AccessListEntry]) -> Result<(), Error>;
    async fn save_cert(&self, cert: &Cert) -> Result<(), Error>;
    async fn save_acme(&self, acme: &AcmeEntry) -> Result<(), Error>;
    async fn delete_acme(&self, id: ShortId) -> Result<(), Error>;
    async fn delete_cert(&self, id: ShortId) -> Result<(), Error>;
    async fn load_acmes(&self) -> Vec<AcmeEntry>;
    async fn load_certs(&self) -> Vec<Arc<Cert>>;

    /// The named DNS credentials without their secrets.
    async fn load_dns_credentials(&self) -> Result<Vec<DnsCredentialInfo>, Error>;

    /// Seals and stores the credentials of one name. The name of a stored credential must
    /// stay unique.
    async fn save_dns_credential(
        &self,
        id: ShortId,
        name: &str,
        provider: &DnsProvider,
    ) -> Result<(), Error>;

    async fn delete_dns_credential(&self, id: ShortId) -> Result<(), Error>;

    /// The credentials behind a reference, or `None` when the id names no credential.
    async fn dns_provider_of(&self, id: ShortId) -> Result<Option<DnsProvider>, Error>;
    async fn add_account(
        &self,
        name: &str,
        password: &str,
        totp: bool,
        role: Role,
    ) -> Result<Account, Error>;

    /// Checks a sign-in. A passkey must come from the origin of the public address of the panel,
    /// or from its own stored origin when no public address is set.
    async fn verify_account(
        &self,
        request: LoginRequest,
        public_url: Option<&PublicUrl>,
    ) -> Result<LoginResponse, Error>;

    /// Every account by its user name.
    async fn load_accounts(&self) -> Result<HashMap<String, Account>, Error>;

    /// Changes the accounts and returns whether `edit` changed one. No other change comes between
    /// the read and the save, so a check that `edit` makes holds for the saved accounts. An error
    /// of `edit` saves nothing.
    async fn edit_accounts(&self, edit: AccountEdit<'_>) -> Result<bool, Error>;
    async fn save_cdn_ranges(&self, ranges: &CdnRanges) -> Result<(), Error>;
    async fn load_cdn_ranges(&self) -> Option<CdnRanges>;

    /// The downloaded app store catalog. `None` when no download replaced the embedded one.
    async fn save_app_store(&self, catalog: &StoreCatalog) -> Result<(), Error>;
    async fn load_app_store(&self) -> Option<StoreCatalog>;

    /// The downloaded engine catalog. `None` when no download replaced the embedded one.
    async fn save_engines(
        &self,
        catalog: &r3v3rs3_api::platform::EnginesCatalog,
    ) -> Result<(), Error>;
    async fn load_engines(&self) -> Option<r3v3rs3_api::platform::EnginesCatalog>;

    /// The keys of the certificate events that the webhook got. A storage without them sends the
    /// notifications again after a restart.
    async fn load_sent_notifications(&self) -> HashSet<String> {
        HashSet::new()
    }

    /// Replaces the keys of the certificate events that the webhook got. Only the leader calls it.
    async fn save_sent_notifications(&self, _keys: &HashSet<String>) -> Result<(), Error> {
        Ok(())
    }

    /// Stores the ACME challenges that every node of a cluster serves. A single server keeps them
    /// in memory only.
    async fn save_challenges(&self, _challenges: &ServedChallenges) -> Result<(), Error> {
        Ok(())
    }

    /// The challenges in the storage. `None` when the storage keeps no challenges.
    async fn load_challenges(&self) -> Option<ServedChallenges> {
        None
    }

    /// Records that this node serves the challenges.
    async fn ack_challenges(&self, _challenges: &ServedChallenges) -> Result<(), Error> {
        Ok(())
    }

    /// Waits until the other nodes serve the challenges.
    async fn wait_for_challenges(&self, _challenges: &ServedChallenges) {}

    /// The sessions of the admin API and the proxies. A cluster storage shares them between the
    /// nodes.
    fn session_backend(self: Arc<Self>) -> Arc<dyn SessionBackend> {
        Arc::new(LocalSessions::default())
    }

    /// The exchange of rate limit counts with the other nodes. `None` without a cluster.
    fn rate_count_exchange(self: Arc<Self>) -> Option<Arc<dyn RateCountExchange>> {
        None
    }

    /// The store of the cached responses that the nodes share. `None` without a cluster, and when
    /// `cluster.share_cache` is off.
    fn shared_cache_store(self: Arc<Self>) -> Option<Arc<dyn SharedCacheStore>> {
        None
    }

    /// The audit log that the nodes of a cluster share. `None` keeps the audit log in the log
    /// database of the server.
    fn audit_store(self: Arc<Self>) -> Option<Arc<dyn AuditStore>> {
        None
    }

    /// Purges the cache of the proxy on the other nodes. `at` is the purge time in Unix
    /// milliseconds.
    async fn purge_shared_cache(&self, _proxy: ShortId, _at: u64) -> Result<(), Error> {
        Ok(())
    }

    /// The last cache purge time of each proxy.
    async fn load_cache_purges(&self) -> HashMap<ShortId, u64> {
        HashMap::new()
    }

    /// Deletes the shared responses that expired. Only the leader calls it.
    async fn remove_expired_shared_responses(&self) {}
}
