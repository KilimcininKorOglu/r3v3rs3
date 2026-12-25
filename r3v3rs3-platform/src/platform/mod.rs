//! The deployment platform: the apps, their targets and their environment variables.
//!
//! The admin API calls the platform directly instead of through the server loop, because a
//! database query or a Docker call must not hold up the ports and the other RPC methods.

mod agents;
mod aof;
mod app_hooks;
mod backup;
mod binlog;
#[cfg(any(test, feature = "test-util"))]
mod bounded_runtime;
mod build;
mod compose;
mod connections;
pub mod database_env;
mod db_access;
pub mod deploy;
mod deploy_needed;
pub mod disaster_recovery;
mod dr_bundle;
pub mod dr_replica;
pub mod dr_restore;
#[cfg(any(test, feature = "test-util"))]
pub mod fake;
mod github_app;
mod history;
pub mod hooks;
pub mod image_check;
mod lifecycle;
mod metrics;
mod mongo;
mod notices;
pub mod oauth;
mod oplog;
pub mod projects;
mod provider;
pub mod proxy;
pub mod prune;
mod publish;
pub mod registries;
#[cfg(test)]
mod remote_tests;
mod repositories;
pub mod rotate;
mod s3;
pub mod scheduler;
pub mod store;
pub mod tenant;
pub mod terminal;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
mod transfer;
pub mod volume_backup;
mod wal;
pub mod webhook;

use crate::agent::compose::RemoteCompose;
use crate::agent::forward::Forwarders;
use crate::agent::pki::AgentPki;
use crate::agent::registry::AgentRegistry;
use crate::agent::remote::RemoteRuntime;
use crate::audit::AuditLog;
use crate::build::compose::{ComposeRunner, DockerCompose};
use crate::build::{GitCredential, GitFetcher, SourceFetcher};
use crate::command::ServerCommand;
use crate::keys::crypto::ClusterKeys;
use crate::keys::key_file::{load_keys, write_new_key_file};
use crate::kv::http::ApiClient;
use crate::runtime::ContainerRuntime;
use crate::runtime::docker::{DockerCli, DockerRuntime, ExecHandle};
use anyhow::{Context as _, anyhow};
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::container::{
    AppLogsOverview, COMPOSE_SERVICE_LABEL, ContainerName, ContainerSummary, LogVacuumResult,
};
use r3v3rs3_api::discovery::Endpoint;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::event::ServerEvent;
use r3v3rs3_api::git::GitRef;
use r3v3rs3_api::git_connection::PublicUrl;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppDashboardSection, AppDashboardSummary, AppEntry, AppLog, AppRequest, AppSource, AppSpec,
    ComposeServiceStatus, ComposeTopology, DeploymentEntry, EnvEntry, EnvGroup, EnvGroupSpec,
    EnvGroupSummary, FileEntry, ImageUpdateStatus, LOCAL_TARGET, MAX_REPLICAS_PER_PRIMARY,
    PlatformConfig, PreviewParent, parse_compose_topology,
};
use rand::seq::IndexedRandom;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use store::{GIT_TOKEN, PlatformStore, StoredEnv, StoredEnvGroup, Write};
use tokio::sync::{Mutex, Semaphore, broadcast, mpsc};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// The longest wait for the log preview of the app dashboard.
const DASHBOARD_LOG_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};

pub use crate::config::{DATABASE_FILE, KEY_FILE, KEY_FILE_NEW, KEY_FILE_OLD};

/// The most deployments that one list returns.
pub const DEPLOYMENT_LIST_LIMIT: u32 = 100;

/// The most log lines that one log request returns.
pub const MAX_LOG_TAIL: u32 = 1000;

/// The log lines that a log request returns without a `tail`.
pub const DEFAULT_LOG_TAIL: u32 = 200;

/// The longest value of an environment variable in bytes.
const MAX_ENV_VALUE_LENGTH: usize = 64 * 1024;

/// The longest Git token.
const MAX_GIT_TOKEN_LENGTH: usize = 4096;

/// An RAII guard that tracks an active background platform job.
pub struct JobGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The state of the platform after the start of the server.
#[derive(Clone, Default)]
pub enum PlatformHandle {
    #[default]
    Disabled,
    /// The platform failed to open its database or its key. The server log has the reason.
    Failed,
    Ready(Arc<Platform>),
}

impl PlatformHandle {
    pub async fn shutdown(&self, timeout: Duration) {
        if let Self::Ready(platform) = self {
            platform.shutdown(timeout).await;
        }
    }

    pub fn pool(&self) -> Option<sqlx::SqlitePool> {
        match self {
            Self::Ready(platform) => Some(platform.pool().clone()),
            _ => None,
        }
    }

    /// Drops any pending Git authorizations started by the account.
    pub fn cancel_git_authorizations_for_user(&self, username: &str) {
        if let Self::Ready(platform) = self {
            platform.cancel_git_authorizations_for_user(username);
        }
    }

    /// Opens the platform when `config.toml` enables it, and starts the task that sends the proxies
    /// of the apps to the server through `command`.
    pub async fn start(
        config: &AppConfig,
        config_dir: &Path,
        command: mpsc::Sender<ServerCommand>,
        events: &broadcast::Sender<ServerEvent>,
        audit: Arc<AuditLog>,
        pool: Option<sqlx::SqlitePool>,
    ) -> Self {
        if !config.platform.enabled {
            return Self::Disabled;
        }
        match Platform::open(config, config_dir, command, Some(audit), pool).await {
            Ok(platform) => {
                let platform = Arc::new(platform);
                // Before the schedulers, which write into the directories of the new layout.
                if let Err(err) = platform.migrate_backup_dirs_to_id().await {
                    error!(
                        err = format!("{err:#}"),
                        "failed to name the backup directories after the app ids"
                    );
                    return Self::Failed;
                }
                // An invalid R3V3RS3_FIREWALL_ENABLED is reported by the firewall status of the
                // server; the agent tables stay untouched then.
                match crate::firewall_control::enabled(&config.firewall) {
                    Ok(enabled) => platform.set_firewall_enabled(enabled),
                    Err(err) => error!(%err, "the agent firewalls stay unmanaged"),
                }
                tokio::spawn(publish::refresh(Arc::downgrade(&platform)));
                backup::spawn_scheduler(&platform);
                wal::spawn_puller(&platform);
                metrics::spawn_collector(&platform);
                image_check::spawn_checker(&platform);
                scheduler::spawn_command_scheduler(&platform);
                prune::spawn_prune_scheduler(&platform);
                if let Some(port) = config.platform.agent_port
                    && let Err(err) = platform
                        .start_agent_listener(port, events.subscribe())
                        .await
                {
                    // The local target keeps working without the agents.
                    error!(err = format!("{err:#}"), "failed to start the agent port");
                }
                Self::Ready(platform)
            }
            Err(err) => {
                error!(
                    err = format!("{err:#}"),
                    "failed to start the deployment platform"
                );
                Self::Failed
            }
        }
    }

    pub fn get(&self) -> Result<&Arc<Platform>, Error> {
        match self {
            Self::Disabled => Err(Error::PlatformDisabled),
            Self::Failed => Err(Error::PlatformFailed),
            Self::Ready(platform) => Ok(platform),
        }
    }

    /// Dispatches an event to all matching outbound webhooks if the platform is ready.
    pub async fn dispatch_webhook_event(
        &self,
        event: r3v3rs3_api::webhook::WebhookEvent,
        summary: impl Into<String>,
        data: serde_json::Value,
    ) {
        if let Ok(platform) = self.get() {
            platform.dispatch_webhook_event(event, summary, data).await;
        }
    }
}

/// The runtime and the Compose runner of one target.
pub(super) struct Backend {
    pub runtime: Arc<dyn ContainerRuntime>,
    pub compose: Arc<dyn ComposeRunner>,
}

pub struct Platform {
    pub store: PlatformStore,
    keys: std::sync::RwLock<ClusterKeys>,
    local: Arc<dyn ContainerRuntime>,
    config: PlatformConfig,
    config_dir: PathBuf,
    command: mpsc::Sender<ServerCommand>,
    /// The proxies and the issues of the last snapshot that the server got.
    sent: Mutex<Option<publish::Published>>,
    /// The host ports of the local target that the server got last. The server starts with none
    /// and clears them when the platform restarts, so only a change needs a message.
    sent_host_ports: Mutex<Vec<r3v3rs3_api::firewall::HostPort>>,
    /// The firewall that each agent host got last.
    agent_firewalls: Mutex<std::collections::BTreeMap<ShortId, publish::AgentFirewall>>,
    /// Whether r3v3rs3 manages the host firewalls, as `[firewall] enabled` says.
    firewall_enabled: std::sync::atomic::AtomicBool,
    /// The apps that a pipeline or a deletion holds.
    busy: Arc<std::sync::Mutex<HashSet<ShortId>>>,
    /// The names of the volume helper containers in use, which a prune keeps.
    volume_helpers: volume_backup::HelperNames,
    /// Active cancellation tokens for in-progress deployments.
    cancellations: std::sync::Mutex<HashMap<ShortId, tokio_util::sync::CancellationToken>>,
    /// Scheduled command IDs that are currently executing.
    running_commands: std::sync::Mutex<HashSet<ShortId>>,
    /// Scheduled backup retry tracking per app: (slot, attempts, next_attempt_at).
    pub(super) backup_attempts: std::sync::Mutex<HashMap<ShortId, (i64, u32, i64)>>,
    /// The failed first base backups per database: (failures in a row, next attempt at).
    base_backup_attempts: std::sync::Mutex<HashMap<ShortId, (u32, i64)>>,
    /// The automatic jobs of stopped apps that were skipped and audited, keyed by the app and
    /// the job, so a schedule that stays due is audited once per stop.
    stopped_skips: std::sync::Mutex<HashSet<(ShortId, String)>>,
    /// The apps that a webhook request deploys again after their running pipeline, with optional git ref.
    queued: std::sync::Mutex<HashMap<ShortId, Option<GitRef>>>,
    /// Processed webhook delivery IDs with expiration epoch seconds.
    pub(super) webhook_deliveries: std::sync::Mutex<HashMap<String, u64>>,
    timing: deploy::Timing,
    fetcher: Arc<dyn SourceFetcher>,
    /// Limits the builds that run at the same time.
    builds: Semaphore,
    /// The directory of the checkouts.
    build_dir: PathBuf,
    compose: Arc<dyn ComposeRunner>,
    /// The directory of the Compose checkouts.
    compose_dir: PathBuf,
    /// The directory of the database backups.
    backup_dir: PathBuf,
    /// The CA of the agent link. Only a server with an agent port has it.
    pki: Option<AgentPki>,
    /// The connected agents.
    agents: Arc<AgentRegistry>,
    /// The loopback listeners of the published ports on the agents.
    forwarders: Arc<Forwarders>,
    /// Records the enrollments of the agents. The tests run without it.
    audit: Option<Arc<AuditLog>>,
    /// The HTTPS client of the Git provider APIs, built at its first use.
    http: tokio::sync::OnceCell<crate::cdn::fetch::HttpClient>,
    /// The OAuth authorizations that wait for the callback of their provider.
    pending: oauth::PendingAuthorizations,
    /// Lets one token renewal run at a time.
    renewing: Mutex<()>,
    /// The public address that the Git providers send the webhook requests of the apps to.
    public_url: std::sync::RwLock<Option<PublicUrl>>,
    /// Records the last auto-upgrade attempt time for each target to avoid repeated attempts.
    agent_upgrade_attempts: std::sync::Mutex<HashMap<ShortId, std::time::Instant>>,
    /// The Unix time of the last disk-pressure prune of each agent target, for its cooldown.
    pub(super) agent_pressure_prunes: std::sync::Mutex<HashMap<ShortId, u64>>,
    /// A cancellation token that fires when the platform is shutting down.
    shutdown_token: CancellationToken,
    /// Counter of active background jobs (deployments, backups, commands, prunes).
    active_jobs: Arc<AtomicUsize>,
}

/// The public address of the config, or the address that an earlier release stored in the
/// platform database when the config does not set one.
async fn resolve_public_url(
    config: &AppConfig,
    store: &PlatformStore,
) -> anyhow::Result<Option<PublicUrl>> {
    match &config.public_url {
        Some(url) => Ok(Some(url.clone())),
        None => store
            .setting(store::PUBLIC_URL)
            .await?
            .map(|url| url.parse())
            .transpose()
            .map_err(Into::into),
    }
}

async fn open_platform_store(
    config_dir: &Path,
    pool: Option<sqlx::SqlitePool>,
) -> anyhow::Result<PlatformStore> {
    match pool {
        Some(pool) => PlatformStore::from_pool(pool).await,
        None => PlatformStore::open(&config_dir.join(DATABASE_FILE)).await,
    }
}

impl Platform {
    pub fn pool(&self) -> &sqlx::SqlitePool {
        self.store.pool()
    }

    async fn open(
        config: &AppConfig,
        config_dir: &Path,
        command: mpsc::Sender<ServerCommand>,
        audit: Option<Arc<AuditLog>>,
        pool: Option<sqlx::SqlitePool>,
    ) -> anyhow::Result<Self> {
        let keys = std::sync::RwLock::new(open_keys(config_dir).await?);
        let store = open_platform_store(config_dir, pool).await?;
        rotate::finish_interrupted(store.pool(), config_dir, &keys).await;
        let now = crate::clock::unix_ms();
        store.ensure_local_target(now).await?;
        notices::notify_unfinished(&command, store.fail_unfinished(now).await?);
        // A stopped server can leave the checkouts of its unfinished builds.
        let build_dir = config_dir.join(build::BUILD_DIR);
        build::remove_dir(&build_dir).await?;
        let docker_config = crate::build::buildkit::docker_config_dir(config_dir).await?;
        let local = docker_runtime(&config.platform.docker)?.with_cli(DockerCli {
            docker_host: config.platform.docker.clone(),
            work_dir: build_dir.clone(),
            docker_config: docker_config.clone(),
        });
        let pki = agent_pki(&config.platform, config_dir).await?;
        let agents = Arc::new(AgentRegistry::default());
        let public_url = resolve_public_url(config, &store).await?;
        Ok(Self {
            pki,
            forwarders: Arc::new(Forwarders::new(agents.clone())),
            agents,
            audit,
            store,
            keys,
            local: Arc::new(local),
            config: config.platform.clone(),
            config_dir: config_dir.to_path_buf(),
            command,
            sent: Mutex::new(None),
            sent_host_ports: Mutex::new(Vec::new()),
            agent_firewalls: Mutex::new(std::collections::BTreeMap::new()),
            firewall_enabled: std::sync::atomic::AtomicBool::new(false),
            busy: Arc::new(std::sync::Mutex::new(HashSet::new())),
            volume_helpers: volume_backup::HelperNames::default(),
            cancellations: std::sync::Mutex::new(HashMap::new()),
            running_commands: std::sync::Mutex::new(HashSet::new()),
            backup_attempts: std::sync::Mutex::new(HashMap::new()),
            base_backup_attempts: std::sync::Mutex::new(HashMap::new()),
            stopped_skips: std::sync::Mutex::new(HashSet::new()),
            queued: std::sync::Mutex::new(HashMap::new()),
            webhook_deliveries: std::sync::Mutex::new(HashMap::new()),
            timing: deploy::Timing::default(),
            fetcher: Arc::new(GitFetcher),
            builds: Semaphore::new(build::MAX_BUILDS),
            build_dir,
            compose: Arc::new(
                DockerCompose::new(config.platform.docker.clone())
                    .with_docker_config(docker_config),
            ),
            compose_dir: config_dir.join(compose::COMPOSE_DIR),
            backup_dir: config_dir.join(backup::BACKUP_DIR),
            http: tokio::sync::OnceCell::new(),
            pending: oauth::PendingAuthorizations::default(),
            renewing: Mutex::new(()),
            public_url: std::sync::RwLock::new(public_url),
            agent_upgrade_attempts: std::sync::Mutex::new(HashMap::new()),
            agent_pressure_prunes: std::sync::Mutex::new(HashMap::new()),
            shutdown_token: CancellationToken::new(),
            active_jobs: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Closes the database when the platform opened it. The server closes a shared one.
    pub async fn close(&self) {
        self.store.close().await;
    }

    pub(crate) fn keys(&self) -> std::sync::RwLockReadGuard<'_, ClusterKeys> {
        match self.keys.read() {
            Ok(keys) => keys,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn busy_apps(&self) -> std::sync::MutexGuard<'_, HashSet<ShortId>> {
        match self.busy.lock() {
            Ok(busy) => busy,
            // The set stays valid when a holder panics.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn register_cancellation(&self, id: ShortId, token: tokio_util::sync::CancellationToken) {
        match self.cancellations.lock() {
            Ok(mut map) => {
                map.insert(id, token);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(id, token);
            }
        }
    }

    pub fn remove_cancellation(&self, id: ShortId) -> Option<tokio_util::sync::CancellationToken> {
        match self.cancellations.lock() {
            Ok(mut map) => map.remove(&id),
            Err(poisoned) => poisoned.into_inner().remove(&id),
        }
    }

    pub fn cancel_running_job(&self, id: ShortId) -> bool {
        let token = match self.cancellations.lock() {
            Ok(mut map) => map.remove(&id),
            Err(poisoned) => poisoned.into_inner().remove(&id),
        };
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    pub fn track_job(&self) -> JobGuard {
        self.active_jobs.fetch_add(1, Ordering::SeqCst);
        JobGuard {
            counter: self.active_jobs.clone(),
        }
    }

    pub fn active_job_count(&self) -> usize {
        self.active_jobs.load(Ordering::SeqCst)
    }

    pub fn shutdown_token(&self) -> &CancellationToken {
        &self.shutdown_token
    }

    pub fn cancel_all_running_jobs(&self) {
        let tokens: Vec<CancellationToken> = match self.cancellations.lock() {
            Ok(mut map) => map.drain().map(|(_, token)| token).collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .drain()
                .map(|(_, token)| token)
                .collect(),
        };
        for token in tokens {
            token.cancel();
        }
    }

    pub async fn shutdown(&self, timeout: Duration) {
        info!("initiating graceful shutdown of platform background tasks");
        self.shutdown_token.cancel();
        self.cancel_all_running_jobs();
        let started = std::time::Instant::now();
        while self.active_job_count() > 0 && started.elapsed() < timeout {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.active_job_count() > 0 {
            warn!(
                active_jobs = self.active_job_count(),
                ?timeout,
                "platform graceful shutdown timed out with active jobs"
            );
        } else {
            info!("platform drained all background jobs");
        }
        self.close().await;
    }

    pub fn check_and_record_delivery(&self, key: &str) -> Result<(), Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let expires_at = now + 3600;
        let mut deliveries = match self.webhook_deliveries.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        if deliveries.len() > 1000 {
            deliveries.retain(|_, exp| *exp > now);
        }
        if let Some(&exp) = deliveries.get(key)
            && exp > now
        {
            return Err(Error::InvalidWebhookPayload {
                reason: "duplicate webhook delivery".to_string(),
            });
        }
        deliveries.insert(key.to_string(), expires_at);
        Ok(())
    }

    /// Forgets a recorded webhook delivery, so its sender can send it again.
    pub fn forget_delivery(&self, key: &str) {
        let mut deliveries = match self.webhook_deliveries.lock() {
            Ok(map) => map,
            Err(poisoned) => poisoned.into_inner(),
        };
        deliveries.remove(key);
    }

    pub fn running_scheduled_commands(&self) -> std::sync::MutexGuard<'_, HashSet<ShortId>> {
        match self.running_commands.lock() {
            Ok(running) => running,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn lock_scheduled_command(
        self: &Arc<Self>,
        cmd_id: ShortId,
    ) -> Option<scheduler::ScheduledCommandLock> {
        if !self.running_scheduled_commands().insert(cmd_id) {
            return None;
        }
        Some(scheduler::ScheduledCommandLock {
            platform: self.clone(),
            cmd_id,
        })
    }

    /// The runtime of the local target.
    pub fn local_runtime(&self) -> Arc<dyn ContainerRuntime> {
        self.local.clone()
    }

    /// The runtime and the Compose runner of a target.
    fn backend(&self, target: ShortId) -> Backend {
        let compose: Arc<dyn ComposeRunner> = if is_local(target) {
            self.compose.clone()
        } else {
            Arc::new(RemoteCompose::new(
                target,
                self.agents.clone(),
                self.compose_dir.clone(),
            ))
        };
        Backend {
            runtime: self.runtime(target),
            compose,
        }
    }

    /// The runtime of a target: the local Docker Engine, or the agent of the target.
    fn runtime(&self, target: ShortId) -> Arc<dyn ContainerRuntime> {
        if is_local(target) {
            return self.local.clone();
        }
        Arc::new(RemoteRuntime::new(
            target,
            self.agents.clone(),
            self.forwarders.clone(),
        ))
    }

    pub async fn apps(&self) -> anyhow::Result<Vec<AppEntry>> {
        let mut apps = self.store.apps().await?;
        self.mark_deploy_needed(&mut apps, None).await?;
        Ok(apps)
    }

    pub async fn app(&self, id: ShortId) -> anyhow::Result<AppEntry> {
        let mut app = self.store.app(id).await?.ok_or_else(|| not_found(id))?;
        self.mark_deploy_needed(std::slice::from_mut(&mut app), Some(id))
            .await?;
        Ok(app)
    }

    /// Adds an app. An app with a Git provider connection gets its webhook when the platform has
    /// a public address.
    pub async fn add_app(&self, request: AppRequest, now: u64) -> anyhow::Result<AppEntry> {
        let hook = self.check_request(&request).await?;
        let app = AppEntry {
            id: self.free_id().await?,
            name: request.name,
            target: request.target,
            spec: request.spec,
            git_token_set: false,
            webhook_secret_set: false,
            hook: None,
            update: None,
            catalog_update: None,
            stopped: false,
            deploy_needed: false,
            running_rollback: false,
            created_at: now,
            updated_at: now,
        };
        written(self.store.insert_app(&app).await?, &app)?;
        self.sync_app_hook(app.id, hook, now).await?;
        self.app(app.id).await
    }

    /// A new id that no app uses.
    async fn free_id(&self) -> anyhow::Result<ShortId> {
        for _ in 0..16 {
            let id = new_id()?;
            if self.store.app(id).await?.is_none() {
                return Ok(id);
            }
        }
        Err(anyhow!("no free app id"))
    }

    /// Locks an app whose targets the request changes, so no job of the app reads them halfway.
    /// Only an app without a deployment can move to another target; its replica targets can
    /// change, and the next deployment leaves the removed ones.
    async fn lock_for_target(
        &self,
        current: &AppEntry,
        request: &AppRequest,
    ) -> anyhow::Result<Option<deploy::AppLock>> {
        let moved = request.target != current.target;
        if !moved && request.spec.targets == current.spec.targets {
            return Ok(None);
        }
        let lock = self.lock_app(current)?;
        if moved && !self.store.deployments(current.id, 1).await?.is_empty() {
            return Err(Error::AppTargetFixed {
                name: current.name.to_string(),
            }
            .into());
        }
        Ok(Some(lock))
    }

    /// Saves the name, the target and the spec of an app. The proxy of a running app follows
    /// its own settings of the spec at once ([`AppSpec::apply_live_fields`]); the containers
    /// change at the next deployment.
    ///
    /// The server loop must not call it, because it waits for the server loop.
    pub async fn update_app(
        &self,
        id: ShortId,
        mut request: AppRequest,
        now: u64,
    ) -> anyhow::Result<AppEntry> {
        let current = self.app(id).await?;
        request.spec.preview_of = current.spec.preview_of.clone();
        request.spec.replica_of = current.spec.replica_of;
        let hook = self.check_request_for(Some(id), &request).await?;
        let _lock = self.lock_for_target(&current, &request).await?;
        let proxy_changed = self.check_live_fields(&current, &request).await?;
        let app = AppEntry {
            id,
            name: request.name,
            target: request.target,
            spec: request.spec,
            git_token_set: current.git_token_set,
            webhook_secret_set: current.webhook_secret_set,
            hook: None,
            update: current.update,
            catalog_update: None,
            stopped: current.stopped,
            deploy_needed: false,
            running_rollback: false,
            created_at: current.created_at,
            updated_at: now,
        };
        written(self.store.update_app(&app).await?, &app)?;
        if proxy_changed {
            self.publish().await;
        }
        self.sync_running_limits(&app).await;
        self.sync_app_hook(id, hook, now).await?;
        self.app(id).await
    }

    /// Deletes an app with its containers, its network, its environment and its deployments.
    /// Its pull request previews go with it, because only the webhook of the app removes a
    /// preview. A database that another app uses cannot be deleted.
    pub async fn delete_app(self: &Arc<Self>, id: ShortId) -> anyhow::Result<AppEntry> {
        let app = self.app(id).await?;
        self.ensure_database_free(&app).await?;
        let lock = self.lock_app(&app)?;
        let deleted = self.delete_with_previews(&app).await;
        drop(lock);
        // A failure can follow the deletion of a preview, so the routes follow in every case.
        self.publish().await;
        match deleted {
            Ok(deleted) => {
                self.forget_queued_hook(id);
                Ok(deleted)
            }
            Err(err) => {
                self.clone().run_queued_hook(id).await;
                Err(err)
            }
        }
    }

    /// Deletes the previews of an app, then the app.
    async fn delete_with_previews(&self, app: &AppEntry) -> anyhow::Result<AppEntry> {
        self.delete_previews_of(app.id).await?;
        let deleted = self.perform_delete_app(app, app.id).await?;
        // A webhook of the app can add a preview until the app is gone. The app is deleted by
        // now, so a preview that cannot go with it is only named in the log.
        if let Err(err) = self.delete_previews_of(app.id).await {
            error!(app = %app.id, "failed to delete a preview that came during the deletion of its app: {err:#}");
        }
        Ok(deleted)
    }

    /// Deletes every preview of an app. A preview that a job holds refuses the deletion before
    /// another preview goes.
    async fn delete_previews_of(&self, parent: ShortId) -> anyhow::Result<()> {
        let mut previews = self.store.apps().await?;
        previews.retain(|app| {
            let preview = app.spec.preview_of.as_ref();
            preview.is_some_and(|preview| preview.parent_id == parent)
        });
        if let Some(held) = self.held_app(&previews) {
            return Err(Error::AppBusy { name: held }.into());
        }
        for preview in &previews {
            let _lock = self.lock_app(preview)?;
            self.perform_delete_app(preview, preview.id).await?;
            self.forget_queued_hook(preview.id);
        }
        Ok(())
    }

    /// The name of the first app of `apps` that a job holds.
    fn held_app(&self, apps: &[AppEntry]) -> Option<String> {
        let busy = self.busy_apps();
        let held = apps.iter().find(|app| busy.contains(&app.id))?;
        Some(held.name.to_string())
    }

    async fn perform_delete_app(&self, app: &AppEntry, id: ShortId) -> anyhow::Result<AppEntry> {
        self.cleanup_app_targets(app, id).await?;
        self.drop_app_hook(id).await?;
        if !self.store.delete_app(id).await? {
            return Err(not_found(id));
        }
        self.retire_backup_dirs(app.id).await?;
        Ok(app.clone())
    }

    /// Sets aside both backup directories of a deleted app, the database dumps at `<id>` and the
    /// volume snapshots at `volumes/<id>`, as `<id>.deleted-<unix ms>`. Keyed by the immutable id
    /// and run for every app, so a new app with the same name never reaches a deleted app's
    /// dumps, WAL timeline or volume snapshots. The directories stay on the disk under the
    /// retired name.
    async fn retire_backup_dirs(&self, id: ShortId) -> anyhow::Result<()> {
        let stamp = crate::clock::unix_ms();
        for root in [self.backup_dir.clone(), self.backup_dir.join("volumes")] {
            let dir = root.join(id.to_string());
            if tokio::fs::try_exists(&dir).await? {
                rename_backups(&dir, &root.join(format!("{id}.deleted-{stamp}"))).await?;
            }
        }
        Ok(())
    }

    /// Moves the backups of an older release, which named the directories after the apps, to the
    /// app ids. It runs once: later a directory with the name of an app can belong to another
    /// app. An error stops the platform, and the next start finishes the move.
    async fn migrate_backup_dirs_to_id(&self) -> anyhow::Result<()> {
        let marker = self.backup_dir.join(BACKUP_LAYOUT_MARKER);
        if tokio::fs::try_exists(&marker).await? {
            return Ok(());
        }
        let mut apps = self.store.apps().await?;
        migrate_name_dirs(&self.backup_dir.join("volumes"), &apps).await?;
        // The directory `volumes` holds the volume backups of every app.
        apps.retain(|app| {
            let reserved = app.name.as_str() == "volumes";
            if reserved && app.spec.database.is_some() {
                warn!(app = %app.id, "the old backups of the database named volumes stay in place");
            }
            !reserved
        });
        migrate_name_dirs(&self.backup_dir, &apps).await?;
        crate::config::file::write_atomic(&marker, "id\n").await
    }

    async fn cleanup_app_targets(&self, app: &AppEntry, id: ShortId) -> anyhow::Result<()> {
        if !self.store.deployments(id, 1).await?.is_empty() {
            let mut targets = app.spec.targets_or_default(app.target);
            // The running deployment can still have containers on a target that left the list.
            for target in self.running_targets(id, app.target).await? {
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
            for target in targets {
                self.remove_app_resources(&self.backend(target), id).await?;
            }
        }
        Ok(())
    }

    /// The targets that hold the containers of the running deployment of an app.
    async fn running_targets(
        &self,
        app: ShortId,
        primary: ShortId,
    ) -> anyhow::Result<Vec<ShortId>> {
        Ok(match self.store.running_targets(app).await? {
            Some(targets) if targets.is_empty() => vec![primary],
            Some(targets) => targets,
            None => Vec::new(),
        })
    }

    /// Checks for image updates of an app.
    pub async fn check_app_update(
        self: &Arc<Self>,
        id: ShortId,
    ) -> anyhow::Result<ImageUpdateStatus> {
        let status = image_check::check_app(self, id).await?;
        let app = self.app(id).await?;
        image_check::auto_deploy_if_needed(self, &app, &status).await?;
        Ok(status)
    }

    /// Refuses the deletion of a database that another app uses or that has read replicas.
    async fn ensure_database_free(&self, app: &AppEntry) -> anyhow::Result<()> {
        if app.spec.database.is_none() {
            return Ok(());
        }
        let apps = self.store.apps().await?;
        let in_use = apps.iter().any(|other| {
            other.spec.uses_database == Some(app.id) || other.spec.replica_of == Some(app.id)
        });
        if in_use {
            Err(Error::DatabaseInUse {
                name: app.name.to_string(),
            }
            .into())
        } else {
            Ok(())
        }
    }

    /// The environment variables of an app without the values of the secret variables.
    pub async fn env(&self, id: ShortId) -> anyhow::Result<Vec<EnvEntry>> {
        self.app(id).await?;
        let stored = self.store.env(id).await?;
        stored
            .into_iter()
            .map(|var| {
                let value = if var.secret {
                    None
                } else {
                    Some(self.open_value(id, &var)?)
                };
                Ok(EnvEntry {
                    key: var.key.parse()?,
                    value,
                    secret: var.secret,
                })
            })
            .collect()
    }

    /// The keys of the secret variables of an app that hold a real value, not an empty one or a
    /// template placeholder. The values themselves never leave the platform.
    pub async fn filled_secret_keys(&self, id: ShortId) -> anyhow::Result<Vec<String>> {
        self.app(id).await?;
        let mut keys = Vec::new();
        for var in self.store.env(id).await? {
            if var.secret
                && !r3v3rs3_api::compose_env::is_empty_or_placeholder(&self.open_value(id, &var)?)
            {
                keys.push(var.key);
            }
        }
        Ok(keys)
    }

    /// Replaces the environment variables of an app. A secret variable without a value keeps
    /// its current value.
    pub async fn set_env(&self, id: ShortId, entries: Vec<EnvEntry>) -> anyhow::Result<()> {
        self.app(id).await?;
        let current = self
            .store
            .env(id)
            .await?
            .into_iter()
            .map(|var| (var.key.clone(), var))
            .collect::<BTreeMap<_, _>>();
        let mut keys = HashSet::new();
        let mut stored = Vec::with_capacity(entries.len());
        for entry in entries {
            if !keys.insert(entry.key.as_str().to_string()) {
                return Err(invalid_env(&format!(
                    "{} is listed twice",
                    entry.key.as_str()
                )));
            }
            stored.push(self.stored_env(id, entry, &current)?);
        }
        self.store.replace_env(id, &stored).await
    }

    /// Copies non-secret environment variables from one app to another, re-sealing them with the target app's AAD.
    /// Secret environment variables are omitted to prevent leakage to preview environments.
    pub(super) async fn copy_non_secret_app_env(
        &self,
        from: ShortId,
        to: ShortId,
    ) -> anyhow::Result<()> {
        let source_vars = self.store.env(from).await?;
        let mut new_vars = Vec::with_capacity(source_vars.len());
        for var in source_vars {
            if var.secret {
                continue;
            }
            let value = self.open_value(from, &var)?;
            let sealed = self.keys().seal(&env_aad(to, &var.key), value.as_bytes())?;
            new_vars.push(crate::platform::store::StoredEnv {
                key: var.key,
                sealed,
                secret: false,
            });
        }
        self.store.replace_env(to, &new_vars).await
    }

    /// Lists all environment variable groups with summary information.
    pub async fn list_env_groups(&self) -> anyhow::Result<Vec<EnvGroupSummary>> {
        self.store.list_env_groups().await
    }

    /// The environment variable group and its variables (without secret values).
    pub async fn env_group(&self, id: ShortId) -> anyhow::Result<EnvGroup> {
        let stored_group = self
            .store
            .env_group(id)
            .await?
            .ok_or_else(|| not_found(id))?;
        let stored_vars = self.store.env_group_vars(id).await?;
        let variables = stored_vars
            .into_iter()
            .map(|var| {
                let value = if var.secret {
                    None
                } else {
                    Some(self.open_value(id, &var)?)
                };
                Ok(EnvEntry {
                    key: var.key.parse()?,
                    value,
                    secret: var.secret,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(EnvGroup {
            id: stored_group.id,
            name: stored_group.name,
            description: stored_group.description,
            variables,
            created_at: stored_group.created_at,
            updated_at: stored_group.updated_at,
        })
    }

    /// Creates a new environment variable group.
    pub async fn create_env_group(&self, spec: EnvGroupSpec, now: u64) -> anyhow::Result<EnvGroup> {
        spec.validate()?;
        if self.store.env_group_by_name(&spec.name).await?.is_some() {
            return Err(Error::InvalidEnvGroup {
                reason: format!("group with name '{}' already exists", spec.name),
            }
            .into());
        }
        let id = self.free_env_group_id().await?;
        let empty_current = BTreeMap::new();
        let mut vars = Vec::with_capacity(spec.variables.len());
        for entry in spec.variables {
            vars.push(self.stored_env(id, entry, &empty_current)?);
        }
        self.store
            .insert_env_group(
                &StoredEnvGroup {
                    id,
                    name: spec.name,
                    description: spec.description,
                    created_at: now,
                    updated_at: now,
                },
                &vars,
            )
            .await?;
        self.env_group(id).await
    }

    /// Updates an environment variable group and replaces its variables.
    pub async fn update_env_group(
        &self,
        id: ShortId,
        spec: EnvGroupSpec,
        now: u64,
    ) -> anyhow::Result<EnvGroup> {
        spec.validate()?;
        let current = self
            .store
            .env_group(id)
            .await?
            .ok_or_else(|| not_found(id))?;
        self.check_group_name_unique(&spec.name, &current.name)
            .await?;
        let vars = self.prepare_updated_group_vars(id, spec.variables).await?;
        self.store
            .update_env_group(
                &StoredEnvGroup {
                    id,
                    name: spec.name,
                    description: spec.description,
                    created_at: current.created_at,
                    updated_at: now,
                },
                &vars,
            )
            .await?;
        self.env_group(id).await
    }

    async fn check_group_name_unique(
        &self,
        new_name: &str,
        current_name: &str,
    ) -> anyhow::Result<()> {
        if new_name != current_name && self.store.env_group_by_name(new_name).await?.is_some() {
            return Err(Error::InvalidEnvGroup {
                reason: format!("group with name '{new_name}' already exists"),
            }
            .into());
        }
        Ok(())
    }

    async fn prepare_updated_group_vars(
        &self,
        id: ShortId,
        variables: Vec<EnvEntry>,
    ) -> anyhow::Result<Vec<StoredEnv>> {
        let current_vars = self
            .store
            .env_group_vars(id)
            .await?
            .into_iter()
            .map(|var| (var.key.clone(), var))
            .collect::<BTreeMap<_, _>>();
        let mut vars = Vec::with_capacity(variables.len());
        for entry in variables {
            vars.push(self.stored_env(id, entry, &current_vars)?);
        }
        Ok(vars)
    }

    /// Deletes an environment variable group.
    pub async fn delete_env_group(&self, id: ShortId) -> anyhow::Result<EnvGroup> {
        let group = self.env_group(id).await?;
        let apps = self.store.apps().await?;
        let in_use = apps.iter().any(|app| app.spec.env_groups.contains(&id));
        if in_use {
            return Err(Error::InvalidEnvGroup {
                reason: "cannot delete environment variable group currently linked to apps".into(),
            }
            .into());
        }
        self.store.delete_env_group(id).await?;
        Ok(group)
    }

    async fn free_env_group_id(&self) -> anyhow::Result<ShortId> {
        for _ in 0..16 {
            let id = new_id()?;
            if self.store.env_group(id).await?.is_none() {
                return Ok(id);
            }
        }
        Err(anyhow::anyhow!("no free env group id"))
    }

    /// Sets the token that clones the private repository of an app, and returns the app.
    pub async fn set_git_token(&self, id: ShortId, token: &str) -> anyhow::Result<AppEntry> {
        self.app(id).await?;
        check_git_token(token)?;
        let sealed = self.keys().seal(&git_token_aad(id), token.as_bytes())?;
        self.store.set_secret(id, GIT_TOKEN, &sealed).await?;
        self.app(id).await
    }

    /// Deletes the Git token of an app, and returns the app.
    pub async fn delete_git_token(&self, id: ShortId) -> anyhow::Result<AppEntry> {
        self.app(id).await?;
        self.store.delete_secret(id, GIT_TOKEN).await?;
        self.app(id).await
    }

    /// The credential that clones the repository of an app: the current token of its Git
    /// provider connection, or its own Git token.
    async fn git_credential(
        &self,
        app: ShortId,
        connection: Option<ShortId>,
    ) -> anyhow::Result<Option<GitCredential>> {
        match connection {
            Some(connection) => Ok(Some(self.connection_credential(connection).await?)),
            None => Ok(self.git_token(app).await?.map(GitCredential::token)),
        }
    }

    /// The Git token of an app, opened for one clone.
    pub(crate) async fn git_token(&self, id: ShortId) -> anyhow::Result<Option<String>> {
        let Some(sealed) = self.store.secret(id, GIT_TOKEN).await? else {
            return Ok(None);
        };
        let token = self.keys().open(&git_token_aad(id), &sealed)?;
        Ok(Some(
            String::from_utf8(token).context("the Git token is not UTF-8")?,
        ))
    }

    /// The latest deployments of an app, the newest first.
    pub async fn deployments(&self, id: ShortId) -> anyhow::Result<Vec<DeploymentEntry>> {
        self.app(id).await?;
        self.store.deployments(id, DEPLOYMENT_LIST_LIMIT).await
    }

    /// The latest deployments across all apps, the newest first.
    pub async fn recent_deployments(&self, limit: u32) -> anyhow::Result<Vec<DeploymentEntry>> {
        self.store.recent_deployments(limit).await
    }

    /// The running deployment of every app.
    pub async fn running_deployments(&self) -> anyhow::Result<Vec<store::RunningDeployment>> {
        self.store.running_deployments().await
    }

    /// The last `tail` lines of the container log of the running deployment of an app. An app
    /// without a running deployment has an empty log.
    pub async fn app_log(
        &self,
        id: ShortId,
        tail: u32,
        service: Option<&str>,
    ) -> anyhow::Result<AppLog> {
        let app = self.app(id).await?;
        let running = self.store.running_deployment(id).await?;
        self.log_of(&app, running, tail, service).await
    }

    /// The log of an app that was loaded with its running deployment.
    async fn log_of(
        &self,
        app: &AppEntry,
        running: Option<ShortId>,
        tail: u32,
        service: Option<&str>,
    ) -> anyhow::Result<AppLog> {
        let Some(deployment) = running else {
            return Ok(AppLog {
                log: String::new(),
                running: false,
            });
        };
        let name = self
            .resolve_container_name(app, deployment, service)
            .await?;
        let runtime = self.runtime(app.target);
        let log = runtime.logs(&name, tail.clamp(1, MAX_LOG_TAIL)).await?;
        Ok(AppLog { log, running: true })
    }

    /// Streams the container logs of the running deployment of an app.
    pub async fn app_log_stream(
        &self,
        id: ShortId,
        tail: u32,
        service: Option<&str>,
    ) -> anyhow::Result<(bool, hyper::Response<hyper::body::Incoming>)> {
        let app = self.app(id).await?;
        let Some(deployment) = self.store.running_deployment(id).await? else {
            return Err(Error::AppNotRunning {
                name: app.name.to_string(),
            }
            .into());
        };
        let name = self
            .resolve_container_name(&app, deployment, service)
            .await?;
        let runtime = self.runtime(app.target);
        runtime
            .logs_stream(&name, tail.clamp(1, MAX_LOG_TAIL))
            .await
    }

    /// Returns the aggregated log file sizes and container log info for an app.
    pub async fn app_log_size(&self, id: ShortId) -> anyhow::Result<AppLogsOverview> {
        let app = self.app(id).await?;
        let Some(deployment) = self.store.running_deployment(id).await? else {
            return Ok(AppLogsOverview {
                app_id: id.to_string(),
                total_size_bytes: 0,
                containers: Vec::new(),
            });
        };
        let runtime = self.runtime(app.target);
        let cnames = self.collect_app_container_names(&app, deployment).await?;
        log_overview(runtime.as_ref(), id, &cnames).await
    }

    /// Vacuums (truncates) container log files for an app.
    pub async fn vacuum_app_logs(&self, id: ShortId) -> anyhow::Result<LogVacuumResult> {
        let app = self.app(id).await?;
        let Some(deployment) = self.store.running_deployment(id).await? else {
            return Ok(LogVacuumResult {
                app_id: Some(id.to_string()),
                truncated_files: 0,
                freed_bytes: 0,
            });
        };
        let runtime = self.runtime(app.target);
        let cnames = self.collect_app_container_names(&app, deployment).await?;
        let mut truncated_files = 0usize;
        let mut freed_bytes = 0u64;

        for cname in cnames {
            let res = runtime.vacuum_container_logs(&cname).await?;
            truncated_files += res.truncated_files;
            freed_bytes += res.freed_bytes;
        }

        Ok(LogVacuumResult {
            app_id: Some(id.to_string()),
            truncated_files,
            freed_bytes,
        })
    }

    async fn collect_app_container_names(
        &self,
        app: &AppEntry,
        deployment: ShortId,
    ) -> anyhow::Result<Vec<ContainerName>> {
        let containers = self.project_containers(app).await?;
        container_names(app, deployment, &containers)
    }

    /// The containers of the Compose project of an app. Another app has none.
    async fn project_containers(&self, app: &AppEntry) -> anyhow::Result<Vec<ContainerSummary>> {
        if !app.spec.source.is_compose() {
            return Ok(Vec::new());
        }
        let project = compose::project_name(app.id)?;
        let runtime = self.runtime(app.target);
        runtime.list_project_containers(&project).await
    }

    async fn resolve_container_name(
        &self,
        app: &AppEntry,
        deployment: ShortId,
        service: Option<&str>,
    ) -> anyhow::Result<ContainerName> {
        let Some(service) = service.filter(|s| !s.is_empty()) else {
            return proxy::container_name(app.id, deployment);
        };
        if !app.spec.source.is_compose() {
            return Err(Error::ServiceNotFound {
                service: service.to_string(),
            }
            .into());
        }
        let project = compose::project_name(app.id)?;
        let runtime = self.runtime(app.target);
        let containers = runtime.list_project_containers(&project).await?;
        find_service_container(&containers, service)
    }

    /// Returns the services and health of a Compose app.
    pub async fn app_services(&self, id: ShortId) -> anyhow::Result<Vec<ComposeServiceStatus>> {
        let app = self.app(id).await?;
        if !app.spec.source.is_compose() {
            return Ok(Vec::new());
        }
        let Some(_deployment) = self.store.running_deployment(id).await? else {
            return Ok(Vec::new());
        };
        let containers = self.project_containers(&app).await?;
        let runtime = self.runtime(app.target);
        Ok(service_statuses(runtime.as_ref(), containers).await)
    }

    /// Returns the aggregated dashboard summary of an app. The panel asks for it every few
    /// seconds, so the app, its running deployment and the containers of its Compose project
    /// are read once and every part uses them. The parts load at the same time, so a slow part
    /// does not add its time to the others.
    ///
    /// A failed read of the platform database fails the whole summary, like the read of the app
    /// itself. A part that the container runtime did not answer is empty and named in
    /// `unavailable`, so the other parts still load.
    pub async fn app_dashboard(&self, id: ShortId) -> anyhow::Result<AppDashboardSummary> {
        let app = self.app(id).await?;
        let deployments = self.store.deployments(id, DEPLOYMENT_LIST_LIMIT).await?;
        let latest_deployment = deployments.first().cloned();
        let running_id = self.store.running_deployment(id).await?;
        let running_deployment =
            running_id.and_then(|rid| deployments.iter().find(|d| d.id == rid).cloned());
        let mut unavailable = Vec::new();
        let ((services, log_size_bytes), diagnostics, metrics, (logs_preview, logs_error)) = tokio::join!(
            self.dashboard_containers(&app, running_id, &mut unavailable),
            self.resource_diagnostics_of(&app, running_id),
            self.metrics_points(id, 1),
            self.dashboard_log(&app, running_id),
        );
        let diagnostics = dashboard_part(
            &app,
            AppDashboardSection::Diagnostics,
            diagnostics,
            &mut unavailable,
        );
        let metrics = metrics?;
        let uptime_seconds = running_deployment.as_ref().map(|d| {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            now_ms.saturating_sub(d.started_at) / 1000
        });

        Ok(AppDashboardSummary {
            unavailable,
            app,
            latest_deployment,
            running_deployment,
            services,
            diagnostics,
            metrics,
            logs_preview,
            logs_error,
            log_size_bytes,
            uptime_seconds,
        })
    }

    /// The last log lines of the dashboard, with the reason when they could not be read. The
    /// read waits at most `DASHBOARD_LOG_TIMEOUT`, because a Docker Engine can hold a log request
    /// open without an answer.
    async fn dashboard_log(
        &self,
        app: &AppEntry,
        running: Option<ShortId>,
    ) -> (String, Option<String>) {
        let log = self.log_of(app, running, 15, None);
        match tokio::time::timeout(DASHBOARD_LOG_TIMEOUT, log).await {
            Ok(Ok(log)) => (log.log, None),
            Ok(Err(err)) => (String::new(), Some(format!("{err:#}"))),
            Err(_) => (
                String::new(),
                Some(format!(
                    "the container log did not answer within {} ms",
                    DASHBOARD_LOG_TIMEOUT.as_millis()
                )),
            ),
        }
    }

    /// The services of the dashboard and the size of the container logs, from one list of the
    /// containers. A part that could not be read is empty and goes into `unavailable`. Without
    /// the list of the containers neither part can be read.
    async fn dashboard_containers(
        &self,
        app: &AppEntry,
        running: Option<ShortId>,
        unavailable: &mut Vec<AppDashboardSection>,
    ) -> (Vec<ComposeServiceStatus>, Option<u64>) {
        let Some(deployment) = running else {
            return (Vec::new(), Some(0));
        };
        let containers = self.project_containers(app).await;
        let services = AppDashboardSection::Services;
        let Some(containers) = dashboard_part(app, services, containers, unavailable) else {
            unavailable.push(AppDashboardSection::LogSize);
            return (Vec::new(), None);
        };
        let runtime = self.runtime(app.target);
        let names = container_names(app, deployment, &containers);
        let (services, size) = tokio::join!(
            service_statuses(runtime.as_ref(), containers),
            log_size(runtime.as_ref(), app.id, names),
        );
        let size = dashboard_part(app, AppDashboardSection::LogSize, size, unavailable);
        (services, size)
    }

    /// Returns the architecture dependency graph and topology of a Compose app.
    pub async fn app_topology(&self, id: ShortId) -> anyhow::Result<ComposeTopology> {
        let app = self.app(id).await?;
        let (yaml, entrypoint) = match app.spec.source {
            AppSource::Compose {
                compose_yaml: Some(yaml),
                service,
                ..
            } => (yaml, Some(service.to_string())),
            AppSource::Compose { .. } => self.running_compose(id).await?,
            _ => (String::new(), None),
        };

        let statuses = self.app_services(id).await.unwrap_or_default();
        let topology = parse_compose_topology(&yaml, Some(&statuses), entrypoint.as_deref())
            .map_err(|e| anyhow::anyhow!("failed to parse compose topology: {e}"))?;
        Ok(topology)
    }

    /// Opens a terminal into the container of the running deployment of an app. Only the local
    /// target carries a terminal; an agent target answers `terminal_unsupported`.
    pub async fn app_terminal(
        &self,
        id: ShortId,
        cols: u16,
        rows: u16,
        shell: Option<&str>,
    ) -> anyhow::Result<(String, ExecHandle)> {
        let app = self.app(id).await?;
        if !is_local(app.target) {
            return Err(Error::TerminalUnsupported.into());
        }
        let Some(deployment) = self.store.running_deployment(id).await? else {
            return Err(Error::AppNotRunning {
                name: app.name.to_string(),
            }
            .into());
        };
        let name = proxy::container_name(id, deployment)?;
        let cmd = terminal::resolve_shell_command(shell, app.spec.database.as_deref());
        let cmd_refs: Vec<&str> = cmd.iter().map(|s| s.as_str()).collect();
        let exec = self.local.exec(&name, cols, rows, &cmd_refs).await?;
        Ok((name.to_string(), exec))
    }

    /// The files of the running deployment of an app, over the archive API. Only the local
    /// target carries them; an agent target answers `terminal_unsupported`.
    async fn file_runtime(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(AppEntry, ContainerName, Arc<dyn ContainerRuntime>)> {
        let app = self.app(id).await?;
        if !is_local(app.target) {
            return Err(Error::TerminalUnsupported.into());
        }
        let Some(deployment) = self.store.running_deployment(id).await? else {
            return Err(Error::AppNotRunning {
                name: app.name.to_string(),
            }
            .into());
        };
        let name = proxy::container_name(id, deployment)?;
        let runtime = self.runtime(app.target);
        Ok((app, name, runtime))
    }

    /// The entries of a directory inside the container of the running deployment.
    pub async fn list_files(&self, id: ShortId, path: &str) -> anyhow::Result<Vec<FileEntry>> {
        let (_, name, runtime) = self.file_runtime(id).await?;
        runtime.list_dir(&name, path).await
    }

    /// Removes a file or a directory inside the container of the running deployment.
    pub async fn delete_path(&self, id: ShortId, path: &str) -> anyhow::Result<()> {
        let (_, name, runtime) = self.file_runtime(id).await?;
        runtime.remove_path(&name, path).await
    }

    pub async fn deployment(&self, id: ShortId) -> anyhow::Result<DeploymentEntry> {
        self.store
            .deployment(id)
            .await?
            .ok_or_else(|| not_found(id))
    }

    async fn check_preview_parent(
        store: &PlatformStore,
        preview: &PreviewParent,
    ) -> anyhow::Result<()> {
        let Some(parent) = store.app(preview.parent_id).await? else {
            return Err(not_found(preview.parent_id));
        };
        if parent.spec.preview.is_none() {
            return Err(anyhow!("parent app has no preview configuration"));
        }
        Ok(())
    }

    async fn check_env_groups(store: &PlatformStore, groups: &[ShortId]) -> anyhow::Result<()> {
        for group_id in groups {
            if store.env_group(*group_id).await?.is_none() {
                return Err(not_found(*group_id));
            }
        }
        Ok(())
    }

    /// Checks a request and returns the webhook target of its connection.
    async fn check_request(
        &self,
        request: &AppRequest,
    ) -> anyhow::Result<Option<app_hooks::HookTarget>> {
        self.check_request_for(None, request).await
    }

    async fn check_host_port(
        &self,
        port: Option<u16>,
        app_id: Option<ShortId>,
    ) -> anyhow::Result<()> {
        if let Some(port) = port
            && !self.is_host_port_available(port, app_id).await?
        {
            return Err(Error::HostPortUnavailable { port }.into());
        }
        Ok(())
    }

    async fn check_request_for(
        &self,
        app_id: Option<ShortId>,
        request: &AppRequest,
    ) -> anyhow::Result<Option<app_hooks::HookTarget>> {
        request.spec.validate()?;
        self.check_host_port(request.spec.host_port, app_id).await?;
        for target in std::iter::once(&request.target).chain(&request.spec.targets) {
            if !self.store.has_target(*target).await? {
                return Err(not_found(*target));
            }
        }
        Self::check_env_groups(&self.store, &request.spec.env_groups).await?;
        Self::check_boundaries(&self.store, &request.spec, app_id).await?;
        if let Some(preview) = &request.spec.preview_of {
            Self::check_preview_parent(&self.store, preview).await?;
        }
        self.hook_target(&request.spec).await
    }

    async fn check_boundaries(
        store: &PlatformStore,
        spec: &AppSpec,
        app_id: Option<ShortId>,
    ) -> anyhow::Result<()> {
        Self::check_project_and_env(store, spec).await?;
        Self::check_uses_database(store, spec).await?;
        Self::check_replica_of(store, spec, app_id).await
    }

    async fn check_project_and_env(store: &PlatformStore, spec: &AppSpec) -> anyhow::Result<()> {
        if let Some(project_id) = spec.project_id
            && store.project(project_id).await?.is_none()
        {
            return Err(not_found(project_id));
        }
        if let Some(env_id) = spec.environment_id {
            let Some(env) = store.environment(env_id).await? else {
                return Err(not_found(env_id));
            };
            if Some(env.project_id) != spec.project_id {
                return Err(anyhow!("environment does not belong to the app's project"));
            }
        }
        Ok(())
    }

    async fn check_uses_database(store: &PlatformStore, spec: &AppSpec) -> anyhow::Result<()> {
        let Some(db_id) = spec.uses_database else {
            return Ok(());
        };
        let Some(db) = store.app(db_id).await? else {
            return Err(not_found(db_id));
        };
        if db.spec.database.is_none() {
            return Err(anyhow!("the referenced app {db_id} is not a database"));
        }
        // A database without a project is a shared server: every app may use it, and each
        // project environment gets its own database and user on it.
        if tenant::is_shared(&db) {
            return Ok(());
        }
        if db.spec.project_id != spec.project_id {
            return Err(anyhow!(
                "referenced database belongs to a different project"
            ));
        }
        if db.spec.environment_id != spec.environment_id {
            return Err(anyhow!(
                "referenced database belongs to a different environment"
            ));
        }
        Ok(())
    }

    async fn check_replica_of(
        store: &PlatformStore,
        spec: &AppSpec,
        app_id: Option<ShortId>,
    ) -> anyhow::Result<()> {
        let Some(primary_id) = spec.replica_of else {
            return Ok(());
        };
        let Some(primary) = store.app(primary_id).await? else {
            return Err(not_found(primary_id));
        };
        if primary.spec.replica_of.is_some() {
            return Err(anyhow!(
                "replicas can only be created from primary databases"
            ));
        }
        if primary.spec.database.is_none() {
            return Err(anyhow!("referenced primary {primary_id} is not a database"));
        }
        if primary.spec.project_id != spec.project_id {
            return Err(anyhow!(
                "referenced primary database belongs to a different project"
            ));
        }
        if primary.spec.environment_id != spec.environment_id {
            return Err(anyhow!(
                "referenced primary database belongs to a different environment"
            ));
        }
        Self::check_replica_count(store, primary_id, app_id).await
    }

    async fn check_replica_count(
        store: &PlatformStore,
        primary_id: ShortId,
        app_id: Option<ShortId>,
    ) -> anyhow::Result<()> {
        let apps = store.apps().await?;
        let count = apps
            .iter()
            .filter(|a| a.spec.replica_of == Some(primary_id) && Some(a.id) != app_id)
            .count();
        if count >= MAX_REPLICAS_PER_PRIMARY {
            return Err(anyhow!(
                "maximum number of read replicas ({MAX_REPLICAS_PER_PRIMARY}) exceeded for primary database"
            ));
        }
        Ok(())
    }

    fn stored_env(
        &self,
        id: ShortId,
        entry: EnvEntry,
        current: &BTreeMap<String, StoredEnv>,
    ) -> anyhow::Result<StoredEnv> {
        let key = entry.key.as_str().to_string();
        let sealed = match (entry.value, current.get(&key)) {
            (Some(value), _) => {
                check_env_value(&key, &value)?;
                self.keys().seal(&env_aad(id, &key), value.as_bytes())?
            }
            // Only a secret variable keeps its value, so a variable does not turn secret with
            // the value that the API showed before.
            (None, Some(saved)) if entry.secret && saved.secret => saved.sealed.clone(),
            (None, _) => return Err(invalid_env(&format!("{key} needs a value"))),
        };
        Ok(StoredEnv {
            key,
            sealed,
            secret: entry.secret,
        })
    }

    pub(crate) fn open_value(&self, id: ShortId, var: &StoredEnv) -> anyhow::Result<String> {
        let value = self.keys().open(&env_aad(id, &var.key), &var.sealed)?;
        String::from_utf8(value).context("an environment value is not UTF-8")
    }

    /// Rotates the platform encryption key: seals all stored secrets with a new key and keeps the
    /// previous key in `r3v3rs3.key.old`. The rotation goes on when the caller goes away.
    pub async fn rotate_platform_key(
        self: &Arc<Self>,
    ) -> anyhow::Result<r3v3rs3_api::platform::KeyRotationReport> {
        let platform = self.clone();
        let job = self.track_job();
        tokio::spawn(async move {
            let _job = job;
            rotate::run_key_rotation(platform.pool(), &platform.config_dir, &platform.keys).await
        })
        .await?
    }

    pub async fn is_host_port_available(
        &self,
        port: u16,
        excluding_app: Option<ShortId>,
    ) -> anyhow::Result<bool> {
        if self.store.is_host_port_used(port, excluding_app).await? {
            return Ok(false);
        }
        Ok(host_port_free(port))
    }

    /// A free port of `127.0.0.1` for a fixed host port, not used by any registered app or active socket.
    pub async fn allocate_host_port(&self) -> anyhow::Result<u16> {
        for _ in 0..100 {
            let candidate = allocate_ephemeral_port()?;
            if self.is_host_port_available(candidate, None).await? {
                return Ok(candidate);
            }
        }
        anyhow::bail!("failed to allocate a free host port after 100 attempts")
    }
}

/// The associated data of a sealed value binds it to its app and its key, so a value copied to
/// another row does not open.
pub(super) fn env_aad(app: ShortId, key: &str) -> String {
    format!("app/{app}/env/{key}")
}

/// Whether nothing listens on the fixed host port of `127.0.0.1` right now. The check is
/// best effort: between it and the deployment another process can take the port, and the
/// deployment fails with the reason of Docker.
fn host_port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// A free port of `127.0.0.1` for a fixed host port, chosen by the kernel.
fn allocate_ephemeral_port() -> anyhow::Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

pub fn allocate_host_port() -> anyhow::Result<u16> {
    allocate_ephemeral_port()
}

pub(super) fn git_token_aad(app: ShortId) -> String {
    secret_aad(app, GIT_TOKEN)
}

/// The associated data of a sealed `app_secrets` row binds it to its app and its name.
pub(super) fn secret_aad(app: ShortId, name: &str) -> String {
    format!("app/{app}/secret/{name}")
}

/// A token is one word of printable ASCII, because git sends it in an HTTP header.
fn check_git_token(token: &str) -> anyhow::Result<()> {
    let valid = !token.is_empty()
        && token.len() <= MAX_GIT_TOKEN_LENGTH
        && token.chars().all(|c| c.is_ascii_graphic());
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidContainerSpec {
            reason: "a Git token is up to 4096 printable ASCII characters without spaces"
                .to_string(),
        }
        .into())
    }
}

fn check_env_value(key: &str, value: &str) -> anyhow::Result<()> {
    if value.contains('\0') {
        return Err(invalid_env(&format!(
            "the value of {key} contains a NUL character"
        )));
    }
    if value.len() > MAX_ENV_VALUE_LENGTH {
        return Err(invalid_env(&format!("the value of {key} is too long")));
    }
    Ok(())
}

fn invalid_env(reason: &str) -> anyhow::Error {
    Error::InvalidContainerSpec {
        reason: reason.to_string(),
    }
    .into()
}

/// Whether a target is the Docker Engine of the server itself.
fn is_local(target: ShortId) -> bool {
    target.to_string() == LOCAL_TARGET
}

pub fn not_found(id: ShortId) -> anyhow::Error {
    Error::IdNotFound { id: id.to_string() }.into()
}

/// The result of a write of an app.
fn written(write: Write, app: &AppEntry) -> anyhow::Result<()> {
    match write {
        Write::Done => Ok(()),
        Write::NameTaken => Err(name_taken(app).into()),
        Write::HostPortTaken => {
            let port = app.spec.host_port.unwrap_or_default();
            Err(Error::HostPortUnavailable { port }.into())
        }
        Write::NotFound => Err(not_found(app.id)),
    }
}

fn name_taken(app: &AppEntry) -> Error {
    Error::AppNameExists {
        name: app.name.to_string(),
    }
}

/// A new id in the form of the other ids of the server, for example `bcd-fgh`.
fn new_id() -> anyhow::Result<ShortId> {
    const TABLE: &[u8] = b"bcdfghjklmnpqrstvwxyz";
    let mut rng = rand::rng();
    let mut id = String::with_capacity(7);
    for index in 0..6 {
        if index == 3 {
            id.push('-');
        }
        let c = TABLE.choose(&mut rng).context("the id table is empty")?;
        id.push(char::from(*c));
    }
    Ok(id.parse()?)
}

/// The key of the environment values, created at the first start.
async fn open_keys(config_dir: &Path) -> anyhow::Result<ClusterKeys> {
    ensure_key_files(config_dir).await?;
    load_keys(config_dir).await
}

async fn database_exists(config_dir: &Path) -> bool {
    let db_path = config_dir.join(DATABASE_FILE);
    let legacy_db = config_dir.join("platform.db");
    tokio::fs::try_exists(&db_path).await.unwrap_or(false)
        || tokio::fs::try_exists(&legacy_db).await.unwrap_or(false)
}

async fn ensure_key_files(config_dir: &Path) -> anyhow::Result<()> {
    let key_path = config_dir.join(KEY_FILE);
    let legacy = config_dir.join("platform.key");
    if !tokio::fs::try_exists(&key_path).await? {
        if tokio::fs::try_exists(&legacy).await? {
            tokio::fs::rename(&legacy, &key_path).await?;
        } else if database_exists(config_dir).await {
            anyhow::bail!(
                "refuse to create a new platform key when the platform database already exists; restore {KEY_FILE} or platform.key"
            );
        } else {
            write_new_key_file(&key_path).await?;
        }
    }
    migrate_old_key_file(config_dir).await
}

async fn migrate_old_key_file(config_dir: &Path) -> anyhow::Result<()> {
    let old_key = config_dir.join(KEY_FILE_OLD);
    let legacy_old = config_dir.join("platform.key.old");
    if !tokio::fs::try_exists(&old_key).await? && tokio::fs::try_exists(&legacy_old).await? {
        tokio::fs::rename(&legacy_old, &old_key).await?;
    }
    Ok(())
}

/// The file in the backup directory that tells that its directories are named after app ids. It
/// stays beside the directories, because a disaster recovery bundle restores the database without
/// the backups: a mark in the database would go while the directories already carry the ids.
const BACKUP_LAYOUT_MARKER: &str = ".id-layout";

/// The prefix of a directory on its way from the app name to the app id. An app name never starts
/// with a dot.
const PARKED_PREFIX: &str = ".migrating-";

/// Renames the directories of `root` from app names to app ids. A name can look like the id of
/// another app, so every directory first leaves its name and only then takes its id.
async fn migrate_name_dirs(root: &Path, apps: &[AppEntry]) -> anyhow::Result<()> {
    if !tokio::fs::try_exists(root).await? {
        return Ok(());
    }
    for app in apps {
        park_name_dir(root, app).await?;
    }
    settle_parked_dirs(root).await
}

/// Takes the name from the directory of an app and leaves a link to the id in its place. A link
/// that is there already is the work of an interrupted run.
async fn park_name_dir(root: &Path, app: &AppEntry) -> anyhow::Result<()> {
    let named = root.join(app.name.as_str());
    if !tokio::fs::try_exists(&named).await?
        || tokio::fs::symlink_metadata(&named).await?.is_symlink()
    {
        return Ok(());
    }
    let parked = root.join(format!("{PARKED_PREFIX}{}", app.id));
    rename_backups(&named, &parked).await?;
    link_old_name(&named, app).await
}

/// Links the old name to the directory of the app. In an upgrade without downtime the previous
/// process still stores log files under the name, and it removes them from the database after
/// that. Until the directory has its id, such a write fails and the log file stays in the
/// database. A name in the form of an app id (`new_id`) gets no link, because the link would
/// give the backups to the app with that id.
async fn link_old_name(named: &Path, app: &AppEntry) -> anyhow::Result<()> {
    let name = app.name.as_str();
    if name.len() == 7 && name.as_bytes()[3] == b'-' {
        return Ok(());
    }
    tokio::fs::symlink(app.id.to_string(), named)
        .await
        .with_context(|| format!("cannot link {named:?} to {}", app.id))
}

/// Gives every parked directory its id, also one that an interrupted run left.
async fn settle_parked_dirs(root: &Path) -> anyhow::Result<()> {
    let mut entries = tokio::fs::read_dir(root).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|n| n.strip_prefix(PARKED_PREFIX)) {
            rename_backups(&entry.path(), &root.join(id)).await?;
        }
    }
    Ok(())
}

async fn rename_backups(from: &Path, to: &Path) -> anyhow::Result<()> {
    tokio::fs::rename(from, to)
        .await
        .with_context(|| format!("cannot rename the backups {from:?} to {to:?}"))
}

/// The CA of the agent link. Only a server with an agent port needs it.
async fn agent_pki(config: &PlatformConfig, config_dir: &Path) -> anyhow::Result<Option<AgentPki>> {
    match config.agent_port {
        Some(_) => Ok(Some(AgentPki::load_or_create(config_dir).await?)),
        None => Ok(None),
    }
}

/// The runtime of the Docker Engine at `endpoint`. The platform talks to a local engine over a
/// Unix socket or plain TCP.
pub fn docker_runtime(endpoint: &str) -> anyhow::Result<DockerRuntime> {
    let endpoint = endpoint
        .parse::<Endpoint>()
        .map_err(|err| anyhow!("invalid Docker endpoint {endpoint}: {err}"))?;
    if matches!(endpoint, Endpoint::Tcp { tls: true, .. }) {
        return Err(anyhow!(
            "the Docker endpoint must be a Unix socket or plain TCP"
        ));
    }
    let tls = ClientConfig::builder()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    Ok(DockerRuntime::new(ApiClient::new(
        vec![endpoint],
        Arc::new(tls),
    )))
}

fn find_service_container(
    containers: &[ContainerSummary],
    service: &str,
) -> anyhow::Result<ContainerName> {
    for c in containers {
        let matches_service =
            c.labels.get(COMPOSE_SERVICE_LABEL).map(String::as_str) == Some(service);
        if matches_service || c.name == service {
            return Ok(c.name.parse()?);
        }
    }
    Err(Error::ServiceNotFound {
        service: service.to_string(),
    }
    .into())
}

/// The names of the containers of a running app: those of its Compose project, or the one
/// container of its deployment.
fn container_names(
    app: &AppEntry,
    deployment: ShortId,
    containers: &[ContainerSummary],
) -> anyhow::Result<Vec<ContainerName>> {
    if !app.spec.source.is_compose() {
        return Ok(vec![proxy::container_name(app.id, deployment)?]);
    }
    let names = containers.iter().filter_map(|item| item.name.parse().ok());
    Ok(names.collect())
}

/// Keeps a part of the dashboard that the container runtime answered. A failed part goes into
/// the log with its reason and into `unavailable` by its name only, so the response tells an
/// unread part from an empty one and carries no detail of the failure.
fn dashboard_part<T>(
    app: &AppEntry,
    section: AppDashboardSection,
    part: anyhow::Result<T>,
    unavailable: &mut Vec<AppDashboardSection>,
) -> Option<T> {
    match part {
        Ok(part) => Some(part),
        Err(err) => {
            tracing::warn!(
                app = %app.name,
                ?section,
                err = format!("{err:#}"),
                "a part of the app dashboard could not be read"
            );
            unavailable.push(section);
            None
        }
    }
}

/// The size of the log files of the named containers.
async fn log_size(
    runtime: &dyn ContainerRuntime,
    app: ShortId,
    names: anyhow::Result<Vec<ContainerName>>,
) -> anyhow::Result<u64> {
    let overview = log_overview(runtime, app, &names?).await?;
    Ok(overview.total_size_bytes)
}

/// The state of every service, sorted by its name. The containers are inspected at the same
/// time.
async fn service_statuses(
    runtime: &dyn ContainerRuntime,
    containers: Vec<ContainerSummary>,
) -> Vec<ComposeServiceStatus> {
    let inspections = containers
        .into_iter()
        .map(|container| inspect_service_status(runtime, container));
    let mut services = futures::future::join_all(inspections).await;
    services.sort_by(|a, b| a.service.cmp(&b.service));
    services
}

/// The log files of the containers, read at the same time.
async fn log_overview(
    runtime: &dyn ContainerRuntime,
    app: ShortId,
    names: &[ContainerName],
) -> anyhow::Result<AppLogsOverview> {
    let reads = names.iter().map(|name| runtime.container_log_info(name));
    let mut containers = Vec::new();
    for info in futures::future::join_all(reads).await {
        containers.extend(info?);
    }
    Ok(AppLogsOverview {
        app_id: app.to_string(),
        total_size_bytes: containers.iter().map(|info| info.size_bytes).sum(),
        containers,
    })
}

async fn inspect_service_status(
    runtime: &dyn ContainerRuntime,
    summary: ContainerSummary,
) -> ComposeServiceStatus {
    let service = summary
        .labels
        .get(COMPOSE_SERVICE_LABEL)
        .cloned()
        .unwrap_or_else(|| summary.name.clone());
    let (state, health, exit_code) = match summary.name.parse::<ContainerName>() {
        Ok(name) => match runtime.inspect_container(&name).await {
            Ok(Some(info)) => (
                if info.running {
                    "running".to_string()
                } else {
                    "exited".to_string()
                },
                info.health,
                if !info.running {
                    Some(info.exit_code)
                } else {
                    None
                },
            ),
            _ => (summary.state, None, None),
        },
        _ => (summary.state, None, None),
    };
    ComposeServiceStatus {
        service,
        container: summary.name,
        state,
        health,
        exit_code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    pub(super) use super::test_util::{TempDir, platform_with, request};

    pub(super) async fn platform() -> anyhow::Result<(Arc<Platform>, TempDir)> {
        // These tests read no commands.
        let (command, _) = mpsc::channel(1);
        let (platform, _, dir) = platform_with(&PlatformConfig::default(), command).await?;
        Ok((Arc::new(platform), dir))
    }

    /// Stores an S3 target with the bucket `bucket` of the server at `url`.
    pub(super) async fn set_s3(platform: &Platform, url: &str, prefix: &str) -> anyhow::Result<()> {
        let s3 = r3v3rs3_api::platform::S3Config {
            endpoint: format!("{url}/bucket"),
            region: "us-east-1".into(),
            prefix: prefix.into(),
            access_key: "AKID".into(),
            secret_key: "secret".into(),
        };
        let config = r3v3rs3_api::platform::BackupConfig {
            s3: Some(s3),
            ..Default::default()
        };
        platform.set_backup_config(config).await
    }

    fn env(key: &str, value: Option<&str>, secret: bool) -> EnvEntry {
        EnvEntry {
            key: key.parse().unwrap(),
            value: value.map(str::to_string),
            secret,
        }
    }

    pub(super) fn api_error(err: anyhow::Error) -> Error {
        err.downcast::<Error>().expect("an API error")
    }

    #[tokio::test]
    async fn apps_are_added_renamed_and_deleted() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        let err = platform.add_app(request("shop"), 2).await.unwrap_err();
        assert!(matches!(api_error(err), Error::AppNameExists { .. }));

        let mut missing_target = request("blog");
        missing_target.target = "nowhere".parse()?;
        let err = platform.add_app(missing_target, 2).await.unwrap_err();
        assert!(matches!(api_error(err), Error::IdNotFound { .. }));

        let renamed = platform.update_app(shop.id, request("store"), 5).await?;
        assert_eq!((renamed.created_at, renamed.updated_at), (1, 5));
        assert_eq!(platform.apps().await?, vec![renamed.clone()]);

        platform.delete_app(shop.id).await?;
        let err = platform.app(shop.id).await.unwrap_err();
        assert!(matches!(api_error(err), Error::IdNotFound { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn secret_values_are_sealed_hidden_and_kept() -> anyhow::Result<()> {
        let (platform, dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        let first = vec![
            env("MODE", Some("production"), false),
            env("TOKEN", Some("s3cr3t-value"), true),
        ];
        platform.set_env(shop.id, first).await?;
        assert_eq!(
            platform.env(shop.id).await?,
            vec![
                env("MODE", Some("production"), false),
                env("TOKEN", None, true),
            ]
        );

        // The database holds only sealed values.
        let database = std::fs::read(dir.0.join(DATABASE_FILE))?;
        let needle = b"s3cr3t-value";
        assert!(
            !database
                .windows(needle.len())
                .any(|window| window == needle)
        );

        // An update without the secret value keeps it.
        let update = vec![
            env("MODE", Some("staging"), false),
            env("TOKEN", None, true),
        ];
        platform.set_env(shop.id, update).await?;
        let stored = platform.store.env(shop.id).await?;
        let token = stored.iter().find(|var| var.key == "TOKEN").unwrap();
        assert_eq!(platform.open_value(shop.id, token)?, "s3cr3t-value");

        // A value sealed for one app does not open for another app.
        let blog = platform.add_app(request("blog"), 2).await?;
        assert!(platform.open_value(blog.id, token).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn an_env_update_needs_values_and_unique_keys() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        let cases = [
            vec![env("A", None, false)],
            vec![env("A", None, true)],
            vec![env("A", Some("1"), false), env("A", Some("2"), false)],
            vec![env("A", Some("a\0b"), false)],
        ];
        for entries in cases {
            let err = platform
                .set_env(shop.id, entries.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(api_error(err), Error::InvalidContainerSpec { .. }),
                "{entries:?}"
            );
        }
        // A plain variable cannot turn secret without a new value.
        platform
            .set_env(shop.id, vec![env("A", Some("1"), false)])
            .await?;
        assert!(
            platform
                .set_env(shop.id, vec![env("A", None, true)])
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_platform_stays_off_unless_enabled_and_outside_a_cluster() {
        let dir = std::env::temp_dir();
        let (command, _commands) = mpsc::channel(1);
        let (events, _) = broadcast::channel(1);
        let audit = Arc::new(AuditLog::new(
            Arc::new(crate::audit::SqliteAuditStore::new(
                dir.join("r3v3rs3-unused-audit.db"),
            )),
            String::new(),
        ));
        let mut config = AppConfig::default();
        let handle =
            PlatformHandle::start(&config, &dir, command.clone(), &events, audit.clone(), None)
                .await;
        assert!(matches!(handle.get(), Err(Error::PlatformDisabled)));

        config.platform.enabled = true;
        config.platform.docker = "https://docker.example:2376".into();
        let handle = PlatformHandle::start(&config, &dir, command, &events, audit, None).await;
        assert!(matches!(handle.get(), Err(Error::PlatformFailed)));
    }

    #[tokio::test]
    async fn missing_key_file_is_refused_when_database_already_exists() {
        let dir = std::env::temp_dir().join(format!("r3-missing-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Create the database file without creating the key file
        std::fs::write(dir.join(DATABASE_FILE), b"sqlite-data").unwrap();

        let res = open_keys(&dir).await;
        assert!(res.is_err());
        assert!(!dir.join(KEY_FILE).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn env_groups_crud_and_app_linking() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;

        // Create an env group
        let spec = EnvGroupSpec {
            name: "Shared Config".to_string(),
            description: Some("Common configuration".to_string()),
            variables: vec![
                env("APP_REGION", Some("eu-west-1"), false),
                env("SHARED_SECRET", Some("super-secret-123"), true),
            ],
        };
        let group = platform.create_env_group(spec, 1000).await?;
        assert_eq!(group.name, "Shared Config");
        assert_eq!(group.variables.len(), 2);

        // List groups
        let list = platform.list_env_groups().await?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Shared Config");
        assert_eq!(list[0].variable_count, 2);

        // Fetch group
        let fetched = platform.env_group(group.id).await?;
        assert_eq!(fetched.name, "Shared Config");
        let region = fetched
            .variables
            .iter()
            .find(|v| v.key.as_str() == "APP_REGION")
            .unwrap();
        assert_eq!(region.value.as_deref(), Some("eu-west-1"));
        let secret = fetched
            .variables
            .iter()
            .find(|v| v.key.as_str() == "SHARED_SECRET")
            .unwrap();
        assert_eq!(secret.value, None);
        assert!(secret.secret);

        // Update group keeping secret
        let update_spec = EnvGroupSpec {
            name: "Shared Config Renamed".to_string(),
            description: None,
            variables: vec![
                env("APP_REGION", Some("us-east-1"), false),
                env("SHARED_SECRET", None, true),
                env("EXTRA_FLAG", Some("true"), false),
            ],
        };
        let updated = platform
            .update_env_group(group.id, update_spec, 2000)
            .await?;
        assert_eq!(updated.name, "Shared Config Renamed");
        assert_eq!(updated.variables.len(), 3);

        // Link to app
        let mut app_req = request("my-app");
        app_req.spec.env_groups = vec![group.id];
        let app = platform.add_app(app_req, 3000).await?;
        assert_eq!(app.spec.env_groups, vec![group.id]);

        // Attempting to delete linked group fails
        let del_err = platform.delete_env_group(group.id).await.unwrap_err();
        assert!(matches!(api_error(del_err), Error::InvalidEnvGroup { .. }));

        // Unlink from app
        let mut updated_spec = app.spec.clone();
        updated_spec.env_groups.clear();
        platform
            .update_app(
                app.id,
                AppRequest {
                    name: app.name,
                    target: app.target,
                    spec: updated_spec,
                },
                4000,
            )
            .await?;

        // Now delete succeeds
        let deleted = platform.delete_env_group(group.id).await?;
        assert_eq!(deleted.id, group.id);
        assert!(platform.list_env_groups().await?.is_empty());
        Ok(())
    }

    async fn setup_test_project_and_env(platform: &Platform) -> anyhow::Result<(ShortId, ShortId)> {
        let spec = r3v3rs3_api::platform::ProjectSpec {
            name: "Shop Project".to_string(),
            description: Some("Storefront".to_string()),
            default_environments: vec!["production".to_string(), "staging".to_string()],
        };
        let project = platform.create_project(spec, 1000).await?;
        let prod_env_id = project.environments[0].id;
        platform
            .set_environment_env(
                project.id,
                prod_env_id,
                r3v3rs3_api::platform::EnvironmentEnvSpec {
                    variables: vec![
                        env("API_URL", Some("https://api.shop.com"), false),
                        env("API_SECRET", Some("super-secret-key"), true),
                    ],
                },
            )
            .await?;
        Ok((project.id, prod_env_id))
    }

    #[tokio::test]
    async fn projects_and_environments_crud_and_app_linking() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (project_id, prod_env_id) = setup_test_project_and_env(&platform).await?;

        let list = platform.list_projects().await?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Shop Project");
        assert_eq!(list[0].environments_count, 2);

        let fetched_env = platform.environment(project_id, prod_env_id).await?;
        assert_eq!(fetched_env.variables.len(), 2);
        let secret = fetched_env
            .variables
            .iter()
            .find(|v| v.key.as_str() == "API_SECRET")
            .unwrap();
        assert_eq!(secret.value, None);
        assert!(secret.secret);

        let mut app_req = request("shop-frontend");
        app_req.spec.project_id = Some(project_id);
        app_req.spec.environment_id = Some(prod_env_id);
        let app = platform.add_app(app_req, 2000).await?;
        assert_eq!(app.spec.project_id, Some(project_id));
        assert_eq!(app.spec.environment_id, Some(prod_env_id));

        let proj_details = platform.project(project_id).await?;
        let prod_apps = proj_details
            .environments
            .iter()
            .find(|e| e.id == prod_env_id)
            .unwrap()
            .apps_count;
        assert_eq!(prod_apps, 1);

        let del_err = platform.delete_project(project_id).await.unwrap_err();
        assert!(matches!(api_error(del_err), Error::InvalidProject { .. }));

        platform.delete_app(app.id).await?;

        let deleted = platform.delete_project(project_id).await?;
        assert_eq!(deleted.id, project_id);
        assert!(platform.list_projects().await?.is_empty());
        Ok(())
    }

    #[test]
    fn test_find_service_container() {
        let mut labels = BTreeMap::new();
        labels.insert(COMPOSE_SERVICE_LABEL.to_string(), "web".to_string());
        let containers = vec![
            ContainerSummary {
                id: "c1".to_string(),
                name: "project-web-1".to_string(),
                state: "running".to_string(),
                labels,
            },
            ContainerSummary {
                id: "c2".to_string(),
                name: "redis".to_string(),
                state: "running".to_string(),
                labels: BTreeMap::new(),
            },
        ];
        let found = find_service_container(&containers, "web").unwrap();
        assert_eq!(found.as_str(), "project-web-1");

        let found_by_name = find_service_container(&containers, "redis").unwrap();
        assert_eq!(found_by_name.as_str(), "redis");

        let missing = find_service_container(&containers, "db");
        assert!(missing.is_err());
    }

    #[tokio::test]
    async fn non_compose_app_has_no_services() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let app = platform.add_app(request("my-app"), 1000).await?;
        let services = platform.app_services(app.id).await?;
        assert!(services.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn update_app_ignores_preview_of_mass_assignment() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        assert!(shop.spec.preview_of.is_none());

        let fake_parent = new_id()?;
        let mut malicious_request = request("shop");
        malicious_request.spec.preview_of = Some(PreviewParent {
            parent_id: fake_parent,
            pr_number: 42,
        });

        let updated = platform.update_app(shop.id, malicious_request, 2).await?;
        assert!(updated.spec.preview_of.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn update_app_ignores_replica_of_mass_assignment() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        assert!(shop.spec.replica_of.is_none());

        let fake_primary = new_id()?;
        let mut malicious_request = request("shop");
        malicious_request.spec.replica_of = Some(fake_primary);

        let updated = platform.update_app(shop.id, malicious_request, 2).await?;
        assert!(updated.spec.replica_of.is_none());
        Ok(())
    }

    /// A deployment job reads the target list of its app while it runs. A change of the list
    /// must wait for that job (`409 app_busy`) and must store nothing.
    #[tokio::test]
    async fn a_change_of_the_replica_targets_waits_for_the_job_of_the_app() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let shop = platform.add_app(request("shop"), 1).await?;
        let lock = platform.lock_app(&shop)?;
        let mut listed = request("shop");
        listed.spec.targets = vec![LOCAL_TARGET.parse()?];
        let refused = platform.update_app(shop.id, listed.clone(), 2).await;
        assert!(matches!(
            api_error(refused.unwrap_err()),
            Error::AppBusy { .. }
        ));
        assert!(platform.app(shop.id).await?.spec.targets.is_empty());

        drop(lock);
        let updated = platform.update_app(shop.id, listed.clone(), 3).await?;
        assert_eq!(updated.spec.targets, listed.spec.targets);
        Ok(())
    }

    #[tokio::test]
    async fn update_app_target_requires_app_lock_when_busy() -> anyhow::Result<()> {
        let (command, _) = mpsc::channel(1);
        let config = PlatformConfig {
            agent_port: Some(0),
            ..Default::default()
        };
        let (platform, _, _dir) = platform_with(&config, command).await?;
        let platform = Arc::new(platform);
        let edge = platform
            .add_target(
                r3v3rs3_api::platform::TargetRequest {
                    name: "edge".parse().unwrap(),
                    region: None,
                },
                1,
            )
            .await?
            .target;
        let shop = platform.add_app(request("shop"), 1).await?;
        let lock = platform.lock_app(&shop)?;

        let mut moved = request("shop");
        moved.target = edge.id;
        let err = platform
            .update_app(shop.id, moved.clone(), 2)
            .await
            .unwrap_err();
        assert!(matches!(api_error(err), Error::AppBusy { .. }));

        drop(lock);
        let updated = platform.update_app(shop.id, moved, 3).await?;
        assert_eq!(updated.target, edge.id);
        Ok(())
    }

    #[tokio::test]
    async fn add_app_enforces_maximum_replicas_limit() -> anyhow::Result<()> {
        let catalog: r3v3rs3_api::platform::EnginesCatalog =
            serde_json::from_str(include_str!("../../../r3v3rs3/data/engines.json")).unwrap();
        r3v3rs3_api::platform::install_engines(catalog);

        let (platform, _dir) = platform().await?;
        let mut db_req = request("primary-db");
        db_req.spec.database = Some("postgres".to_string());
        db_req.spec.host_port = Some(15432);
        let primary = platform.add_app(db_req, 1).await?;

        for i in 0..MAX_REPLICAS_PER_PRIMARY {
            let mut rep_req = request(&format!("rep-{i}"));
            rep_req.spec.replica_of = Some(primary.id);
            platform.add_app(rep_req, 10 + i as u64).await?;
        }

        let mut excess = request("excess-rep");
        excess.spec.replica_of = Some(primary.id);
        let res = platform.add_app(excess, 99).await;
        assert!(res.is_err());
        assert!(
            res.unwrap_err()
                .to_string()
                .contains("maximum number of read replicas")
        );
        Ok(())
    }

    #[tokio::test]
    async fn foreign_environment_is_rejected() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (proj_a, _) = setup_test_project_and_env(&platform).await?;

        let spec_b = r3v3rs3_api::platform::ProjectSpec {
            name: "Project B".to_string(),
            description: None,
            default_environments: vec!["production".to_string()],
        };
        let project_b = platform.create_project(spec_b, 1000).await?;
        let env_b = project_b.environments[0].id;

        let mut app_req = request("app-a");
        app_req.spec.project_id = Some(proj_a);
        app_req.spec.environment_id = Some(env_b);
        let err = platform.add_app(app_req, 1000).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("environment does not belong to the app's project")
        );
        Ok(())
    }

    #[tokio::test]
    async fn cross_project_database_is_rejected() -> anyhow::Result<()> {
        let catalog: r3v3rs3_api::platform::EnginesCatalog =
            serde_json::from_str(include_str!("../../../r3v3rs3/data/engines.json")).unwrap();
        r3v3rs3_api::platform::install_engines(catalog);

        let (platform, _dir) = platform().await?;
        let (proj_a, env_a) = setup_test_project_and_env(&platform).await?;

        let spec_b = r3v3rs3_api::platform::ProjectSpec {
            name: "Project B".to_string(),
            description: None,
            default_environments: vec!["production".to_string()],
        };
        let project_b = platform.create_project(spec_b, 1000).await?;

        let mut db_req = request("db-a");
        db_req.spec.database = Some("postgres".to_string());
        db_req.spec.host_port = Some(15432);
        db_req.spec.project_id = Some(proj_a);
        db_req.spec.environment_id = Some(env_a);
        let db_a = platform.add_app(db_req, 1000).await?;

        let mut app_b_req = request("app-b");
        app_b_req.spec.project_id = Some(project_b.id);
        app_b_req.spec.environment_id = Some(project_b.environments[0].id);
        app_b_req.spec.uses_database = Some(db_a.id);
        let err = platform.add_app(app_b_req, 1000).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("referenced database belongs to a different project")
        );
        Ok(())
    }

    #[tokio::test]
    async fn environment_scoped_to_wrong_project_is_rejected() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (proj_a, env_a) = setup_test_project_and_env(&platform).await?;

        let spec_b = r3v3rs3_api::platform::ProjectSpec {
            name: "Project B".to_string(),
            description: None,
            default_environments: vec!["production".to_string()],
        };
        let project_b = platform.create_project(spec_b, 1000).await?;
        let env_b = project_b.environments[0].id;

        // Accessing env_b under proj_a must return error
        assert!(platform.environment(proj_a, env_b).await.is_err());
        assert!(platform.environment(project_b.id, env_a).await.is_err());

        // Updating env_b under proj_a must return error
        let update_spec = r3v3rs3_api::platform::EnvironmentSpec {
            name: "renamed".to_string(),
            description: None,
        };
        assert!(
            platform
                .update_environment(proj_a, env_b, update_spec, 2000)
                .await
                .is_err()
        );

        // Deleting env_b under proj_a must return error
        assert!(platform.delete_environment(proj_a, env_b).await.is_err());

        // Updating env vars of env_b under proj_a must return error
        let env_spec = r3v3rs3_api::platform::EnvironmentEnvSpec { variables: vec![] };
        assert!(
            platform
                .set_environment_env(proj_a, env_b, env_spec)
                .await
                .is_err()
        );

        Ok(())
    }

    #[tokio::test]
    async fn platform_shutdown_cancels_jobs_and_drains() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        assert_eq!(platform.active_job_count(), 0);
        let guard = platform.track_job();
        assert_eq!(platform.active_job_count(), 1);

        let job_id: ShortId = "job-1".parse().unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        platform.register_cancellation(job_id, token.clone());
        assert!(!token.is_cancelled());

        // Spawn a background task to release the job after 50ms
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(guard);
        });

        platform.shutdown(Duration::from_millis(500)).await;
        assert!(token.is_cancelled());
        assert!(platform.shutdown_token().is_cancelled());
        assert_eq!(platform.active_job_count(), 0);
        Ok(())
    }

    /// A PostgreSQL database named `name` with one file in its archive, and its request.
    async fn database_with_archive(
        platform: &Arc<Platform>,
        name: &str,
    ) -> anyhow::Result<(AppEntry, AppRequest)> {
        let catalog: r3v3rs3_api::platform::EnginesCatalog =
            serde_json::from_str(include_str!("../../../r3v3rs3/data/engines.json"))?;
        r3v3rs3_api::platform::install_engines(catalog);
        let mut req = request(name);
        req.spec.database = Some("postgres".into());
        let app = platform.add_app(req.clone(), 1).await?;
        let wal = platform.wal_dir(app.id).await?;
        tokio::fs::create_dir_all(&wal).await?;
        tokio::fs::write(wal.join("a.json"), b"{}").await?;
        Ok((app, req))
    }

    /// A new database with the name of a deleted one starts with an empty archive: a recovery
    /// must never replay the log files of another database. The backups of the deleted
    /// database stay on the disk.
    #[tokio::test]
    async fn a_deleted_database_leaves_its_archive_to_no_new_database() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (old, req) = database_with_archive(&platform, "orders").await?;
        platform.delete_app(old.id).await?;

        let new = platform.add_app(req, 2).await?;
        let dir = platform.backup_dir(new.id).await?;
        assert!(
            !tokio::fs::try_exists(&dir).await?,
            "{dir:?} still holds the old archive"
        );
        let kept = std::fs::read_dir(&platform.backup_dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect::<Vec<_>>();
        assert!(
            kept.iter()
                .any(|name| name.starts_with(&format!("{}.deleted-", old.id))),
            "{kept:?}"
        );
        Ok(())
    }

    /// A rename must keep the backups of a database, and a new database that takes the free name
    /// must not get them.
    #[tokio::test]
    async fn a_renamed_database_keeps_its_archive() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let (old, req) = database_with_archive(&platform, "orders").await?;
        let mut renamed = req.clone();
        renamed.name = "sales".parse()?;
        platform.update_app(old.id, renamed, 2).await?;
        let new = platform.add_app(req, 3).await?;

        let kept = platform.wal_dir(old.id).await?.join("a.json");
        assert!(tokio::fs::try_exists(&kept).await?, "{kept:?} is gone");
        let other = platform.wal_dir(new.id).await?.join("a.json");
        assert!(!tokio::fs::try_exists(&other).await?, "{other:?} leaked");
        Ok(())
    }

    /// The volume backups of a deleted app without a database are set aside too, and their files
    /// stay on the disk.
    #[tokio::test]
    async fn a_deleted_app_sets_its_volume_backups_aside() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let app = platform.add_app(request("shop"), 1).await?;
        let volumes = platform.backup_dir.join("volumes");
        write_backup(&volumes.join(app.id.to_string()), "a.tar.gz").await?;

        platform.delete_app(app.id).await?;

        let names = dir_names(&volumes)?;
        let prefix = format!("{}.deleted-", app.id);
        assert!(
            names.len() == 1 && names[0].starts_with(&prefix),
            "{names:?}"
        );
        assert!(tokio::fs::try_exists(volumes.join(&names[0]).join("a.tar.gz")).await?);
        Ok(())
    }

    /// The backups of an older release, which named the directories after the apps, stay with
    /// their apps, also when the names of two apps are the ids of each other.
    #[tokio::test]
    async fn an_update_keeps_the_backups_of_every_app() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let first = platform.add_app(request("shop"), 1).await?;
        let second = platform.add_app(request(&first.id.to_string()), 2).await?;
        let renamed = request(&second.id.to_string());
        let first = platform.update_app(first.id, renamed, 3).await?;
        write_old_backups(&platform, &first, "first").await?;
        write_old_backups(&platform, &second, "second").await?;

        platform.migrate_backup_dirs_to_id().await?;

        assert_new_backups(&platform, &first, "first")?;
        assert_new_backups(&platform, &second, "second")
    }

    fn assert_new_backups(platform: &Platform, app: &AppEntry, file: &str) -> anyhow::Result<()> {
        for base in backup_roots(platform) {
            assert_eq!(dir_names(&base.join(app.id.to_string()))?, [file]);
        }
        Ok(())
    }

    /// A server without backups must start too, and its first backup must not be taken for the
    /// layout of an older release at the next start.
    #[tokio::test]
    async fn a_server_without_backups_needs_no_move() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        platform.migrate_backup_dirs_to_id().await?;
        assert_eq!(dir_names(&platform.backup_dir)?, [BACKUP_LAYOUT_MARKER]);
        Ok(())
    }

    /// In an upgrade without downtime the previous process still stores log files under the name
    /// of the database and then removes them from the database, so they must reach the archive.
    /// The same holds when the start after a crash repeats the move.
    #[tokio::test]
    async fn a_late_file_of_the_previous_process_reaches_the_archive() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let app = platform.add_app(request("shop"), 1).await?;
        write_old_backups(&platform, &app, "old").await?;
        platform.migrate_backup_dirs_to_id().await?;
        tokio::fs::remove_file(platform.backup_dir.join(BACKUP_LAYOUT_MARKER)).await?;
        platform.migrate_backup_dirs_to_id().await?;

        write_backup(&platform.backup_dir.join("shop/wal"), "late").await?;

        assert_eq!(dir_names(&platform.wal_dir(app.id).await?)?, ["late"]);
        Ok(())
    }

    fn backup_roots(platform: &Platform) -> [PathBuf; 2] {
        [
            platform.backup_dir.clone(),
            platform.backup_dir.join("volumes"),
        ]
    }

    /// The backups of `app` in the layout of an older release.
    async fn write_old_backups(
        platform: &Platform,
        app: &AppEntry,
        file: &str,
    ) -> anyhow::Result<()> {
        for base in backup_roots(platform) {
            write_backup(&base.join(app.name.as_str()), file).await?;
        }
        Ok(())
    }

    /// A move that stopped halfway ends at the next start.
    #[tokio::test]
    async fn an_interrupted_move_of_the_backups_is_finished() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        let app = platform.add_app(request("shop"), 1).await?;
        let parked = platform.backup_dir.join(format!(".migrating-{}", app.id));
        write_backup(&parked, "a.dump.gz").await?;

        platform.migrate_backup_dirs_to_id().await?;

        assert_eq!(
            dir_names(&platform.backup_dir(app.id).await?)?,
            ["a.dump.gz"]
        );
        Ok(())
    }

    /// The move runs once: a later app must not get a directory that only carries its name.
    #[tokio::test]
    async fn a_later_app_does_not_take_an_old_directory_with_its_name() -> anyhow::Result<()> {
        let (platform, _dir) = platform().await?;
        write_backup(&platform.backup_dir.join("shop"), "foreign").await?;
        platform.migrate_backup_dirs_to_id().await?;
        let app = platform.add_app(request("shop"), 1).await?;

        platform.migrate_backup_dirs_to_id().await?;

        let dir = platform.backup_dir(app.id).await?;
        assert!(!tokio::fs::try_exists(&dir).await?, "{dir:?} was taken");
        Ok(())
    }

    async fn write_backup(dir: &Path, file: &str) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(dir).await?;
        Ok(tokio::fs::write(dir.join(file), b"x").await?)
    }

    fn dir_names(dir: &Path) -> anyhow::Result<Vec<String>> {
        std::fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().to_string()))
            .collect()
    }
}
