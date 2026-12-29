use super::acme_list::AcmeList;
use super::acme_schedule::AcmeSchedule;
use super::connection::{self, HttpChallenges};
use super::discovery::{self, DiscoveryRegistry, DiscoveryTasks};
use super::held::HeldListeners;
use super::platform_restart::{AfterRestart, Call, Replacement};
use super::proxy_list::ProxyList;
use super::quic::QuicListenerPool;
use super::rpc::proxies::validate_proxy;
use super::udp::UdpListenerPool;
use super::{port_list::PortList, rpc::RpcCallback, tcp::TcpListenerPool};
use crate::accounts::{AccountDirectory, Caller};
use crate::audit::{AuditLog, AuditRecord, AuditStore, DAY_MS};
use crate::certs::acme::{AcmeEntry, AcmeOrder, AcmeTarget};
use crate::certs::alpn::{ChallengeCerts, TlsAlpnChallenge, challenge_config};
use crate::certs::cert_list::CertList;
use crate::certs::challenges::ServedChallenges;
use crate::clock::unix_ms;
use crate::config::storage::Storage;
use crate::discovery::{DiscoveredProxy, DiscoverySnapshot};
use crate::ipc::WorkerStatus;
use crate::ipc::{ListenerMeta, QuarantineChange, WorkerCommand, WorkerSnapshot};
use crate::kv::http::ApiClient;
use crate::log::DatabaseLayer;
use crate::notify::{Notification, Notifier, certificate_notifications};
use crate::platform::PlatformHandle;
use crate::proxy::http::SessionService;
use crate::proxy::tls::upstream_client_config;
use crate::running::RunningWork;
use crate::security::{ban::SharedIpBans, login_attempts::SharedLoginAttempts};
use crate::sessions::SessionBackend;
use crate::worker_stats;
use crate::{
    command::ServerCommand,
    proxy::{PortContext, PortContextKind, ProxyRegistries},
};
use quinn::Incoming;
use r3v3rs3_api::access_list::{AccessListEntry, apply_access_lists};
use r3v3rs3_api::app::{AppConfig, AppInfo, WorkerEntry, WorkerStatusEntry, WorkerStatusReport};
use r3v3rs3_api::app_proxy::AppProxySettings;
use r3v3rs3_api::discovery::{DiscoveryProvider, DiscoveryState, DiscoveryStatus};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::event::ServerEvent;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::port::PortEntry;
use r3v3rs3_api::proxy::{Proxy, ProxyEntry, ProxyKind};
use r3v3rs3_api::quarantine::QuarantinedIpEntry;
use rand::seq::IndexedRandom;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::select;
use tokio::{
    net::TcpStream,
    sync::{broadcast, mpsc, watch},
};
use tokio_rustls::rustls::ServerConfig;
use tracing::{Instrument, Level, error, info, span, warn};
use x509_parser::time::ASN1Time;

/// Wait time before re-attempting a failed certificate notification.
const FAILED_NOTIFICATION_COOLDOWN: Duration = Duration::from_secs(60);

/// The time that the worker has to take the ACME challenges before the ACME server checks them.
const WORKER_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ServerState {
    pub proxies: ProxyList,
    /// The access lists with the hashes of their secrets.
    pub access_lists: Vec<AccessListEntry>,
    pub certs: CertList,
    pub acmes: AcmeList,
    pub ports: PortList,
    pub storage: Arc<dyn Storage>,
    sessions: Arc<SessionService>,
    pub registries: ProxyRegistries,
    config: AppConfig,
    tcp_pool: TcpListenerPool,
    udp_pool: UdpListenerPool,
    quic_pool: QuicListenerPool,
    /// The sockets of the ports while a worker serves them. The pools are empty then.
    held: Option<HeldListeners>,
    /// True once the server stops. The listeners are closed and stay closed.
    draining: bool,
    http_challenges: HttpChallenges,
    /// The TLS config of the active TLS-ALPN-01 challenges.
    tls_alpn_challenge: Option<Arc<ServerConfig>>,
    tls_alpn_challenges: Vec<TlsAlpnChallenge>,
    acme_schedule: AcmeSchedule,
    command_sender: mpsc::Sender<ServerCommand>,
    br_sender: broadcast::Sender<ServerEvent>,
    callback_sender: mpsc::Sender<RpcCallback>,
    broadcast_events: bool,
    discovery: DiscoveryRegistry,
    discovery_tasks: DiscoveryTasks,
    /// Whether this process runs the periodic tasks. The worker process does not.
    leader: bool,
    session_backend: Arc<dyn SessionBackend>,
    /// The accounts without their secrets, for the admin API and the proxy authentication.
    accounts: watch::Sender<Arc<AccountDirectory>>,
    audit: Arc<AuditLog>,
    /// The id that the running RPC method generated, for its audit log entry.
    created_id: Option<ShortId>,
    /// The day of the last audit log cleanup, in days after the Unix epoch.
    audit_cleaned_day: u64,
    /// Sends the webhook notifications in the background.
    notifier: Notifier,
    /// The keys of the certificate events that the webhook got.
    sent_notifications: HashSet<String>,
    /// The in-flight or cooling-down certificate notifications and when they were dispatched.
    notification_attempts: HashMap<String, Instant>,
    /// True while the background SQLite log cleanup task is running.
    log_cleanup_running: Arc<AtomicBool>,
    /// The platform that runs now. A task that outlives a restart of the platform subscribes.
    platform: watch::Sender<PlatformHandle>,
    /// Set while a task restarts the platform. `platform` keeps the old one until then.
    platform_restart: Option<AfterRestart>,
    /// The platform that the restart opened, until the server loop installs it.
    opened_platform: watch::Sender<Option<PlatformHandle>>,
    /// The listeners of the admin API that still answer a request.
    admin_listeners: RunningWork,
    /// The directory that holds the config files, the platform database and its key.
    config_dir: PathBuf,
    /// What the supervised worker serves, as its supervisor reports it.
    worker_status: Option<WorkerEntry>,
    /// Carries the commands of the master to its worker in the workers mode.
    worker_link: Option<mpsc::Sender<WorkerCommand>>,
    /// The ACME challenges that the worker answers, as its supervisor reports them.
    worker_challenges: watch::Sender<ServedChallenges>,
    /// The last GeoIP database update, which can still run.
    pub(super) geoip_update: Option<super::rpc::geoip::GeoIpUpdate>,
    /// The tag of the newest release, when it is newer than this build.
    update_available: Option<String>,
    /// The check interval that the update check task reads again on every round.
    update_interval: watch::Sender<std::time::Duration>,
    /// Keeps the host firewall table; only the master has it.
    firewall: Option<crate::firewall_control::FirewallControl>,
    /// Keeps the tproxy table and policy route of range and transparent ports; only the master
    /// has it.
    tproxy: Option<crate::tproxy::TproxyControl>,
    /// The host ports of the running apps of the local target, from the platform.
    app_host_ports: Vec<r3v3rs3_api::firewall::HostPort>,
}

pub enum Received {
    Tcp(usize, TcpStream),
    Udp(usize, usize, crate::proxy::udp::UdpDatagram),
    Quic(usize, Box<Incoming>),
}

/// The role of this process. A worker serves listeners and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerRole {
    Master,
    Worker,
}

/// The empty listener pools of a process. A worker opens no socket itself.
fn listener_pools(role: ServerRole) -> (TcpListenerPool, UdpListenerPool, QuicListenerPool) {
    match role {
        ServerRole::Master => (
            TcpListenerPool::new(),
            UdpListenerPool::new(),
            QuicListenerPool::new(),
        ),
        ServerRole::Worker => (
            TcpListenerPool::adopting(),
            UdpListenerPool::adopting(),
            QuicListenerPool::adopting(),
        ),
    }
}

/// Logs a write that the server cannot report to a caller.
fn log_save_error(result: Result<(), Error>) {
    if let Err(err) = result {
        error!(%err, "failed to save the server state");
    }
}

/// The settings that the storage keeps. An earlier version could save a zero that breaks the server,
/// so the default replaces it.
async fn load_config(storage: &dyn Storage) -> AppConfig {
    let mut config = storage.load_app_config().await;
    for setting in config.replace_zero_durations() {
        error!(setting, "the saved setting is zero, using its default");
    }
    config
}

/// The proxies that the storage keeps, with sealed credentials. Discovered proxies are not saved,
/// so a source in the storage comes from a manual edit and is removed.
fn manual_proxies(mut proxies: Vec<ProxyEntry>) -> Vec<ProxyEntry> {
    proxies.retain(|entry| !entry.is_discovered());
    for entry in &mut proxies {
        if let Err(err) = super::credentials::seal_proxy(&mut entry.proxy) {
            error!(id = %entry.id, %err, "invalid proxy credentials");
        }
    }
    proxies
}

/// Puts the stored proxy settings of its app on a generated proxy. A preview uses the settings of
/// the app that it previews, so it is not open when that app asks for a password.
fn put_app_settings(settings: &HashMap<ShortId, AppProxySettings>, proxy: &mut DiscoveredProxy) {
    let app = proxy.source.settings_app();
    if let Some(settings) = app.and_then(|app| settings.get(&app)) {
        settings.apply(&mut proxy.definition.kind);
    }
}

/// Gives an HTTP proxy the IP filters and the authentication of its access lists.
fn with_access_lists(mut entry: ProxyEntry, lists: &[AccessListEntry]) -> ProxyEntry {
    if let ProxyKind::Http(http) = &mut entry.proxy.kind {
        for list in apply_access_lists(http, lists) {
            warn!(proxy = %entry.id, access_list = %list, "the access list does not exist, so the proxy rejects every client");
        }
    }
    entry
}

/// The account directory of the storage. `None` when the storage cannot load the accounts.
async fn load_account_directory(storage: &dyn Storage) -> Option<AccountDirectory> {
    match storage.load_accounts().await {
        Ok(accounts) => Some(AccountDirectory::new(&accounts)),
        Err(err) => {
            error!(%err, "failed to load the accounts");
            None
        }
    }
}

/// Replaces the credential reference of the entry with the stored provider. An entry that
/// carries its provider inline stays as it is.
async fn resolve_dns_credential(
    storage: &dyn Storage,
    mut entry: AcmeEntry,
) -> Result<AcmeEntry, Error> {
    let provider = match entry.acme.dns_credential {
        Some(id) => storage.dns_provider_of(id).await?,
        None => None,
    };
    entry.resolve_dns_credential(provider)?;
    Ok(entry)
}

/// The TLS config that answers the TLS-ALPN-01 challenges. `None` without a challenge.
fn tls_alpn_config(challenges: &[TlsAlpnChallenge]) -> Option<Arc<ServerConfig>> {
    if challenges.is_empty() {
        return None;
    }
    match ChallengeCerts::new(challenges) {
        Ok(certs) => Some(challenge_config(Arc::new(certs))),
        Err(err) => {
            error!(%err, "failed to build the TLS-ALPN-01 challenge certificates");
            None
        }
    }
}

/// Waits until the worker answers the challenges on its ports. The order goes on after the
/// timeout, because the ACME server then names the challenge that failed.
async fn wait_for_worker(
    mut served: watch::Receiver<ServedChallenges>,
    challenges: &ServedChallenges,
) {
    let wait = served.wait_for(|served| served.contains(challenges));
    let served = matches!(
        tokio::time::timeout(WORKER_CHALLENGE_TIMEOUT, wait).await,
        Ok(Ok(_))
    );
    if !served {
        warn!("the worker did not take the ACME challenges in time");
    }
}

impl ServerState {
    pub async fn new(
        storage: Arc<dyn Storage>,
        audit_store: Arc<dyn AuditStore>,
        config_dir: &Path,
        command_sender: mpsc::Sender<ServerCommand>,
        callback_sender: mpsc::Sender<RpcCallback>,
        br_sender: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self::build(
            ServerRole::Master,
            storage,
            audit_store,
            config_dir,
            command_sender,
            callback_sender,
            br_sender,
            Vec::new(),
        )
        .await
    }

    /// A master that takes the listeners of the process before it over, after an upgrade.
    pub async fn new_inheriting(
        storage: Arc<dyn Storage>,
        audit_store: Arc<dyn AuditStore>,
        config_dir: &Path,
        command_sender: mpsc::Sender<ServerCommand>,
        callback_sender: mpsc::Sender<RpcCallback>,
        br_sender: broadcast::Sender<ServerEvent>,
        listeners: Vec<crate::fdmanifest::ListenerFd>,
    ) -> Self {
        Self::build(
            ServerRole::Master,
            storage,
            audit_store,
            config_dir,
            command_sender,
            callback_sender,
            br_sender,
            listeners,
        )
        .await
    }

    /// A worker process serves the listeners that the master hands over. It runs no platform, no
    /// discovery, no ACME orders and no leader tasks; the master owns all of them.
    pub async fn new_worker(
        storage: Arc<dyn Storage>,
        audit_store: Arc<dyn AuditStore>,
        config_dir: &Path,
        command_sender: mpsc::Sender<ServerCommand>,
        callback_sender: mpsc::Sender<RpcCallback>,
        br_sender: broadcast::Sender<ServerEvent>,
        listeners: Vec<crate::fdmanifest::ListenerFd>,
    ) -> Self {
        Self::build(
            ServerRole::Worker,
            storage,
            audit_store,
            config_dir,
            command_sender,
            callback_sender,
            br_sender,
            listeners,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build(
        role: ServerRole,
        storage: Arc<dyn Storage>,
        audit_store: Arc<dyn AuditStore>,
        config_dir: &Path,
        command_sender: mpsc::Sender<ServerCommand>,
        callback_sender: mpsc::Sender<RpcCallback>,
        br_sender: broadcast::Sender<ServerEvent>,
        listeners: Vec<crate::fdmanifest::ListenerFd>,
    ) -> Self {
        let config = load_config(storage.as_ref()).await;
        let audit = Arc::new(AuditLog::new(audit_store, String::new()));
        let platform = if role == ServerRole::Worker {
            PlatformHandle::Disabled
        } else {
            PlatformHandle::start(
                &config,
                config_dir,
                command_sender.clone(),
                audit.clone(),
                storage.sqlite_pool(),
            )
            .await
        };
        let _ = br_sender.send(ServerEvent::AppConfigUpdated {
            config: Box::new(config.masked()),
        });

        if let Some(ranges) = storage.load_cdn_ranges().await {
            crate::cdn::install(ranges);
        }
        if let Some(catalog) = storage.load_app_store().await {
            crate::appstore::install(catalog);
        }
        if let Some(catalog) = storage.load_engines().await {
            crate::engines::install(catalog);
        }
        crate::proxy::http::affinity::init_from_config_dir(config_dir);

        let certs = storage.load_certs().await;
        let acmes = storage.load_acmes().await;
        let proxies = manual_proxies(storage.load_proxies().await);
        let access_lists = storage.load_access_lists().await;
        let sent_notifications = storage.load_sent_notifications().await;

        let mut ports = PortList::default();
        for entry in storage.load_ports().await {
            match PortContext::new(entry, &config.http2, &config.http3) {
                Ok(ctx) => {
                    ports.update(ctx);
                }
                Err(err) => {
                    error!(%err, "failed to create proxy state");
                }
            };
        }

        // Without the accounts the directory is empty, so no account passes until a reload.
        let directory = load_account_directory(storage.as_ref()).await;
        let accounts = watch::Sender::new(Arc::new(directory.unwrap_or_default()));
        let session_backend = storage.clone().session_backend();
        let sessions = Arc::new(SessionService::new(
            storage.clone(),
            session_backend.clone(),
            accounts.subscribe(),
            config.admin.clone(),
        ));
        let leader = role == ServerRole::Master;
        let check_interval = config.upgrade.check_interval;
        let (tcp_pool, udp_pool, quic_pool) = listener_pools(role);
        let mut this = Self {
            proxies: proxies.into_iter().collect(),
            access_lists,
            certs: CertList::new(certs).await,
            acmes: acmes.into_iter().collect(),
            ports,
            storage,
            sessions,
            registries: ProxyRegistries {
                config_dir: config_dir.to_path_buf(),
                ..ProxyRegistries::default()
            },
            config,
            tcp_pool,
            udp_pool,
            quic_pool,
            held: None,
            draining: false,
            http_challenges: HttpChallenges::default(),
            tls_alpn_challenge: None,
            tls_alpn_challenges: Vec::new(),
            acme_schedule: AcmeSchedule::default(),
            command_sender,
            br_sender,
            callback_sender,
            broadcast_events: false,
            discovery: DiscoveryRegistry::default(),
            discovery_tasks: DiscoveryTasks::default(),
            leader,
            session_backend,
            accounts,
            audit,
            created_id: None,
            audit_cleaned_day: 0,
            notifier: Notifier::spawn(),
            sent_notifications,
            notification_attempts: HashMap::new(),
            log_cleanup_running: Arc::new(AtomicBool::new(false)),
            platform: watch::Sender::new(platform),
            platform_restart: None,
            opened_platform: watch::Sender::new(None),
            admin_listeners: RunningWork::default(),
            config_dir: config_dir.to_path_buf(),
            worker_status: None,
            worker_link: None,
            worker_challenges: watch::Sender::default(),
            geoip_update: None,
            update_available: None,
            update_interval: watch::Sender::new(check_interval),
            firewall: leader
                .then(|| crate::firewall_control::FirewallControl::spawn("/etc/ssh".into())),
            tproxy: leader.then(crate::tproxy::TproxyControl::spawn),
            app_host_ports: Vec::new(),
        };
        this.initialize(role, listeners).await;
        this
    }

    /// Shares the counters and the cache, adopts the listeners of a worker and loads the
    /// stored state into the registries.
    async fn initialize(
        &mut self,
        role: ServerRole,
        listeners: Vec<crate::fdmanifest::ListenerFd>,
    ) {
        if let Some(exchange) = self.storage.clone().rate_count_exchange() {
            self.registries
                .limiters
                .start_sharing(exchange, std::time::Duration::from_secs(1));
        }
        if let Some(store) = self.storage.clone().shared_cache_store() {
            self.registries.caches.start_sharing(store);
        }
        self.registries
            .srv
            .set_nameserver(self.config.upstream_dns_resolver);
        self.registries
            .geoip
            .reload_or_fallback(self.config.geoip.database.as_deref(), &self.config_dir);
        self.registries
            .quarantine
            .update_config(self.config.auto_quarantine.clone());
        let themes = if self.config.error_page_themes.is_empty() {
            r3v3rs3_api::error_page_theme::default_builtin_themes()
        } else {
            self.config.error_page_themes.clone()
        };
        self.registries.error_page_themes.store(Arc::new(themes));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<QuarantinedIpEntry>();
        self.registries.quarantine.set_notifier(tx);
        let running_platform = self.platform.subscribe();
        tokio::spawn(async move {
            while let Some(entry) = rx.recv().await {
                let platform = running_platform.borrow().clone();
                let summary = format!("IP {} auto-quarantined: {}", entry.ip, entry.reason);
                let payload = serde_json::json!({
                    "ip": entry.ip.to_string(),
                    "reason": entry.reason,
                    "violations": entry.violations,
                    "banned_at": entry.banned_at,
                    "banned_until": entry.banned_until,
                    "remaining_seconds": entry.remaining_seconds,
                });
                platform
                    .dispatch_webhook_event(
                        r3v3rs3_api::webhook::WebhookEvent::SecurityThreatDetected,
                        summary,
                        payload,
                    )
                    .await;
            }
        });
        self.adopt_listeners(listeners);
        self.load_challenges().await;
        self.sync_port_pools().await;
        // The table survives a restart, but a port list changed while the server was down must
        // reach it, so the start applies it once.
        self.sync_firewall(self.config.firewall.enabled);
        self.sync_tproxy();
        self.update_certs().await;
        self.publish_proxies();
        self.update_acmes().await;
        self.reload_proxies().await;
        if role == ServerRole::Master {
            for provider in DiscoveryProvider::ALL {
                self.restart_discovery(provider).await;
            }
            // The master runs the periodic tasks of the leader, so its first background run
            // does not wait.
            self.run_leader_tasks().await;
        }
    }

    pub async fn handle_command(&mut self, cmd: ServerCommand) {
        match cmd {
            ServerCommand::AddCert { cert } => {
                self.add_issued_cert(cert).await;
            }
            ServerCommand::SetBroadcastEvents { enabled } => {
                self.broadcast_events = enabled;
            }
            ServerCommand::AddAcmeOrders { orders } => {
                self.continue_http_challenges(orders).await;
            }
            ServerCommand::AcmeOrderFinished { target, error } => {
                self.finish_acme_order(target, error).await;
            }
            ServerCommand::CallMethod { id, arg, caller } => {
                let method = arg;
                self.answer_call(Call { id, method, caller }).await;
            }
            ServerCommand::SetCdnRanges { ranges } => {
                // Only the master installs the new ranges and stores them.
                if self.leader && crate::cdn::install(ranges.clone()) {
                    log_save_error(self.storage.save_cdn_ranges(&ranges).await);
                }
            }
            ServerCommand::SetAppStore { catalog } => {
                // Only the master installs the new catalog and stores it.
                if self.leader && crate::appstore::install(catalog.clone()) {
                    log_save_error(self.storage.save_app_store(&catalog).await);
                }
            }
            ServerCommand::SetEngines { catalog } => {
                // Only the master installs the new catalog and stores it.
                if self.leader && crate::engines::install(catalog.clone()) {
                    log_save_error(self.storage.save_engines(&catalog).await);
                }
            }
            ServerCommand::CheckGeoIpUpdate => {
                if self.leader {
                    let mut wrapper = crate::server::rpc::RpcWrapper::new(
                        crate::server::rpc::geoip::PeriodicGeoIpUpdateCheck,
                    );
                    let _ = self
                        .call_method(&crate::accounts::Caller::system(), &mut wrapper)
                        .await;
                }
            }
            ServerCommand::WorkerApply { listeners, applied } => {
                self.apply_worker_state(listeners).await;
                if let Some(applied) = applied {
                    let _ = applied.send(());
                }
            }
            ServerCommand::SuspendListeners => {
                self.suspend_listeners().await;
            }
            ServerCommand::WorkerConfigSnapshot { reply } => {
                let _ = reply.send(self.worker_snapshot()).await;
            }
            ServerCommand::SetWorkerStatus { pid, status } => {
                self.set_worker_status(pid, status);
            }
            other => self.handle_status_command(other).await,
        }
    }

    /// Keeps what the worker reports. Its counters go into the metrics of this process, and the
    /// counters of the worker that it replaced stay there.
    fn set_worker_status(&mut self, pid: u32, status: Option<WorkerStatus>) {
        let entry = WorkerEntry {
            id: pid.to_string(),
            status: status.map(|status| {
                let totals = status.counters.totals.clone();
                worker_stats::report(pid, status.counters);
                WorkerStatusEntry {
                    pid: status.pid,
                    uptime_secs: status.uptime_secs,
                    open_connections: status.open_connections,
                    counters: totals,
                }
            }),
        };
        let previous = self.worker_status.replace(entry);
        let ended = previous
            .and_then(|entry| entry.id.parse().ok())
            .filter(|previous| *previous != pid);
        if let Some(ended) = ended {
            worker_stats::end(ended);
        }
    }

    /// Handles the commands that report a state from outside the server loop.
    async fn handle_status_command(&mut self, cmd: ServerCommand) {
        match cmd {
            ServerCommand::SetAppHostPorts { ports } => {
                if self.app_host_ports != ports {
                    self.app_host_ports = ports;
                    self.sync_firewall(self.config.firewall.enabled);
                }
            }
            ServerCommand::SetUpdateAvailable { tag } => {
                if self.update_available != tag {
                    self.update_available = tag.clone();
                    let _ = self.br_sender.send(ServerEvent::UpdateAvailable { tag });
                }
            }
            other => self.handle_topology_command(other).await,
        }
    }

    /// Handles the commands that change where the proxies get their state from.
    async fn handle_topology_command(&mut self, cmd: ServerCommand) {
        match cmd {
            ServerCommand::SetDiscovery { snapshot } => {
                self.set_discovery(snapshot).await;
            }
            ServerCommand::CheckDiscoveredProxy { proxy, reply } => {
                // A caller that went away needs no answer.
                let _ = reply.send(self.check_discovered_proxy(*proxy).await);
            }
            ServerCommand::SrvUpdated { name } => {
                info!(name, "reloading the proxies for the new SRV targets");
                self.reload_proxies().await;
            }
            ServerCommand::Notify { notification } => self.notify(notification),
            ServerCommand::CertificateNotificationDelivered { key } => {
                self.record_certificate_notification_sent(key).await;
            }
            other => self.handle_worker_command(other).await,
        }
    }

    /// Handles the commands that keep the sockets, the quarantine, the GeoIP database and the ACME
    /// challenges of the master and its worker equal.
    async fn handle_worker_command(&mut self, cmd: ServerCommand) {
        match cmd {
            ServerCommand::SetWorkerLink { sender } => self.worker_link = Some(sender),
            ServerCommand::WorkerServes {
                challenges,
                listeners,
            } => {
                self.worker_challenges.send_replace(challenges);
                self.release_listeners(&listeners).await;
            }
            ServerCommand::GeoIpUpdated if self.leader => {
                self.forward_to_worker(WorkerCommand::ReloadGeoIp);
            }
            ServerCommand::GeoIpUpdated => self
                .registries
                .geoip
                .reload_or_fallback(self.config.geoip.database.as_deref(), &self.config_dir),
            ServerCommand::ApplyQuarantine { change, notify } => {
                self.apply_quarantine_change(change, notify);
            }
            ServerCommand::SetQuarantineNotifier { sender } => {
                self.registries.quarantine.set_notifier(sender);
            }
            ServerCommand::ListenerManifest { reply } => {
                // A caller that went away needs no answer.
                let _ = reply.send(self.listener_manifest());
            }
            ServerCommand::ListenersHandedOver => self.quic_pool = QuicListenerPool::new(),
            // `handle_command` handles the other commands before it calls this method.
            _ => {}
        }
    }

    fn apply_quarantine_change(&self, change: QuarantineChange, notify: bool) {
        let quarantine = &self.registries.quarantine;
        match change {
            QuarantineChange::Add(entry) if notify => quarantine.record(&entry),
            QuarantineChange::Add(entry) => quarantine.restore(&entry),
            QuarantineChange::Remove(ip) => {
                quarantine.unban(&ip);
            }
        }
    }

    /// Passes a command of the master to its worker. The worker serves the ports in the workers
    /// mode, so a ban or a GeoIP database that stays in the master changes nothing.
    pub fn forward_to_worker(&self, command: WorkerCommand) {
        let Some(link) = &self.worker_link else {
            return;
        };
        // The server loop must not wait, so a full channel drops the command and logs it.
        if let Err(err) = link.try_send(command) {
            error!(%err, "failed to pass a command to the worker");
        }
    }

    /// The channel of the server loop, for a task that reports its end.
    pub(super) fn command_sender(&self) -> mpsc::Sender<ServerCommand> {
        self.command_sender.clone()
    }

    async fn record_certificate_notification_sent(&mut self, key: String) {
        self.notification_attempts.remove(&key);
        if self.sent_notifications.insert(key) {
            log_save_error(
                self.storage
                    .save_sent_notifications(&self.sent_notifications)
                    .await,
            );
        }
    }

    /// The tasks that the master runs at its start and at every background run.
    async fn run_leader_tasks(&mut self) {
        self.start_http_challenges().await;
        self.cleanup_audit_log().await;
        self.remove_expired_certs().await;
        self.notify_certificates().await;
        if let Err(err) = self.session_backend.remove_expired().await {
            error!(%err, "failed to remove the expired sessions");
        }
        self.storage.remove_expired_shared_responses().await;
    }

    /// Reports the workers that serve the ports. A worker without a live status stays listed
    /// as unreachable, so the admin API never hides a worker that stopped answering.
    pub fn workers_status(&self) -> WorkerStatusReport {
        WorkerStatusReport {
            mode: self.config.worker_mode,
            workers: self.worker_status.iter().cloned().collect(),
        }
    }

    pub fn session_backend(&self) -> Arc<dyn SessionBackend> {
        self.session_backend.clone()
    }

    pub fn login_attempts(&self) -> (SharedLoginAttempts, SharedIpBans) {
        (self.sessions.login_attempts(), self.sessions.ip_bans())
    }

    pub fn audit_log(&self) -> Arc<AuditLog> {
        self.audit.clone()
    }

    pub fn platform(&self) -> PlatformHandle {
        self.platform.borrow().clone()
    }

    /// The platform that runs, for a task that can outlive a restart of the platform.
    pub fn running_platform(&self) -> watch::Receiver<PlatformHandle> {
        self.platform.subscribe()
    }

    pub fn admin_listeners(&self) -> RunningWork {
        self.admin_listeners.clone()
    }

    pub fn sqlite_pool(&self) -> Option<sqlx::SqlitePool> {
        self.storage.sqlite_pool()
    }

    /// Deletes the audit log entries after the retention, once a day.
    async fn cleanup_audit_log(&mut self) {
        let now = unix_ms();
        let today = now / DAY_MS;
        if self.audit_cleaned_day == today {
            return;
        }
        let retention = self.config.log.audit_log_retention.as_millis();
        let retention = u64::try_from(retention).unwrap_or(u64::MAX);
        match self
            .audit
            .remove_before(now.saturating_sub(retention))
            .await
        {
            Ok(()) => self.audit_cleaned_day = today,
            Err(err) => error!("failed to remove the old audit log entries: {err:#}"),
        }
    }

    /// Sends a webhook notification for each certificate that expires within the warning time or
    /// has expired. Each event of a certificate is sent once after successful delivery.
    async fn notify_certificates(&mut self) {
        let Some(webhook) = self.config.notifications.webhook.clone() else {
            return;
        };
        let certs = self
            .certs
            .iter()
            .map(|cert| cert.info())
            .collect::<Vec<_>>();
        let now = i64::try_from(unix_ms() / 1000).unwrap_or(i64::MAX);
        let (notifications, current_keys) = certificate_notifications(
            &certs,
            &self.sent_notifications,
            now,
            self.config.notifications.cert_expiry_warning,
            "",
        );
        let pruned: HashSet<String> = self
            .sent_notifications
            .iter()
            .filter(|k| current_keys.contains(*k))
            .cloned()
            .collect();
        if pruned != self.sent_notifications {
            log_save_error(self.storage.save_sent_notifications(&pruned).await);
            self.sent_notifications = pruned;
        }
        self.notification_attempts.retain(|k, sent_at| {
            current_keys.contains(k) && sent_at.elapsed() < FAILED_NOTIFICATION_COOLDOWN
        });
        for (notification, key) in notifications {
            if let Some(sent_at) = self.notification_attempts.get(&key)
                && sent_at.elapsed() < FAILED_NOTIFICATION_COOLDOWN
            {
                continue;
            }
            self.notification_attempts
                .insert(key.clone(), Instant::now());
            let command = self.command_sender.clone();
            self.notifier
                .send_with_success(&webhook, notification, move || {
                    let _ =
                        command.try_send(ServerCommand::CertificateNotificationDelivered { key });
                });
        }
    }

    /// Queues a notification of the deployment platform when the settings name a webhook. The
    /// queue does not wait, so the server loop stays free.
    fn notify(&self, notification: Notification) {
        if let Some(webhook) = self.config.notifications.webhook.as_ref() {
            self.notifier.send(webhook, notification);
        }
    }

    /// Ends an ACME order. A failed order waits before the next attempt, and the leader sends a
    /// webhook notification about it.
    async fn finish_acme_order(&mut self, target: AcmeTarget, error: Option<String>) {
        self.acme_schedule
            .finish(&target, error.is_none(), Instant::now());
        let webhook = self
            .config
            .notifications
            .webhook
            .as_ref()
            .filter(|_| self.leader);
        if let (Some(webhook), Some(error)) = (webhook, error) {
            let notification = Notification::acme_order_failed("", &target, error);
            self.notifier.send(webhook, notification);
        }
        if self.acme_schedule.is_idle() {
            self.stop_http_challenges().await;
        }
    }

    /// The accounts without their secrets. The value changes when an account changes.
    pub fn account_directory(&self) -> watch::Receiver<Arc<AccountDirectory>> {
        self.accounts.subscribe()
    }

    /// Reloads the parts of the state that the configuration of the master replaces. Only the
    /// worker process receives this command, because only its storage is a memory storage.
    /// `listeners` are the new sockets of the master.
    async fn apply_worker_state(&mut self, listeners: Vec<crate::fdmanifest::ListenerFd>) {
        self.adopt_listeners(listeners);
        let app = load_config(self.storage.as_ref()).await;
        let geoip_changed = self.config.geoip != app.geoip;
        let themes_changed = self.config.error_page_themes != app.error_page_themes;
        self.registries
            .quarantine
            .update_config(app.auto_quarantine.clone());
        self.apply_config_registries(&app, geoip_changed, themes_changed)
            .await;
        // The ports read their limits from the settings, so they reload after them.
        self.config = app;
        self.load_challenges().await;
        self.reload_ports().await;
        // A new socket and a new challenge address need no change of the ports.
        self.sync_port_pools().await;
        self.reload_manual_proxies().await;
        self.reload_access_lists().await;
        self.reload_certs().await;
    }

    /// Duplicates of the listening sockets, for the worker or for the new process of an upgrade.
    fn listener_manifest(&self) -> std::io::Result<Vec<crate::fdmanifest::ListenerFd>> {
        let mut fds = self.tcp_pool.listener_fds()?;
        fds.extend(self.udp_pool.listener_fds()?);
        fds.extend(self.quic_pool.listener_fds()?);
        Ok(fds)
    }

    /// Stops accepting connections and keeps the sockets of the ports for the worker.
    async fn suspend_listeners(&mut self) {
        info!("the workers serve the ports, so this process stops accepting");
        let listeners = match self.listener_manifest() {
            Ok(listeners) => listeners,
            Err(err) => {
                error!(%err, "failed to keep the sockets of the ports, opening them again");
                Vec::new()
            }
        };
        self.tcp_pool = TcpListenerPool::new();
        self.udp_pool = UdpListenerPool::new();
        self.quic_pool = QuicListenerPool::new();
        self.held = Some(HeldListeners::new(listeners));
        self.sync_port_pools().await;
    }

    /// Opens and drops the sockets that this process keeps for its worker. `false` means that this
    /// process serves the ports itself. A server that stops opens no socket.
    fn update_held(&mut self) -> bool {
        if self.draining {
            return true;
        }
        let challenge_addrs = self.challenge_addrs();
        let Some(held) = &mut self.held else {
            return false;
        };
        let reserved = super::tcp::reserved_addrs(&challenge_addrs, self.ports.as_slice());
        held.update(self.ports.as_mut_slice(), &reserved);
        true
    }

    /// Closes the unused sockets that the worker let go. A port whose address one of them held
    /// opens now.
    async fn release_listeners(&mut self, worker: &[ListenerMeta]) {
        let released = self.held.as_mut().is_some_and(|held| held.release(worker));
        if released {
            log_save_error(self.update_ports().await);
        }
    }

    /// The configuration and the sockets that a worker process serves, and the addresses that it
    /// refuses.
    fn worker_snapshot(&mut self) -> WorkerSnapshot {
        WorkerSnapshot {
            config: self.worker_config(),
            listeners: self
                .held
                .as_mut()
                .map(HeldListeners::hand_over)
                .unwrap_or_default(),
            quarantined: self.registries.quarantine.list_quarantined(),
        }
    }

    pub(super) fn quarantine(&self) -> Arc<crate::security::AutoQuarantineTracker> {
        self.registries.quarantine.clone()
    }

    /// Takes over the quarantined addresses of the master, or of the process before an upgrade.
    pub(super) fn restore_quarantines(&self, quarantined: &[QuarantinedIpEntry]) {
        for entry in quarantined {
            self.registries.quarantine.restore(entry);
        }
    }

    /// The configuration that a worker process serves.
    pub fn worker_config(&self) -> crate::ipc::WorkerConfig {
        crate::ipc::WorkerConfig {
            ports: self.ports.entries().cloned().collect(),
            proxies: self.proxies.entries().cloned().collect(),
            access_lists: self.access_lists.clone(),
            certs: self
                .certs
                .iter()
                .map(|cert| crate::ipc::WorkerCert {
                    kind: cert.kind,
                    pem_chain: cert.pem_chain.clone(),
                    pem_key: cert.pem_key.clone(),
                })
                .collect(),
            app: self.config.clone(),
            challenges: self.served_challenges(),
            panels: crate::proxy::panel::announced(),
        }
    }

    /// Adds a new proxy to the proxy list of the account that created it. An account without a
    /// proxy list already sees every proxy.
    pub async fn grant_proxy(
        &mut self,
        username: &str,
        proxy: r3v3rs3_api::id::ShortId,
    ) -> Result<(), Error> {
        self.edit_accounts(|accounts| {
            let proxies = accounts
                .get_mut(username)
                .and_then(|account| account.proxies.as_mut());
            Ok(proxies.is_some_and(|proxies| proxies.insert(proxy)))
        })
        .await
    }

    /// Removes a deleted proxy from the proxy lists of the accounts.
    pub async fn revoke_proxy(&mut self, proxy: r3v3rs3_api::id::ShortId) -> Result<(), Error> {
        self.edit_accounts(|accounts| {
            // Every list is visited, so `any` is wrong here: it stops at the first removal.
            let mut changed = false;
            for proxies in accounts
                .values_mut()
                .filter_map(|account| account.proxies.as_mut())
            {
                changed |= proxies.remove(&proxy);
            }
            Ok(changed)
        })
        .await
    }

    /// Saves the accounts when `edit` changes them, and reads the directory again. An error of
    /// `edit` saves nothing.
    pub async fn edit_accounts(
        &mut self,
        edit: impl FnOnce(
            &mut std::collections::HashMap<String, r3v3rs3_api::auth::Account>,
        ) -> Result<bool, Error>
        + Send,
    ) -> Result<(), Error> {
        if self.storage.edit_accounts(Box::new(edit)).await? {
            self.reload_accounts().await;
        }
        Ok(())
    }

    /// Reads the accounts again. A failed read keeps the directory.
    pub async fn reload_accounts(&mut self) {
        let Some(directory) = load_account_directory(self.storage.as_ref()).await else {
            return;
        };
        self.accounts.send_if_modified(|current| {
            if **current == directory {
                return false;
            }
            *current = Arc::new(directory);
            true
        });
    }

    async fn reload_certs(&mut self) {
        let certs = self.storage.load_certs().await;
        if self.certs.replace_stored(certs) {
            self.update_certs().await;
            self.reload_proxies().await;
        }
    }

    async fn reload_ports(&mut self) {
        let entries = self.storage.load_ports().await;
        let ids = entries.iter().map(|entry| entry.id).collect::<HashSet<_>>();
        let removed = self
            .ports
            .entries()
            .map(|entry| entry.id)
            .filter(|id| !ids.contains(id))
            .collect::<Vec<_>>();
        let mut changed = false;
        for id in removed {
            changed |= self.ports.delete(id);
        }
        for entry in entries {
            match PortContext::new(entry, &self.config.http2, &self.config.http3) {
                Ok(ctx) => changed |= self.ports.update(ctx),
                Err(err) => error!(%err, "failed to create proxy state"),
            }
        }
        if changed {
            log_save_error(self.update_ports().await);
            self.reload_proxies().await;
        }
    }

    async fn reload_manual_proxies(&mut self) {
        let entries = manual_proxies(self.storage.load_proxies().await);
        if self.proxies.replace_manual(entries) {
            self.publish_proxies();
            self.reload_proxies().await;
        }
    }

    /// Adds a certificate that an ACME order issued. The server uses the certificate even when the
    /// storage cannot save it.
    async fn add_issued_cert(&mut self, cert: Arc<crate::certs::Cert>) {
        log_save_error(self.storage.save_cert(&cert).await);
        self.certs.add(cert);
        self.update_certs().await;
        self.reload_proxies().await;
    }

    /// Runs an RPC method and sends its answer. A method that needs the platform waits while the
    /// platform restarts, and the call that started the restart gets its answer after it.
    async fn answer_call(&mut self, mut call: Call) {
        let restarting = self.platform_restart.is_some();
        if call.method.waits_for_platform()
            && let Some(restart) = &mut self.platform_restart
        {
            restart.calls.push(call);
            return;
        }
        let result = self.call_method(&call.caller, call.method.as_mut()).await;
        let answer = RpcCallback {
            id: call.id,
            result,
        };
        match &mut self.platform_restart {
            Some(restart) if !restarting => restart.answer = Some(answer),
            _ => self.send_answer(answer).await,
        }
    }

    async fn send_answer(&self, answer: RpcCallback) {
        // An admin API that is gone needs no answer.
        let _ = self.callback_sender.send(answer).await;
    }

    /// Runs an RPC method when the role of the caller allows it. A method that changes the stored
    /// state fails before it changes anything when the storage cannot write. A successful call
    /// adds the audit log entry of the method.
    async fn call_method(
        &mut self,
        caller: &Caller,
        method: &mut dyn super::rpc::ErasedRpcMethod,
    ) -> Result<Box<dyn std::any::Any + Send + Sync>, Error> {
        caller.authorize(method.permission())?;
        if let Some(proxy) = method.proxy_scope() {
            caller.ensure_visible(proxy)?;
        }
        if method.mutates() {
            self.storage.ensure_writable().await?;
        }
        let record = method.audit();
        self.created_id = None;
        let output = method.call(self, caller).await?;
        if let Some(record) = record {
            self.record_audit(caller, record);
        }
        Ok(output)
    }

    /// Records a change of an account. The calls of the admin API itself have no account, so they
    /// are not recorded.
    fn record_audit(&self, caller: &Caller, mut record: AuditRecord) {
        if caller.username.is_empty() {
            return;
        }
        if record.resource_id.is_none() {
            record.resource_id = self.created_id.map(|id| id.to_string());
        }
        self.audit.record(&caller.username, caller.client, record);
    }

    /// Stops the task of the provider, removes its proxies and starts it again with the current
    /// settings.
    async fn restart_discovery(&mut self, provider: DiscoveryProvider) {
        if self.discovery_tasks.stop(provider) || self.discovery.contains(provider) {
            self.clear_discovery(provider).await;
        }
        if !discovery::is_enabled(&self.config.discovery, provider) {
            return;
        }
        let client = match self.discovery_client(provider) {
            Ok(client) => client,
            Err(err) => return self.set_discovery_error(provider, err.to_string()),
        };
        let config = self.config.discovery.clone();
        let command = self.command_sender.clone();
        self.discovery_tasks.start(provider, move |generation| {
            crate::discovery::spawn(provider, &config, client, command, generation)
        });
    }

    /// The API client of an enabled provider that reads an HTTP API.
    fn discovery_client(&self, provider: DiscoveryProvider) -> Result<Option<ApiClient>, Error> {
        let Some((endpoints, client_cert)) =
            discovery::api_settings(&self.config.discovery, provider)
        else {
            return Ok(None);
        };
        let endpoints = endpoints
            .into_iter()
            .map(discovery::parse_endpoint)
            .collect::<Result<Vec<_>, _>>()?;
        let tls = upstream_client_config(&self.certs, client_cert)?;
        Ok(Some(ApiClient::new(endpoints, Arc::new(tls))))
    }

    fn set_discovery_error(&mut self, provider: DiscoveryProvider, error: String) {
        error!(%provider, %error, "failed to start service discovery");
        self.discovery.update(DiscoverySnapshot {
            provider,
            generation: 0,
            state: DiscoveryState::Error,
            error: Some(error),
            proxies: Some(Vec::new()),
            certs: Vec::new(),
            issues: Vec::new(),
        });
        self.publish_discovery();
    }

    async fn clear_discovery(&mut self, provider: DiscoveryProvider) {
        self.discovery.remove(provider);
        let certs_changed = self.apply_discovery_certs(provider).await;
        let proxies_changed = self
            .proxies
            .replace_discovered(provider, Vec::new())
            .changed;
        self.finish_discovery_update(proxies_changed, certs_changed)
            .await;
    }

    async fn set_discovery(&mut self, snapshot: DiscoverySnapshot) {
        if !self
            .discovery_tasks
            .accepts(snapshot.provider, snapshot.generation)
        {
            return;
        }
        let provider = snapshot.provider;
        self.discovery.update(snapshot);
        let certs_changed = self.apply_discovery_certs(provider).await;
        // A failure keeps the present proxies, and `apply_discovery` reports it.
        let proxies_changed = self.apply_discovery(provider).await.unwrap_or(false);
        self.finish_discovery_update(proxies_changed, certs_changed)
            .await;
        self.start_http_challenges().await;
    }

    /// Saves the proxy settings of an app and puts them on its proxy at once.
    pub async fn commit_app_proxy_settings(
        &mut self,
        app: ShortId,
        settings: &AppProxySettings,
    ) -> Result<(), Error> {
        self.storage.save_app_proxy_settings(app, settings).await?;
        let applied = self.apply_discovery(DiscoveryProvider::Platform).await;
        self.finish_discovery_update(matches!(applied, Ok(true)), false)
            .await;
        applied.map(|_| ())
    }

    /// The proxy that the platform generated for an app, without the stored proxy settings.
    pub fn generated_app_proxy(&self, app: ShortId) -> Option<ProxyKind> {
        self.discovery
            .proxies(DiscoveryProvider::Platform)
            .into_iter()
            .find(|proxy| proxy.source.editable_app() == Some(app))
            .map(|proxy| proxy.definition.kind)
    }

    /// Whether the stored proxy settings of an app use a resource. An app without a running
    /// deployment has no proxy in the list, but it uses its settings again at its next deployment.
    pub async fn app_proxy_settings_use(
        &self,
        uses: impl Fn(&AppProxySettings) -> bool + Send,
    ) -> Result<bool, Error> {
        let settings = self.storage.load_app_proxy_settings().await?;
        Ok(settings.values().any(uses))
    }

    /// The proxies of a provider with the stored proxy settings of their apps.
    async fn discovered_proxies(
        &self,
        provider: DiscoveryProvider,
    ) -> Result<Vec<DiscoveredProxy>, Error> {
        let mut proxies = self.discovery.proxies(provider);
        if provider == DiscoveryProvider::Platform {
            let settings = self.storage.load_app_proxy_settings().await?;
            for proxy in &mut proxies {
                put_app_settings(&settings, proxy);
            }
        }
        Ok(proxies)
    }

    /// Reports proxy settings that cannot be read. Without them an app could lose its
    /// authentication, so its proxies stay as they are until the platform sends them again.
    fn report_unread_settings(&mut self, provider: DiscoveryProvider, err: &Error) {
        error!(%provider, %err, "the app proxies were not updated");
        self.discovery.set_error(provider, err.to_string());
        if let PlatformHandle::Ready(platform) = self.platform() {
            // A publish holds the lock of the sent list while it waits for this loop.
            tokio::spawn(async move { platform.resend_proxies().await });
        }
    }

    /// Sends the changed lists to the event subscribers and sets up the ports again.
    async fn finish_discovery_update(&mut self, proxies_changed: bool, certs_changed: bool) {
        if proxies_changed {
            self.publish_proxies();
        }
        if proxies_changed || certs_changed {
            self.reload_proxies().await;
        }
        self.publish_discovery();
    }

    /// Replaces the certificates of a provider with the certificates of its latest snapshot.
    /// Returns true when the certificate list changed.
    async fn apply_discovery_certs(&mut self, provider: DiscoveryProvider) -> bool {
        let certs = self.discovery.certs(provider);
        let changed = self.certs.replace_discovered(provider, certs);
        if changed {
            self.update_certs().await;
        }
        changed
    }

    /// Builds the proxies of a provider from its latest snapshot, the stored proxy settings of the
    /// apps and the current ports. Returns true when the proxy list changed. When the settings
    /// cannot be read, the present proxies stay and the status of the provider shows the error.
    async fn apply_discovery(&mut self, provider: DiscoveryProvider) -> Result<bool, Error> {
        let proxies = match self.discovered_proxies(provider).await {
            Ok(proxies) => proxies,
            Err(err) => {
                self.report_unread_settings(provider, &err);
                return Err(err);
            }
        };
        let ports = self.ports.entries().cloned().collect::<Vec<_>>();
        let built = discovery::build(
            provider,
            &proxies,
            &ports,
            self.ids_not_owned_by(provider),
            |proxy| self.validate_discovered_proxy(proxy),
        );
        let mut issues = built.issues;
        let (entries, seal_issues) = self.discovery.seal(provider, built.entries).await;
        issues.extend(seal_issues);
        let update = self.proxies.replace_discovered(provider, entries.clone());
        issues.extend(discovery::conflict_issues(&entries, &update.skipped));
        let (acme_targets, acme_issues) =
            discovery::acme_targets(&built.acme, &update.skipped, &self.acmes);
        issues.extend(acme_issues);
        let added = entries.len() - update.skipped.len();
        if !issues.is_empty() {
            warn!(%provider, issues = issues.len(), "some discovered proxies were not added");
        }
        self.discovery
            .set_result(provider, added, issues, acme_targets);
        Ok(update.changed)
    }

    /// Rebuilds the proxies of every provider, because a port change can resolve a port name
    /// differently. Returns true when the proxy list changed.
    async fn refresh_discovery(&mut self) -> bool {
        let providers = self.discovery.providers();
        let mut changed = false;
        for provider in &providers {
            changed |= self.apply_discovery(*provider).await.unwrap_or(false);
        }
        if !providers.is_empty() {
            self.publish_discovery();
        }
        changed
    }

    fn ids_not_owned_by(&self, provider: DiscoveryProvider) -> HashSet<ShortId> {
        let other_proxies = self
            .proxies
            .entries()
            .filter(|entry| entry.source.as_ref().map(|source| source.provider) != Some(provider));
        self.acmes
            .entries()
            .map(|acme| acme.id)
            .chain(self.ports.entries().map(|port| port.id))
            .chain(other_proxies.map(|entry| entry.id))
            .collect()
    }

    /// Whether [`Self::apply_discovery`] would add this proxy, or the reason why not.
    async fn check_discovered_proxy(&self, mut proxy: DiscoveredProxy) -> Result<(), String> {
        let settings = self.storage.load_app_proxy_settings().await;
        put_app_settings(&settings.map_err(|err| err.to_string())?, &mut proxy);
        let ports = self.ports.entries().cloned().collect::<Vec<_>>();
        discovery::build_proxy(&proxy, &ports, &|proxy| {
            self.validate_discovered_proxy(proxy)
        })
        .map(|_| ())
    }

    fn validate_discovered_proxy(&self, proxy: &Proxy) -> Result<(), Error> {
        if proxy.kind.client_cert().is_some() {
            return Err(Error::Forbidden);
        }
        validate_proxy(proxy, self)
    }

    fn publish_discovery(&self) {
        let _ = self.br_sender.send(ServerEvent::DiscoveryStatusUpdated {
            entries: self.discovery.statuses(),
        });
    }

    pub fn discovery_statuses(&self) -> Vec<DiscoveryStatus> {
        self.discovery.statuses()
    }

    pub fn has_active_listeners(&self) -> bool {
        self.tcp_pool.has_active_listeners()
            || self.udp_pool.has_active_listeners()
            || self.quic_pool.has_active_listeners()
    }

    pub async fn select(&mut self) -> Option<Received> {
        select! {
            Some((index, stream)) = self.tcp_pool.select() => {
                Some(Received::Tcp(index, stream))
            }
            Some((index, config_index, datagram)) = self.udp_pool.select() => {
                Some(Received::Udp(index, config_index, datagram))
            }
            Some((index, stream)) = self.quic_pool.select() => {
                Some(Received::Quic(index, Box::new(stream)))
            }
            else => None
        }
    }

    fn is_peer_quarantined(&self, stream: &TcpStream) -> bool {
        match stream.peer_addr() {
            Ok(peer) => {
                if peer.ip().is_loopback() {
                    return false;
                }
                let quarantined = self.registries.quarantine.is_quarantined(&peer.ip());
                if quarantined {
                    tracing::warn!(ip = %peer.ip(), "TCP connection dropped by auto-quarantine");
                }
                quarantined
            }
            Err(_) => false,
        }
    }

    /// Starts the connection without waiting for the client, so a slow client does not delay the
    /// server loop.
    pub fn handle_tcp_connection(&self, index: usize, stream: TcpStream) {
        if self.is_peer_quarantined(&stream) {
            return;
        }
        let starter = self
            .ports
            .as_slice()
            .get(index)
            .and_then(PortContext::starter);
        let challenge = self.tls_alpn_challenge.clone();
        let tls_alpn_port = self.config.tls_alpn_challenge_addr.port();
        let limits = self
            .ports
            .as_slice()
            .get(index)
            .and_then(PortContext::http2_limits)
            .copied()
            .unwrap_or_default();
        connection::accept(
            stream,
            &self.http_challenges,
            limits,
            move |stream| match starter {
                Some(starter) => starter.start(stream, challenge),
                None => connection::serve_reserved(stream, challenge, tls_alpn_port),
            },
        );
    }

    pub fn handle_udp_packet(
        &self,
        index: usize,
        config_index: usize,
        datagram: crate::proxy::udp::UdpDatagram,
    ) {
        let Some(listener) = self.udp_pool.socket(index) else {
            return;
        };
        let port = self.ports.as_slice().get(config_index);
        if let Some(PortContextKind::Udp(udp)) = port.map(PortContext::kind) {
            let udp = udp.clone();
            let quarantine = self.registries.quarantine.clone();
            tokio::spawn(async move {
                udp.forward(datagram, &listener, &quarantine).await;
            });
        }
    }

    pub async fn handle_quic_connection(&mut self, index: usize, stream: Incoming) {
        if index < self.ports.as_slice().len() {
            let state = &mut self.ports.as_mut_slice()[index];
            if let PortContextKind::Http3(http) = state.kind_mut() {
                http.start_quic_proxy(stream);
            }
        }
    }

    /// Takes over the listeners that the master process opened. The next `update_ports` keeps
    /// them, because their addresses are the addresses of the ports.
    fn adopt_listeners(&mut self, listeners: Vec<crate::fdmanifest::ListenerFd>) {
        for listener in listeners {
            let (proto, addr) = (listener.proto, listener.addr);
            if let Err(err) = self.adopt_listener(listener) {
                error!(?proto, %addr, %err, "failed to adopt a listener of the master");
            }
        }
    }

    fn adopt_listener(&mut self, listener: crate::fdmanifest::ListenerFd) -> std::io::Result<()> {
        match listener.proto {
            crate::fdmanifest::ListenerProto::Tcp => {
                let listener = std::net::TcpListener::from(listener.fd);
                listener.set_nonblocking(true)?;
                self.tcp_pool
                    .adopt(tokio::net::TcpListener::from_std(listener)?);
            }
            crate::fdmanifest::ListenerProto::Udp => {
                let socket = std::net::UdpSocket::from(listener.fd);
                socket.set_nonblocking(true)?;
                self.udp_pool
                    .adopt(tokio::net::UdpSocket::from_std(socket)?);
            }
            crate::fdmanifest::ListenerProto::Quic => self.quic_pool.adopt(listener.fd)?,
        }
        Ok(())
    }

    /// Synchronizes listener pools with the configured ports without modifying or saving proxies.
    pub async fn sync_port_pools(&mut self) {
        let entries = self.ports.entries().cloned().collect::<Vec<_>>();
        if !self.update_held() {
            self.update_pools().await;
        }
        let _ = self
            .br_sender
            .send(ServerEvent::PortTableUpdated { entries });
    }

    async fn update_pools(&mut self) {
        self.tcp_pool
            .remove_unused_ports(self.ports.as_slice())
            .await;
        self.udp_pool
            .remove_unused_ports(self.ports.as_slice())
            .await;
        self.quic_pool
            .remove_unused_ports(self.ports.as_slice())
            .await;
        self.tcp_pool.update(self.ports.as_mut_slice()).await;
        self.udp_pool.update(self.ports.as_mut_slice()).await;
        self.quic_pool.update(self.ports.as_mut_slice()).await;
    }

    /// Applies the port list to the listeners. The callers save the ports before they change the
    /// list. An error means that the proxies without the removed ports were not saved.
    pub async fn update_ports(&mut self) -> Result<(), Error> {
        self.sync_port_pools().await;
        let entries = self.ports.entries().cloned().collect::<Vec<_>>();
        let saved = if self.proxies.remove_incompatible_ports(&entries) {
            self.update_proxies().await
        } else {
            Ok(())
        };
        if self.refresh_discovery().await {
            self.publish_proxies();
        }
        self.sync_firewall(self.config.firewall.enabled);
        self.sync_tproxy();
        if self.broadcast_events {
            for (entry, ctx) in self.ports.entries().cloned().zip(self.ports.as_slice()) {
                let _ = self.br_sender.send(ServerEvent::PortStatusUpdated {
                    id: entry.id,
                    status: self.port_status(ctx),
                });
            }
        }
        saved
    }

    /// Hands the listening addresses of the active ports to the firewall task. `was_enabled`
    /// is the setting before a config change, so turning the firewall off removes the table.
    fn sync_firewall(&self, was_enabled: bool) {
        let Some(firewall) = &self.firewall else {
            return;
        };
        let listens = self
            .ports
            .entries()
            .filter(|entry| entry.port.active)
            .map(|entry| &entry.port.listen);
        firewall.update(
            &self.config.firewall,
            listens,
            &self.app_host_ports,
            was_enabled,
        );
    }

    /// Hands the active range and transparent ports to the tproxy task.
    fn sync_tproxy(&self) {
        let Some(tproxy) = &self.tproxy else {
            return;
        };
        let ports = self
            .ports
            .entries()
            .filter(|entry| entry.port.active)
            .filter_map(|e| crate::tproxy::TproxyPort::of(&e.port.listen, e.port.opts.transparent))
            .collect();
        tproxy.update(ports);
    }

    /// The status of a port with the state of its host firewall hole.
    pub fn port_status(&self, port: &PortContext) -> r3v3rs3_api::port::PortStatus {
        let mut status = *port.status();
        status.firewall = self.firewall_status().port_state(&port.entry().port.listen);
        status
    }

    /// The state of the host firewall table, or `None` in a worker.
    pub fn firewall_status(&self) -> r3v3rs3_api::firewall::FirewallStatus {
        self.firewall
            .as_ref()
            .map(|firewall| firewall.status())
            .unwrap_or_default()
    }

    /// Saves the port list after `edit` changes a copy of it. The callers save before they change
    /// the list, so a port list that cannot be saved is not applied.
    pub async fn save_ports_with(
        &self,
        edit: impl FnOnce(&mut Vec<PortEntry>) + Send,
    ) -> Result<(), Error> {
        let mut entries = self.ports.entries().cloned().collect::<Vec<_>>();
        edit(&mut entries);
        self.storage.save_ports(&entries).await
    }

    /// Saves the manual proxies and sends the proxy list to the event subscribers.
    pub async fn update_proxies(&mut self) -> Result<(), Error> {
        let manual = self
            .proxies
            .entries()
            .filter(|entry| !entry.is_discovered())
            .cloned()
            .collect::<Vec<_>>();
        self.storage.save_proxies(&manual).await?;
        self.publish_proxies();
        Ok(())
    }

    /// Saves a changed proxy list and applies it to the ports. When the storage fails, the list
    /// returns to `previous`.
    pub async fn commit_proxies(&mut self, previous: Vec<ProxyEntry>) -> Result<(), Error> {
        let saved = self.update_proxies().await;
        if saved.is_err() {
            self.proxies = previous.into_iter().collect();
            self.publish_proxies();
        }
        self.reload_proxies().await;
        saved
    }

    /// Saves the access lists, and applies them to the proxies after the storage accepts them.
    pub async fn commit_access_lists(&mut self, lists: Vec<AccessListEntry>) -> Result<(), Error> {
        self.storage.save_access_lists(&lists).await?;
        self.access_lists = lists;
        self.reload_proxies().await;
        // The supervisor sends the configuration to the worker only after an event.
        self.publish_proxies();
        Ok(())
    }

    async fn reload_access_lists(&mut self) {
        let lists = self.storage.load_access_lists().await;
        if lists != self.access_lists {
            self.access_lists = lists;
            self.reload_proxies().await;
        }
    }

    /// Sends the proxy list without the password hashes and the token digests.
    fn publish_proxies(&self) {
        let entries = self
            .proxies
            .contexts()
            .map(|ctx| {
                let mut entry = ctx.entry.clone();
                super::credentials::mask_proxy(&mut entry.proxy);
                entry.status = Some(super::rpc::proxies::proxy_status(self, ctx));
                entry
            })
            .collect::<Vec<_>>();
        let _ = self.br_sender.send(ServerEvent::ProxiesUpdated { entries });
        if self.broadcast_events {
            for ctx in self.proxies.contexts() {
                let _ = self.br_sender.send(ServerEvent::ProxyStatusUpdated {
                    id: ctx.entry.id,
                    status: ctx.status.clone(),
                });
            }
        }
    }

    pub async fn update_certs(&mut self) {
        let _ = self.br_sender.send(ServerEvent::CertsUpdated {
            entries: self.certs.iter().map(|item| item.info()).collect(),
        });
    }

    pub async fn update_acmes(&mut self) {
        // The ACME targets of the discovered proxies depend on the entries.
        if self.refresh_discovery().await {
            self.publish_proxies();
            self.reload_proxies().await;
        }
        let _ = self.br_sender.send(ServerEvent::AcmeUpdated {
            entries: self
                .acmes
                .entries()
                .map(|acme| acme.info(&self.certs))
                .collect(),
        });
        self.start_http_challenges().await;
    }

    pub async fn update_port(&mut self, ctx: PortContext) -> Result<(), Error> {
        if !self.ports.update(ctx) {
            return Ok(());
        }
        let saved = self.update_ports().await;
        self.reload_proxies().await;
        saved
    }

    pub async fn reload_proxies(&mut self) {
        let names = self
            .proxies
            .entries()
            .filter(|entry| entry.proxy.active)
            .filter_map(|entry| match &entry.proxy.kind {
                ProxyKind::Http(http) => Some(http.srv_names()),
                _ => None,
            })
            .flatten()
            .collect();
        self.registries
            .srv
            .sync(names, self.command_sender.clone())
            .await;
        let ports = self.ports.entries().cloned().collect::<Vec<_>>();
        for ctx in self.ports.as_mut_slice() {
            let proxies = self
                .proxies
                .entries()
                .filter(|entry: &&ProxyEntry| {
                    entry.proxy.active && entry.proxy.ports.contains(&ctx.entry.id)
                })
                .map(|entry| with_access_lists(entry.clone(), &self.access_lists))
                .collect();
            let span = span!(Level::INFO, "port", resource_id = ctx.entry.id.to_string());
            if let Err(err) = ctx
                .setup(
                    &ports,
                    &self.certs,
                    proxies,
                    &self.sessions,
                    &self.registries,
                )
                .instrument(span.clone())
                .await
            {
                span.in_scope(|| {
                    error!(%err, "failed to setup port");
                });
            }
        }
    }

    pub async fn run_background_tasks(&mut self, app_info: &AppInfo) {
        self.spawn_cleanup_old_logs(app_info);

        self.reload_proxies().await;
        if self.leader {
            self.run_leader_tasks().await;
        }
    }

    fn spawn_cleanup_old_logs(&self, app_info: &AppInfo) {
        if self
            .log_cleanup_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let path = app_info.log_path.join("log.db");
            let retention = self.config.log.database_log_retention;
            let running = self.log_cleanup_running.clone();
            tokio::spawn(async move {
                if let Err(err) = Self::cleanup_database_logs(&path, retention).await {
                    error!(%err, "failed to cleanup old logs");
                }
                running.store(false, Ordering::SeqCst);
            });
        }
    }

    async fn remove_expired_certs(&mut self) {
        let ordered = self
            .acmes
            .entries()
            .map(AcmeEntry::target)
            .chain(self.discovery.acme_targets())
            .collect::<HashSet<_>>();
        let removing_items = self.certs.expired_acme_certs(&ordered, ASN1Time::now());
        for id in &removing_items {
            if let Err(err) = self.certs.delete(*id) {
                error!(%err, "failed to delete cert");
            }
            log_save_error(self.storage.delete_cert(*id).await);
        }
        if !removing_items.is_empty() {
            let _ = self.br_sender.send(ServerEvent::CertsUpdated {
                entries: self.certs.iter().map(|item| item.info()).collect(),
            });
        }
    }

    async fn cleanup_database_logs(path: &Path, retention: Duration) -> anyhow::Result<()> {
        let database = DatabaseLayer::new(path, tracing::level_filters::LevelFilter::OFF).await?;
        database.cleanup(retention).await?;
        Ok(())
    }

    /// The targets to order with their entries and their renewal times: the targets of the active
    /// entries, and the discovered targets that no valid certificate covers without an own
    /// certificate.
    fn acme_renewals(&self) -> Vec<(&AcmeEntry, AcmeTarget, Option<SystemTime>)> {
        let mut renewals = self
            .acmes
            .entries()
            .filter(|entry| entry.acme.config.active)
            .map(|entry| (entry, entry.target(), entry.next_renewal(&self.certs)))
            .collect::<Vec<_>>();
        for target in self.discovery.acme_targets() {
            let entry = self.acmes.get(target.acme_id);
            let Some(entry) = entry.filter(|entry| entry.acme.config.active) else {
                continue;
            };
            if renewals.iter().any(|(_, known, _)| *known == target) {
                continue;
            }
            let next_renewal = entry.next_renewal_for(&target, &self.certs);
            if next_renewal.is_none() && self.certs.covers(&target.identifiers) {
                continue;
            }
            renewals.push((entry, target, next_renewal));
        }
        renewals
    }

    /// Orders the due certificates. Only the master process orders.
    async fn start_http_challenges(&mut self) {
        if !self.leader {
            return;
        }
        let now = Instant::now();
        let targets = self
            .acme_renewals()
            .into_iter()
            .filter(|(_, target, next_renewal)| {
                self.acme_schedule.is_due(target, *next_renewal, now)
            })
            .map(|(entry, target, _)| (entry.clone(), target))
            .collect::<Vec<_>>();

        if targets.is_empty() {
            return;
        }
        for (_, target) in &targets {
            self.acme_schedule.start(target.clone());
        }
        self.spawn_acme_orders(targets);
    }

    /// Orders the targets of one ACME entry at once, regardless of the renewal time and of a
    /// previous failure. An inactive entry is ordered too, because the caller asks for it. A
    /// target whose order runs already gets no second one.
    pub async fn request_acme_now(&mut self, id: ShortId) -> Result<(), Error> {
        let entry = self
            .acmes
            .get(id)
            .ok_or_else(|| Error::IdNotFound { id: id.to_string() })?
            .clone();
        let mut targets = vec![entry.target()];
        for (known, target, _) in self.acme_renewals() {
            if known.id == id && !targets.contains(&target) {
                targets.push(target);
            }
        }
        targets.retain(|target| self.acme_schedule.start_now(target));
        if targets.is_empty() {
            return Ok(());
        }
        self.spawn_acme_orders(
            targets
                .into_iter()
                .map(|target| (entry.clone(), target))
                .collect(),
        );
        Ok(())
    }

    /// Sends the orders of the targets in the background. The results come back as
    /// `ServerCommand::AddAcmeOrders` and `ServerCommand::AcmeOrderFinished`.
    fn spawn_acme_orders(&self, targets: Vec<(AcmeEntry, AcmeTarget)>) {
        let dns_resolver = self.config.dns_challenge_resolver;
        let acme_exec = self.config.acme_exec.clone();
        let command = self.command_sender.clone();
        let storage = self.storage.clone();
        tokio::task::spawn(async move {
            let mut orders = Vec::new();
            for (entry, target) in targets {
                let span = span!(Level::INFO, "acme", resource_id = entry.id.to_string());
                let entry = match resolve_dns_credential(storage.as_ref(), entry).await {
                    Ok(entry) => entry,
                    Err(err) => {
                        span.in_scope(|| error!("failed to resolve dns credential: {err:#}"));
                        let _ = command
                            .send(ServerCommand::AcmeOrderFinished {
                                target,
                                error: Some(format!("{err:#}")),
                            })
                            .await;
                        continue;
                    }
                };
                span.in_scope(|| {
                    info!(
                        provider = entry.acme.config.provider,
                        identifiers = ?target.identifiers,
                        "starting acme request"
                    );
                });
                match entry
                    .request(&target, dns_resolver, &acme_exec)
                    .instrument(span.clone())
                    .await
                {
                    Ok(request) => orders.push(request),
                    Err(err) => {
                        span.in_scope(|| error!("failed to request challenge: {}", err));
                        let _ = command
                            .send(ServerCommand::AcmeOrderFinished {
                                target,
                                error: Some(format!("{err:#}")),
                            })
                            .await;
                    }
                }
            }
            if !orders.is_empty() {
                let _ = command.send(ServerCommand::AddAcmeOrders { orders }).await;
            }
        });
    }

    async fn stop_http_challenges(&mut self) {
        let challenges = ServedChallenges::default();
        log_save_error(self.storage.save_challenges(&challenges).await);
        self.set_challenges(challenges).await;
    }

    async fn continue_http_challenges(&mut self, orders: Vec<AcmeOrder>) {
        let challenges = self.serve_challenges(&orders).await;

        let command = self.command_sender.clone();
        let storage = self.storage.clone();
        let worker = self
            .worker_link
            .is_some()
            .then(|| self.worker_challenges.subscribe());
        tokio::task::spawn(async move {
            // The ACME server validates the challenges before the order continues.
            storage.wait_for_challenges(&challenges).await;
            if let Some(served) = worker {
                wait_for_worker(served, &challenges).await;
            }
            for mut order in orders {
                let span = span!(
                    Level::INFO,
                    "acme",
                    resource_id = order.target.acme_id.to_string()
                );
                let error = match order.start_challenge().instrument(span.clone()).await {
                    Ok(cert) => {
                        span.in_scope(|| {
                            info!(id = cert.id().to_string(), "acme request completed");
                        });
                        let _ = command
                            .send(ServerCommand::AddCert {
                                cert: Arc::new(cert),
                            })
                            .await;
                        None
                    }
                    Err(err) => {
                        span.in_scope(|| error!(%err, "failed to start challenge"));
                        Some(format!("{err:#}"))
                    }
                };
                let _ = command
                    .send(ServerCommand::AcmeOrderFinished {
                        target: order.target,
                        error,
                    })
                    .await;
            }
        });
    }

    /// Serves the HTTP-01 and TLS-ALPN-01 challenges of the orders, and returns every served
    /// challenge. Orders of an earlier batch can still be running, so their challenges stay served.
    async fn serve_challenges(&mut self, orders: &[AcmeOrder]) -> ServedChallenges {
        let mut challenges = self.served_challenges();
        challenges.http.extend(
            orders
                .iter()
                .flat_map(|order| order.http_challenges.clone()),
        );
        challenges.tls_alpn.extend(
            orders
                .iter()
                .flat_map(|order| order.tls_alpn_challenges.clone()),
        );
        log_save_error(self.storage.save_challenges(&challenges).await);
        self.set_challenges(challenges.clone()).await;
        challenges
    }

    fn served_challenges(&self) -> ServedChallenges {
        ServedChallenges {
            http: (*self.http_challenges).clone(),
            tls_alpn: self.tls_alpn_challenges.clone(),
        }
    }

    /// Takes the challenges that the master sent to this worker. The worker answers them on its
    /// ports, and the master keeps the listener of a challenge that no port serves.
    async fn load_challenges(&mut self) {
        if let Some(challenges) = self.storage.load_challenges().await {
            self.store_challenges(challenges);
            // The next `sync_port_pools` keeps the sockets of these addresses.
            self.tcp_pool.set_challenge_addrs(self.challenge_addrs());
        }
    }

    fn store_challenges(&mut self, challenges: ServedChallenges) {
        self.http_challenges = Arc::new(challenges.http);
        self.tls_alpn_challenges = challenges.tls_alpn;
        self.tls_alpn_challenge = tls_alpn_config(&self.tls_alpn_challenges);
    }

    async fn set_challenges(&mut self, challenges: ServedChallenges) {
        let previous = self.challenge_addrs();
        self.store_challenges(challenges);
        // The supervisor sends the challenges to the worker and reports when it answers them.
        self.forward_to_worker(WorkerCommand::Ping);
        let addrs = self.challenge_addrs();
        // DNS-01 orders need no listener.
        let changed = !addrs.is_empty() || addrs != previous;
        if changed && !self.update_held() {
            self.tcp_pool.set_challenge_addrs(addrs);
            self.tcp_pool.update(self.ports.as_mut_slice()).await;
        }
    }

    /// The listening addresses of the active challenges.
    fn challenge_addrs(&self) -> Vec<SocketAddr> {
        let http = (!self.http_challenges.is_empty()).then_some(self.config.http_challenge_addr);
        let tls_alpn = self
            .tls_alpn_challenge
            .as_ref()
            .map(|_| self.config.tls_alpn_challenge_addr);
        http.into_iter().chain(tls_alpn).collect()
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    pub async fn set_config(&mut self, config: AppConfig) -> Result<(), Error> {
        let config = self.checked_config(config)?;
        self.storage.save_app_config(&config).await?;
        self.apply_config(config).await;
        Ok(())
    }

    /// The config as it is saved: with the secrets and the file-only settings of the running
    /// one, after every check passed. It changes nothing, so a caller with more to write checks
    /// the config before its first write.
    fn checked_config(&self, mut config: AppConfig) -> Result<AppConfig, Error> {
        config.keep_secrets(&self.config);
        config.keep_file_only(&self.config);
        config.validate_durations()?;
        config.http2.validate()?;
        config.http3.validate()?;
        discovery::validate_config(&config.discovery, &self.certs)?;
        config.notifications.validate()?;
        config.admin.validate()?;
        config.auto_quarantine.validate()?;
        Ok(config)
    }

    async fn apply_config_registries(
        &mut self,
        config: &AppConfig,
        geoip_changed: bool,
        themes_changed: bool,
    ) {
        if geoip_changed {
            self.registries
                .geoip
                .reload_or_fallback(config.geoip.database.as_deref(), &self.config_dir);
            self.reload_proxies().await;
        }
        if themes_changed {
            let themes = if config.error_page_themes.is_empty() {
                r3v3rs3_api::error_page_theme::default_builtin_themes()
            } else {
                config.error_page_themes.clone()
            };
            self.registries.error_page_themes.store(Arc::new(themes));
            self.reload_proxies().await;
        }
        if self
            .registries
            .srv
            .set_nameserver(config.upstream_dns_resolver)
        {
            self.reload_proxies().await;
        }
    }

    /// Updates the firewall table of this host after a change of `[firewall]`, and tells the
    /// platform whether to keep the agent tables.
    fn apply_firewall_config(&self, previous: &r3v3rs3_api::firewall::FirewallConfig) {
        if *previous != self.config.firewall {
            self.sync_firewall(previous.enabled);
        }
        if let PlatformHandle::Ready(platform) = self.platform()
            && let Ok(enabled) = crate::firewall_control::enabled(&self.config.firewall)
        {
            platform.set_firewall_enabled(enabled);
        }
    }

    /// Applies a config that the storage already keeps.
    async fn apply_config(&mut self, config: AppConfig) {
        let changed = discovery::changed_providers(&self.config.discovery, &config.discovery);
        self.config.discovery.clone_from(&config.discovery);
        for provider in changed {
            self.restart_discovery(provider).await;
        }
        // The ports carry their effective HTTP/2 and HTTP/3 limits from the build, so a limit
        // change rebuilds every port context.
        let limits_changed = self.config.http2 != config.http2 || self.config.http3 != config.http3;
        // A server that stops waits for the jobs of its current platform and opens no new one.
        let platform_changed = self.config.platform != config.platform && !self.draining;
        // A new public address installs the webhooks that waited for it, and a changed one
        // reinstalls every webhook, because the providers send the push events to the old one.
        let pending_hooks_only = (self.config.public_url != config.public_url)
            .then_some(self.config.public_url.is_none());
        let upgrade_changed = self.config.upgrade != config.upgrade;
        let geoip_changed = self.config.geoip != config.geoip;
        let themes_changed = self.config.error_page_themes != config.error_page_themes;
        let previous_firewall = self.config.firewall.clone();
        self.config.clone_from(&config);
        if upgrade_changed {
            let _ = self.update_interval.send(config.upgrade.check_interval);
        }
        self.apply_config_registries(&config, geoip_changed, themes_changed)
            .await;
        if limits_changed {
            self.reload_ports().await;
        }
        self.apply_firewall_config(&previous_firewall);
        if platform_changed {
            self.restart_platform(pending_hooks_only);
        } else {
            self.apply_public_url(pending_hooks_only);
        }
        self.sessions.set_config(config.admin.clone());
        self.registries
            .quarantine
            .update_config(config.auto_quarantine.clone());
        // The admin API opens the database at this event. A new platform must create it first,
        // because it refuses a database without a key file.
        if !self.restarts_platform() {
            self.announce_config();
        }
    }

    fn announce_config(&self) {
        // Without a receiver nobody needs the event.
        let _ = self.br_sender.send(ServerEvent::AppConfigUpdated {
            config: Box::new(self.config.masked()),
        });
    }

    /// Exports a complete configuration backup with secrets masked and accounts excluded.
    pub async fn export_config_backup(
        &self,
    ) -> Result<r3v3rs3_api::config_backup::ConfigBackup, Error> {
        let version = crate::release::version()
            .map_err(|_| Error::ReleaseVersionNotSet)?
            .to_string();
        let created_at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let config = self.config().masked();
        let ports = self.ports.entries().cloned().collect::<Vec<_>>();
        let proxies = mask_proxies_for_backup(self);
        let access_lists = mask_access_lists_for_backup(&self.access_lists);
        let acme = mask_acme_for_backup(self);
        let files = generate_backup_files(&version, &config, &ports, &proxies, &access_lists);

        Ok(r3v3rs3_api::config_backup::ConfigBackup {
            version,
            created_at,
            config,
            ports,
            proxies,
            access_lists,
            acme,
            files,
        })
    }

    /// Restores the configuration from a backup.
    pub async fn import_config_backup(
        &mut self,
        backup: r3v3rs3_api::config_backup::ConfigBackup,
    ) -> Result<(), Error> {
        // Every check runs before the first write, so a refused backup changes nothing.
        let config = self.checked_config(backup.config)?;
        let acmes = self.restored_acmes(backup.acme)?;
        let mut access_lists = backup.access_lists;
        restore_access_list_secrets(&mut access_lists, &self.access_lists);
        let mut proxies = backup.proxies;
        restore_proxy_secrets(&mut proxies, &self.proxies);
        check_backup_entries(&backup.ports, &access_lists, &proxies)?;

        self.storage.save_ports(&backup.ports).await?;
        self.reload_ports().await;

        self.storage.save_access_lists(&access_lists).await?;
        self.reload_access_lists().await;

        self.storage.save_proxies(&proxies).await?;
        self.reload_manual_proxies().await;

        self.replace_acmes(acmes).await?;

        self.storage.save_app_config(&config).await?;
        self.apply_config(config).await;
        self.reload_proxies().await;
        Ok(())
    }

    /// The ACME entries of a backup with the secrets and the accounts that this server has.
    fn restored_acmes(
        &self,
        backup_acme: Vec<r3v3rs3_api::config_backup::AcmeBackupEntry>,
    ) -> Result<Vec<AcmeEntry>, Error> {
        backup_acme
            .into_iter()
            .map(|entry| {
                let id = entry.id;
                restore_acme_entry(entry, self.acmes.get(id))
            })
            .collect()
    }

    /// Saves `entries` as the ACME entries of the server and deletes every other one.
    async fn replace_acmes(&mut self, entries: Vec<AcmeEntry>) -> Result<(), Error> {
        let kept: HashSet<ShortId> = entries.iter().map(|entry| entry.id).collect();
        for existing in self.acmes.entries() {
            if !kept.contains(&existing.id) {
                self.storage.delete_acme(existing.id).await?;
            }
        }
        for entry in &entries {
            self.storage.save_acme(entry).await?;
        }
        self.acmes = entries.into_iter().collect();
        self.update_acmes().await;
        Ok(())
    }

    /// Gives the platform the changed public address of the config. `None` stands for an address
    /// that did not change.
    fn apply_public_url(&self, pending_hooks_only: Option<bool>) {
        if let Some(pending_only) = pending_hooks_only
            && let PlatformHandle::Ready(platform) = self.platform()
        {
            platform.set_public_url(self.config.public_url.clone());
            tokio::spawn(async move { platform.refresh_hooks(pending_only).await });
        }
    }

    /// Opens or closes the platform for the config that `apply_config` keeps, so the
    /// settings page turns the deployment platform on and off while the server runs. A task does
    /// it, and `finish_platform_restart` installs the result.
    fn restart_platform(&mut self, pending_hooks_only: Option<bool>) {
        self.platform_restart = Some(AfterRestart {
            pending_hooks_only,
            ..Default::default()
        });
        let replacement = Replacement {
            old: self.platform(),
            config: self.config.clone(),
            config_dir: self.config_dir.clone(),
            command: self.command_sender.clone(),
            audit: self.audit.clone(),
            pool: self.storage.sqlite_pool(),
        };
        replacement.spawn(self.opened_platform.clone());
    }

    pub fn restarts_platform(&self) -> bool {
        self.platform_restart.is_some()
    }

    /// Holds the platform that a restart opened, until `finish_platform_restart` takes it.
    pub fn opened_platform(&self) -> watch::Receiver<Option<PlatformHandle>> {
        self.opened_platform.subscribe()
    }

    /// Installs the platform that the restart opened and answers the calls that waited for it. One
    /// of them can start the next restart; the calls after it then wait for that one.
    pub async fn finish_platform_restart(&mut self) {
        let Some(platform) = self.opened_platform.send_replace(None) else {
            return;
        };
        let Some(restart) = self.platform_restart.take() else {
            return;
        };
        self.platform.send_replace(platform);
        self.apply_public_url(restart.pending_hooks_only);
        self.announce_config();
        if let Some(answer) = restart.answer {
            self.send_answer(answer).await;
        }
        for call in restart.calls {
            self.answer_call(call).await;
        }
    }

    /// A new id that no ACME entry, port, proxy or access list uses. The audit log entry of the
    /// running RPC method gets the id.
    pub fn generate_id(&mut self) -> ShortId {
        const TABLE: &[u8] = b"bcdfghjklmnpqrstvwxyz";

        let used_ids = self
            .acmes
            .entries()
            .map(|acme| acme.id)
            .chain(self.ports.entries().map(|port| port.id))
            .chain(self.proxies.entries().map(|site| site.id))
            .chain(self.access_lists.iter().map(|list| list.id))
            .collect::<HashSet<_>>();

        let mut rng = rand::rng();
        let mut id = [b'a'; 6];
        loop {
            for c in &mut id {
                *c = *TABLE.choose(&mut rng).unwrap();
            }
            let id = format!(
                "{}-{}",
                str::from_utf8(&id[..3]).unwrap(),
                str::from_utf8(&id[3..]).unwrap()
            )
            .parse()
            .unwrap();
            if !used_ids.contains(&id) {
                self.created_id = Some(id);
                return id;
            }
        }
    }

    /// The tag of the newest release, when the update check found a newer one.
    pub fn update_available(&self) -> Option<String> {
        self.update_available.clone()
    }

    /// The check interval that the update check task reads again on every round.
    pub fn update_check_interval(&self) -> watch::Receiver<std::time::Duration> {
        self.update_interval.subscribe()
    }

    /// Stops accepting new connections and requests. The TCP listeners drop, so the kernel refuses
    /// the new connections while the running requests finish. The HTTP/3 connections share the
    /// socket of their listener, so these stay and refuse the new connections themselves. No later
    /// command opens a listener again.
    pub fn stop_accepting(&mut self) {
        self.draining = true;
        self.ports.as_slice().iter().for_each(PortContext::drain);
        self.tcp_pool = TcpListenerPool::new();
        self.udp_pool = UdpListenerPool::new();
        self.quic_pool.drain();
        self.held = None;
    }

    /// Ends when the platform jobs, the requests of the admin API and the open client connections
    /// end, or after the graceful timeout of the config. The server loop answers commands
    /// meanwhile, so the future borrows nothing of the state.
    pub fn drained(&self) -> impl Future<Output = ()> + Send + use<> {
        let timeout = self.config.shutdown_graceful_timeout;
        let platform = self.platform();
        let admin_ended = self.admin_listeners.ended();
        let admin_drain = async move {
            if tokio::time::timeout(timeout, admin_ended).await.is_err() {
                warn!(
                    ?timeout,
                    "graceful drain timed out before the admin API or the worker ended"
                );
            }
        };
        let network_drain = async move {
            let started = std::time::Instant::now();
            while crate::stats::open_connections() > 0 {
                if started.elapsed() >= timeout {
                    warn!(
                        connections = crate::stats::open_connections(),
                        ?timeout,
                        "graceful drain timed out with open connections"
                    );
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            info!("drained every open connection");
        };
        async move {
            tokio::join!(platform.shutdown(timeout), admin_drain, network_drain);
        }
    }

    /// Ends when the webhook got the queued notifications, or when the graceful timeout of the
    /// config, which started at `stopped_at`, ends.
    pub fn notifications_delivered(
        &self,
        stopped_at: Instant,
    ) -> impl Future<Output = ()> + Send + use<> {
        let timeout = self.config.shutdown_graceful_timeout;
        let delivered = self.notifier.delivered();
        async move {
            let left = timeout.saturating_sub(stopped_at.elapsed());
            if tokio::time::timeout(left, delivered).await.is_err() {
                warn!(
                    ?timeout,
                    "the server stopped with undelivered notifications"
                );
            }
        }
    }

    pub async fn shutdown(mut self) {
        for port in self.ports.as_mut_slice() {
            port.reset();
        }
        self.audit.flush().await;
        if let Some(pool) = self.storage.sqlite_pool() {
            pool.close().await;
        }
        std::mem::drop(self.quic_pool);
    }
}

fn mask_proxies_for_backup(state: &ServerState) -> Vec<ProxyEntry> {
    let mut proxies: Vec<ProxyEntry> = state
        .proxies
        .entries()
        .filter(|entry| !entry.is_discovered())
        .cloned()
        .collect();
    for entry in &mut proxies {
        super::credentials::mask_proxy(&mut entry.proxy);
    }
    proxies
}

fn mask_access_lists_for_backup(lists: &[AccessListEntry]) -> Vec<AccessListEntry> {
    let mut access_lists = lists.to_vec();
    for entry in &mut access_lists {
        super::credentials::mask_policy(&mut entry.list.auth);
    }
    access_lists
}

fn mask_acme_for_backup(state: &ServerState) -> Vec<r3v3rs3_api::config_backup::AcmeBackupEntry> {
    state
        .acmes
        .entries()
        .map(|entry| {
            let mut acme = entry.acme.clone();
            acme.mask();
            r3v3rs3_api::config_backup::AcmeBackupEntry { id: entry.id, acme }
        })
        .collect()
}

/// Checks the entries of a backup that need no other entry: the rules of each port and of each
/// proxy, and that no URL lacks a secret that this server does not have.
fn check_backup_entries(
    ports: &[PortEntry],
    access_lists: &[AccessListEntry],
    proxies: &[ProxyEntry],
) -> Result<(), Error> {
    ports.iter().try_for_each(|entry| entry.port.validate())?;
    access_lists
        .iter()
        .try_for_each(|entry| super::credentials::ensure_policy_restored(&entry.list.auth))?;
    proxies.iter().try_for_each(|entry| {
        entry.proxy.kind.validate_upstream()?;
        super::credentials::ensure_proxy_restored(&entry.proxy)
    })
}

fn restore_access_list_secrets(
    backup_lists: &mut [AccessListEntry],
    existing_lists: &[AccessListEntry],
) {
    for entry in backup_lists {
        if let Some(existing) = existing_lists.iter().find(|item| item.id == entry.id) {
            let mut existing_auth = existing.list.auth.clone();
            super::credentials::restore_policy(&mut entry.list.auth, &mut existing_auth);
        }
    }
}

fn restore_proxy_secrets(proxies: &mut [ProxyEntry], state_proxies: &ProxyList) {
    for entry in proxies {
        if let Some(existing) = state_proxies.get(entry.id) {
            super::credentials::restore_secrets(&mut entry.proxy, &existing.entry.proxy);
        }
    }
}

fn restore_acme_entry(
    backup_acme: r3v3rs3_api::config_backup::AcmeBackupEntry,
    existing: Option<&AcmeEntry>,
) -> Result<AcmeEntry, Error> {
    let mut acme = backup_acme.acme;
    let account = if let Some(existing) = existing {
        acme.restore_secrets(&existing.acme);
        existing.account.clone()
    } else {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let key = rcgen::KeyPair::generate().map_err(|_| Error::FailedToSaveConfig)?;
        let account = serde_json::from_value(serde_json::json!({
            "id": format!("https://acme.internal/acct/{}", backup_acme.id),
            "key_pkcs8": URL_SAFE_NO_PAD.encode(key.serialize_der()),
            "directory": "https://acme.internal/directory",
        }))
        .map_err(|_| Error::FailedToSaveConfig)?;
        Arc::new(account)
    };
    Ok(AcmeEntry {
        id: backup_acme.id,
        acme,
        account,
    })
}

fn serialize_table_for_backup<T: serde::Serialize>(
    version: &str,
    entries: &[(ShortId, T)],
) -> Option<String> {
    let mut doc = toml_edit::DocumentMut::new();
    doc["version"] = toml_edit::value(version);
    for (id, item) in entries {
        if let Ok(serialized) = toml_edit::ser::to_document(item) {
            doc[&id.to_string()].clone_from(serialized.as_item());
        }
    }
    Some(doc.to_string())
}

fn generate_backup_files(
    version: &str,
    config: &AppConfig,
    ports: &[PortEntry],
    proxies: &[ProxyEntry],
    access_lists: &[AccessListEntry],
) -> std::collections::BTreeMap<String, String> {
    let mut files = std::collections::BTreeMap::new();
    if let Ok(toml_str) = toml::to_string_pretty(config) {
        files.insert("config.toml".to_string(), toml_str);
    }
    let port_tuples: Vec<(ShortId, r3v3rs3_api::port::Port)> =
        ports.iter().map(|p| (p.id, p.port.clone())).collect();
    if let Some(s) = serialize_table_for_backup(version, &port_tuples) {
        files.insert("ports.toml".to_string(), s);
    }
    let proxy_tuples: Vec<(ShortId, r3v3rs3_api::proxy::Proxy)> =
        proxies.iter().map(|p| (p.id, p.proxy.clone())).collect();
    if let Some(s) = serialize_table_for_backup(version, &proxy_tuples) {
        files.insert("proxies.toml".to_string(), s);
    }
    let list_tuples: Vec<(ShortId, r3v3rs3_api::access_list::AccessList)> = access_lists
        .iter()
        .map(|l| (l.id, l.list.clone()))
        .collect();
    if let Some(s) = serialize_table_for_backup(version, &list_tuples) {
        files.insert("access_lists.toml".to_string(), s);
    }
    files
}
