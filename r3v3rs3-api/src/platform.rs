//! The apps, the targets and the deployments of the deployment platform.

pub use crate::compose_graph::{
    ComposeEdge, ComposeEdgeKind, ComposeNetworkDetails, ComposeNode, ComposeNodeKind,
    ComposeServiceDetails, ComposeTopology, ComposeTopologySummary, ComposeVolumeDetails,
    parse_compose_topology,
};
use crate::container::{
    AppName, AppResourceDiagnostics, ContainerHealth, EnvKey, ImageRef, ResourceLimits,
    RestartPolicy, ServiceName, VolumeMount,
};
use crate::error::Error;
use crate::git::{GitRef, RelPath, RepoUrl};
use crate::id::ShortId;
use crate::subject_name::SubjectName;
use crate::upstream::{LoadBalancing, StickyCookie};
use serde_default::DefaultFromSerde;
use serde_derive::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use utoipa::{IntoParams, ToSchema};

/// The id of the target that runs the containers on the server of r3v3rs3 itself.
pub const LOCAL_TARGET: &str = "local";

/// One engine of the database catalog: the image tags that the panel offers and the values
/// that the connection information shows. The catalog lives in the `engines.json` of the
/// `r3v3rs3-apps` repository; the server installs it here at the start and refreshes it daily.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EngineInfo {
    /// The key of the engine, for example `postgres`. An app names its engine with it.
    pub engine: String,
    /// The name of the engine in the panel.
    pub label: String,
    /// The image tags that the panel offers, pinned to a major version.
    pub versions: Vec<String>,
    /// The port that the container listens on.
    pub container_port: u16,
    /// The environment variable that holds the generated password. Empty for an engine that
    /// takes no password, such as Redis.
    pub password_env: String,
    /// The user that the connection information names.
    pub user: String,
    /// The database that the connection information names.
    pub default_db: String,
    /// The scheme of the connection string, for example `postgres`.
    pub url_scheme: String,
    /// The prefix of the environment variables of a connected app, for example `POSTGRES`.
    pub env_prefix: String,
    /// Whether the connection string ends in the database name.
    pub url_database: bool,
    /// The directory inside the container that the data volume mounts.
    pub data_path: String,
    /// The data directory of the image tags that keep their data elsewhere, keyed by the tag.
    /// For example `postgres:18` keeps it in `/var/lib/postgresql`, while `postgres:17`
    /// declares `/var/lib/postgresql/data` as its own volume. A tag without an entry uses
    /// `data_path`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub version_data_paths: BTreeMap<String, String>,
}

/// The catalog name of an official Docker Hub image: `postgres:18-alpine` for the same image
/// under `docker.io/library/`, `library/` or the Docker Hub mirror `mirror.gcr.io/library/`.
/// Any other name stays as it is.
fn official_image_name(image: &str) -> &str {
    ["docker.io/library/", "mirror.gcr.io/library/", "library/"]
        .iter()
        .find_map(|prefix| image.strip_prefix(prefix))
        .unwrap_or(image)
}

impl EngineInfo {
    /// The directory that the data volume mounts for one image tag of the engine.
    pub fn data_path_for(&self, image: &str) -> &str {
        self.version_data_paths
            .get(official_image_name(image))
            .map_or(self.data_path.as_str(), String::as_str)
    }

    /// This entry with `data_path` set to the data directory of one image tag, so that the
    /// backup and restore code of an existing database reads the directory it mounts.
    pub fn for_image(mut self, image: &str) -> Self {
        self.data_path = self.data_path_for(image).to_string();
        self
    }

    /// The newest version of the catalog that comes after `image`. `None` when `image` is the
    /// newest version, or when the catalog does not offer it.
    pub fn newer_version(&self, image: &str) -> Option<&str> {
        let index = self.versions.iter().position(|version| version == image)?;
        self.versions[index + 1..].last().map(String::as_str)
    }
}

/// The document of the `engines.json` catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnginesCatalog {
    pub version: u32,
    pub updated_at: i64,
    pub engines: Vec<EngineInfo>,
}

/// The installed engine catalog and the time of the document that it came from.
#[derive(Debug, Default)]
struct InstalledEngines {
    updated_at: i64,
    engines: Vec<EngineInfo>,
}

static ENGINES: std::sync::RwLock<InstalledEngines> = std::sync::RwLock::new(InstalledEngines {
    updated_at: 0,
    engines: Vec::new(),
});

/// Installs a catalog when it is newer than the installed one, and reports whether it was
/// installed. An engine without a key, or two engines with the same key, reject the catalog.
pub fn install_engines(catalog: EnginesCatalog) -> bool {
    let mut keys = HashSet::new();
    let valid = !catalog.engines.is_empty()
        && catalog.engines.iter().all(|info| {
            !info.engine.is_empty()
                && info
                    .engine
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                && keys.insert(info.engine.clone())
        });
    if !valid {
        return false;
    }
    let mut installed = write_engines();
    if catalog.updated_at < installed.updated_at {
        return false;
    }
    installed.updated_at = catalog.updated_at;
    installed.engines = catalog.engines;
    true
}

/// The installed engine catalog.
pub fn engines() -> Vec<EngineInfo> {
    read_engines().engines.clone()
}

/// The `updated_at` of the installed catalog, `0` when no catalog is installed.
pub fn engines_updated_at() -> i64 {
    read_engines().updated_at
}

/// The catalog entry of one engine key.
pub fn engine_info(key: &str) -> Option<EngineInfo> {
    read_engines()
        .engines
        .iter()
        .find(|info| info.engine == key)
        .cloned()
}

/// The catalog entry of the engine of a database app, with the data directory of the image
/// that the app runs. `None` for an app that is not a managed database or whose engine left
/// the catalog.
pub fn app_engine_info(spec: &AppSpec) -> Option<EngineInfo> {
    let info = engine_info(spec.database.as_deref()?)?;
    Some(match &spec.source {
        AppSource::Image { image } => info.for_image(image.as_str()),
        _ => info,
    })
}

fn read_engines() -> std::sync::RwLockReadGuard<'static, InstalledEngines> {
    ENGINES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_engines() -> std::sync::RwLockWriteGuard<'static, InstalledEngines> {
    ENGINES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The backup settings of the managed databases, stored in the platform database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
#[serde(default)]
pub struct BackupConfig {
    /// The time of day that the scheduler takes the backups at, as `HH:MM`. Empty turns the
    /// scheduler off.
    pub schedule: String,
    /// The backups of one database that survive; the oldest go first.
    pub keep: u32,
    /// The S3 bucket that receives a copy of every backup.
    pub s3: Option<S3Config>,
    /// The SFTP server target that receives a copy of every backup.
    pub sftp: Option<SftpConfig>,
    /// The rsync remote destination that receives a copy of every backup.
    pub rsync: Option<RsyncConfig>,
    /// Whether periodic restore testing (decompression and integrity validation) is performed.
    pub restore_test_enabled: bool,
    /// Optional dead man's snitch / heartbeat URL pinged on successful automated backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_url: Option<String>,
}

impl BackupConfig {
    /// The settings as the API shows them: no secret key, no password, and the heartbeat URL
    /// as its scheme, host and port only, because the path or the query of such a URL is the
    /// token of the monitor.
    pub fn without_secrets(mut self) -> Self {
        if let Some(s3) = self.s3.as_mut() {
            s3.secret_key.clear();
        }
        if let Some(sftp) = self.sftp.as_mut() {
            sftp.password.clear();
            sftp.key.clear();
        }
        if let Some(rsync) = self.rsync.as_mut() {
            rsync.password.clear();
        }
        self.heartbeat_url = self.heartbeat_url.as_deref().map(shown_heartbeat);
        self
    }

    /// Puts the stored heartbeat URL back when the request holds the form that
    /// [`BackupConfig::without_secrets`] shows for it, so a client can save what it read.
    pub fn keep_shown_heartbeat(&mut self, stored: &Self) {
        if let (Some(sent), Some(old)) = (&self.heartbeat_url, &stored.heartbeat_url)
            && *sent == shown_heartbeat(old)
        {
            self.heartbeat_url = Some(old.clone());
        }
    }

    /// Whether the heartbeat URL still holds the mark of a hidden value, so it is not a URL
    /// that the scheduler can call.
    pub fn heartbeat_is_hidden(&self) -> bool {
        let url = self.heartbeat_url.as_deref();
        url.is_some_and(|url| url.contains(crate::url_secrets::REDACTED))
    }
}

/// The heartbeat URL without its userinfo, path, query and fragment.
fn shown_heartbeat(url: &str) -> String {
    let hidden = crate::url_secrets::REDACTED;
    match url::Url::parse(url.trim()).map(|url| url.origin()) {
        Ok(origin) if origin.is_tuple() => format!("{}/{hidden}", origin.ascii_serialization()),
        _ => hidden.to_string(),
    }
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            schedule: String::new(),
            keep: 7,
            s3: None,
            sftp: None,
            rsync: None,
            restore_test_enabled: true,
            heartbeat_url: None,
        }
    }
}

/// An S3 compatible bucket that the backups upload to.
#[derive(
    Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct S3Config {
    /// The base URL of the bucket, for example `https://s3.example.com/bucket`.
    pub endpoint: String,
    pub region: String,
    /// The key prefix of the uploaded backups, for example `databases`.
    pub prefix: String,
    pub access_key: String,
    /// Written only: the API answers an empty value, and an empty value in a request keeps the
    /// stored one.
    #[serde(default)]
    pub secret_key: String,
}

/// An SFTP server target that the backups upload to.
#[derive(
    Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct SftpConfig {
    /// Hostname or IP address of the SFTP server.
    pub host: String,
    /// Port of the SFTP server (default 22).
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// Username for authentication.
    pub user: String,
    /// Remote directory path where backups will be stored.
    pub path: String,
    /// Required: the public SSH host key of the server, as `ssh-keyscan` prints it (for example
    /// `ssh-ed25519 AAAA...`). No backup is sent to a server with another key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_key: String,
    /// Written only: password for authentication (stored sealed).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// Written only: SSH private key for authentication (stored sealed).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
}

fn default_ssh_port() -> u16 {
    22
}

/// An rsync remote destination that the backups sync to.
#[derive(
    Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct RsyncConfig {
    /// Destination path (e.g. `user@host:/path` or `rsync://host/module`).
    pub destination: String,
    /// Custom SSH or rsync options (e.g. `-e 'ssh -p 2222'`).
    #[serde(default)]
    pub ssh_options: String,
    /// Required for a destination over SSH: the public host key of the server, as `ssh-keyscan`
    /// prints it. No backup is sent to a server with another key.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_key: String,
    /// Written only: password for authentication (stored sealed).
    #[serde(default)]
    pub password: String,
}

/// Detailed simulation drill report of a database backup restore and schema validation.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupDrillDetails {
    /// Strategy / simulation engine executed (e.g. "postgres_schema_drill", "sqlite_file_drill", "redis_rdb_drill").
    pub drill_mode: String,
    /// Number of tables / collections identified in the dump.
    pub table_count: u32,
    /// Representative sample of table / collection names found in the dump (up to 15).
    pub tables_sample: Vec<String>,
    /// Whether data payload statements (INSERT, COPY, keys) were identified.
    pub has_data: bool,
    /// Whether the dump completed cleanly with proper footer or EOF signature.
    pub integrity_check_passed: bool,
    /// Total schema and data objects counted during drill.
    pub schema_objects_count: u32,
    /// Execution duration of the drill simulation in milliseconds.
    pub drill_duration_ms: u64,
    /// Diagnostic summary or status message.
    pub summary: String,
}

/// Report of a backup dump decompression and integrity verification test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupVerifyReport {
    pub backup_id: String,
    pub verified: bool,
    pub uncompressed_size: u64,
    pub format_detected: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drill: Option<BackupDrillDetails>,
}

/// Report of platform.key rotation and secret re-encryption across SQLite tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct KeyRotationReport {
    pub new_key_id: String,
    pub resealed_app_env: u32,
    pub resealed_git_connections: u32,
    pub resealed_github_apps: u32,
    pub resealed_settings: u32,
    pub resealed_app_secrets: u32,
    #[serde(default)]
    pub resealed_registries: u32,
    #[serde(default)]
    pub resealed_env_groups: u32,
    #[serde(default)]
    pub resealed_webhooks: u32,
    #[serde(default)]
    pub resealed_dns_credentials: u32,
    #[serde(default)]
    pub resealed_acme_configs: u32,
    /// The secrets of the server settings: the token of the notification webhook, the MaxMind
    /// license key and the etcd password.
    #[serde(default)]
    pub resealed_config_secrets: u32,
    /// The deployments whose copy of the environment was sealed again. A rollback, a redeploy
    /// and an approval read this copy.
    #[serde(default)]
    pub resealed_deployment_env: u32,
    /// The accounts whose TOTP seed was sealed again.
    #[serde(default)]
    pub resealed_account_totp: u32,
    /// The proxies, access lists and app proxy settings whose OIDC client secrets were sealed
    /// again.
    #[serde(default)]
    pub resealed_oidc_secrets: u32,
}

/// A container registry credential entry for private image pulls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RegistryEntry {
    pub id: ShortId,
    pub server: String,
    pub username: String,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Request to create or update container registry credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RegistryRequest {
    pub server: String,
    pub username: String,
    /// Written only: password or access token for authentication (stored sealed).
    #[serde(default)]
    pub password: Option<String>,
}

/// Auth credentials passed to the container runtime for image pulls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RegistryAuth {
    pub username: String,
    pub password: String,
    pub serveraddress: String,
}

/// One recorded sample of the metrics of an app. The network and the request counters are the
/// deltas against the previous sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppMetricsPoint {
    pub ts: i64,
    pub running: bool,
    /// The container health, empty when the image declares no health check.
    pub health: String,
    /// The CPU use as a percent of one core.
    pub cpu: f64,
    pub memory: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub requests: u64,
}

/// The query of the metrics of one app.
#[derive(Debug, Deserialize, IntoParams)]
pub struct MetricsQuery {
    /// How far back the history goes, from 1 to 24 hours. The default is 6.
    pub hours: Option<u32>,
}

/// One stored backup of a managed database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupEntry {
    pub id: String,
    pub app: ShortId,
    /// The name of the database app.
    pub name: String,
    /// The key of the engine in the catalog.
    pub engine: String,
    /// The compressed size in bytes.
    pub size: u64,
    /// The SHA-256 of the compressed file.
    pub sha256: String,
    pub created_at: i64,
    /// Unix timestamp in milliseconds when the backup was verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<i64>,
    /// Verification result message or status ("valid", "error: ...").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_status: Option<String>,
    /// Simulation drill details and schema integrity report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drill: Option<BackupDrillDetails>,
}

/// Global summary and statistics of all backups in the platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackupsOverview {
    pub total_backups: usize,
    pub total_bytes: u64,
    pub total_databases: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_backup_at: Option<i64>,
    pub schedule: String,
    pub s3_enabled: bool,
    pub retention_count: u32,
    pub restore_test_enabled: bool,
    pub heartbeat_configured: bool,
}

/// Request to run a manual backup for a specified database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunBackupRequest {
    pub database_id: ShortId,
}

/// One stored backup or snapshot of an application volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct VolumeBackupEntry {
    pub id: String,
    pub app: ShortId,
    pub volume: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub created_at: i64,
}

/// One stored disaster recovery backup of the entire platform configuration and database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DisasterRecoveryBackupEntry {
    pub id: String,
    pub created_at: i64,
    pub size: u64,
    pub sha256: String,
    pub encrypted: bool,
    pub s3_replicated: bool,
    pub files_count: usize,
}

/// One copy of a disaster recovery backup in the S3 bucket. The server that made it can be lost,
/// so the entry holds only what the bucket tells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct S3DisasterRecoveryBackup {
    pub id: String,
    /// Size in bytes.
    pub size: u64,
    /// The time of the upload as the bucket names it (RFC 3339).
    pub last_modified: String,
}

/// Request to create a new disaster recovery backup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateDisasterRecoveryRequest {
    /// Passphrase to encrypt the backup bundle with AES-256-GCM.
    #[serde(default)]
    pub passphrase: Option<String>,
    /// Whether to replicate the backup to configured S3 storage.
    #[serde(default = "default_true")]
    pub upload_s3: bool,
    /// Whether to add the local database and volume backups of the server. The bundle grows by
    /// their size.
    #[serde(default)]
    pub include_backups: bool,
}

/// Request to restore platform state from a disaster recovery backup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RestoreDisasterRecoveryRequest {
    /// Passphrase used to decrypt the backup bundle.
    #[serde(default)]
    pub passphrase: Option<String>,
}

/// One archived Write-Ahead Logging (WAL) or binary log segment of a database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WalSegment {
    pub id: String,
    pub app: ShortId,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub start_time: u64,
    pub end_time: u64,
    pub created_at: u64,
    /// Whether the file is one that the engine wrote into its own archive. Older segments were
    /// dumps of the database and cannot be replayed as a log.
    #[serde(default)]
    pub native: bool,
}

/// Point-in-time recovery range and statistics for a database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PitrRange {
    /// Earliest timestamp (unix ms) to which the database can be recovered.
    pub earliest: Option<u64>,
    /// Latest timestamp (unix ms) to which the database can be recovered.
    pub latest: Option<u64>,
    /// Number of base backups available in the recovery window.
    pub base_backups_count: usize,
    /// Number of archived WAL / binary log segments.
    pub wal_segments_count: usize,
    /// Whether point-in-time recovery is available.
    pub active: bool,
    /// Whether the running container writes its log into the archive. A database that ran
    /// before continuous archiving starts it on its next deployment.
    #[serde(default)]
    pub archiving: bool,
}

/// Request to restore a database to a specific point in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PitrRestoreRequest {
    /// Target unix millisecond timestamp to recover to.
    pub target_time: u64,
    /// Optional name if restoring as a new branched database (PITR Clone).
    /// If None, restores in-place into the existing database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "main-postgres-pitr")]
    pub new_name: Option<AppName>,
    /// Optional host port if restoring as a new database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
}

/// Result of a point-in-time recovery operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PitrRestoreResponse {
    pub app: AppEntry,
    pub target_time: u64,
    pub base_backup_id: String,
    pub wal_segments_replayed: usize,
    pub branched: bool,
}

/// One remote S3 backup snapshot of a database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct S3BackupSnapshot {
    /// S3 object key, e.g. "databases/bcd-fgh/shop/1a2b.dump.gz" with the id of the database, or
    /// "databases/shop/1a2b.dump.gz" from an older release.
    pub key: String,
    /// The present name of the database with the id in the key, else the name in the key.
    pub database_name: String,
    /// Backup file ID, e.g. "1a2b".
    pub backup_id: String,
    /// Size in bytes.
    pub size: u64,
    /// Last modified timestamp string.
    pub last_modified: String,
}

/// Request to restore a database from an S3 remote backup snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RestoreFromS3Request {
    /// The full S3 object key to restore from, as the S3 backup list shows it.
    pub key: String,
    /// Optional target database ID (to restore into an existing database).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_db_id: Option<ShortId>,
    /// Optional new database name (if restoring as a new database for disaster recovery).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "shop-restored")]
    pub new_database_name: Option<AppName>,
    /// Optional engine type if restoring as a new database (e.g. "postgres", "mysql", "redis", "mariadb", "mongo").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Optional image version/tag if restoring as a new database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Optional host port if restoring as a new database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_port: Option<u16>,
}

/// Response of an S3 restore.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RestoreFromS3Response {
    /// The restore into an existing database is done, or the deployment that restores a new
    /// database started. A failed restore of a new database fails its deployment.
    pub success: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<ShortId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
}

/// Query filter for listing S3 backup snapshots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct S3SnapshotsQuery {
    /// Optional database name filter. The name of a present database lists only the backups with
    /// its id; another name lists the backups that carry it in their key.
    pub database: Option<String>,
}

/// Query parameter for downloading an S3 backup snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct S3DownloadQuery {
    /// The full S3 object key to download, as the S3 backup list shows it.
    pub key: String,
}

/// The longest health check path.
const MAX_HEALTH_PATH_LENGTH: usize = 1024;

/// The `[platform]` section of the settings. An update through the admin API replaces it.
#[derive(Debug, DefaultFromSerde, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlatformConfig {
    /// Whether the server deploys apps. A cluster does not run the platform.
    #[serde(default)]
    pub enabled: bool,

    /// The Docker Engine API of the local target.
    #[serde(default = "default_docker_endpoint")]
    #[schema(example = "unix:///var/run/docker.sock")]
    pub docker: String,

    /// The names or the ids of the ports that serve the apps, for example the HTTP port and the
    /// HTTPS port.
    #[serde(default)]
    #[schema(example = json!(["http", "https"]))]
    pub proxy_ports: Vec<String>,

    /// The ACME entry that orders the certificates of the app domains. Without it the apps get
    /// no certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub acme: Option<ShortId>,

    /// The TCP port that the agents connect to. Without it the server accepts no agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = 9443)]
    pub agent_port: Option<u16>,

    /// The host name or the address that an agent dials, as the enrollment command shows it.
    /// Without it the WebUI shows the host name of its own page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "master.example.com")]
    pub agent_host: Option<String>,
}

fn default_docker_endpoint() -> String {
    "unix:///var/run/docker.sock".to_string()
}

/// Disk hygiene prune rules and scheduling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PrunePolicy {
    /// Whether the automatic prune scheduler is enabled.
    #[serde(default)]
    pub enabled: bool,

    /// Interval in hours or days between automatic prune runs, e.g. "24h" or "7days".
    #[serde(default = "default_prune_interval")]
    pub interval: String,

    /// Optional disk usage percentage threshold (10-99%) that triggers an immediate reactive emergency prune.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_pressure_threshold: Option<u8>,

    /// Whether to prune unused/dangling images.
    #[serde(default = "default_true")]
    pub prune_images: bool,

    /// Whether to prune unused Docker volumes.
    #[serde(default)]
    pub prune_volumes: bool,

    /// Whether to prune BuildKit build cache.
    #[serde(default = "default_true")]
    pub prune_build_cache: bool,

    /// Whether to prune stopped containers.
    #[serde(default = "default_true")]
    pub prune_containers: bool,

    /// Whether to vacuum/truncate container log files during prune.
    #[serde(default = "default_true")]
    pub prune_logs: bool,

    /// Optional threshold in MB for vacuuming container logs (e.g. 50 MB). Logs below this are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_vacuum_threshold_mb: Option<u64>,

    /// Default Docker max-size log rotation limit applied to containers (e.g. "50m").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_log_max_size: Option<String>,

    /// Default Docker max-file log rotation count applied to containers (e.g. "3").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_log_max_file: Option<String>,

    /// Amount of BuildKit build cache storage to retain in MB (e.g. 2048 MB). Older cache is pruned first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_cache_keep_storage_mb: Option<u64>,

    /// Number of newest deployment build images kept per application for rollback protection (default: 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_builds_count: Option<u32>,

    /// Whether to prune only dangling images/layers or all unused images during prune.
    #[serde(default = "default_true")]
    pub dangling_layers_only: bool,

    /// The timestamp of the last prune run in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pruned_at: Option<u64>,

    /// The timestamp of the last reactive disk pressure prune run in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pressure_pruned_at: Option<u64>,

    /// The space reclaimed in the last prune run in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reclaimed_bytes: Option<u64>,
}

fn default_prune_interval() -> String {
    "24h".to_string()
}

impl Default for PrunePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: default_prune_interval(),
            disk_pressure_threshold: Some(85),
            prune_images: true,
            prune_volumes: false,
            prune_build_cache: true,
            prune_containers: true,
            prune_logs: true,
            log_vacuum_threshold_mb: Some(50),
            container_log_max_size: Some("50m".to_string()),
            container_log_max_file: Some("3".to_string()),
            build_cache_keep_storage_mb: Some(2048),
            kept_builds_count: Some(5),
            dangling_layers_only: true,
            last_pruned_at: None,
            last_pressure_pruned_at: None,
            last_reclaimed_bytes: None,
        }
    }
}

/// The disk usage percentages that a disk pressure threshold accepts.
pub const PRUNE_PRESSURE_RANGE: std::ops::RangeInclusive<u8> = 10..=99;

impl PrunePolicy {
    /// The seconds between automatic prune runs.
    pub fn interval_secs(&self) -> Result<u64, Error> {
        prune_interval_secs(&self.interval).ok_or_else(|| Error::InvalidPrunePolicy {
            reason: format!(
                "the interval `{}` is not a positive number of hours or days, such as 24h or 7d",
                self.interval
            ),
        })
    }

    /// Checks the interval and the disk pressure threshold. A threshold of 0 ran an emergency
    /// prune every 15 minutes, and an unreadable interval ran a daily prune without notice.
    pub fn validate(&self) -> Result<(), Error> {
        self.interval_secs()?;
        self.validate_log_rotation()?;
        match self.disk_pressure_threshold {
            Some(threshold) if !PRUNE_PRESSURE_RANGE.contains(&threshold) => {
                Err(Error::InvalidPrunePolicy {
                    reason: format!(
                        "the disk pressure threshold {threshold} is outside {}-{}",
                        PRUNE_PRESSURE_RANGE.start(),
                        PRUNE_PRESSURE_RANGE.end()
                    ),
                })
            }
            _ => Ok(()),
        }
    }

    /// Checks the log rotation limits of new containers. Docker refuses to create a container
    /// with a limit it cannot read, so a bad value would fail every later deployment.
    fn validate_log_rotation(&self) -> Result<(), Error> {
        let size = self.container_log_max_size.as_deref();
        if size.is_some_and(|size| !is_docker_log_size(size)) {
            return Err(Error::InvalidPrunePolicy {
                reason: "the container log size is not a positive number with an optional \
                         unit k, m or g, such as 50m"
                    .to_string(),
            });
        }
        let files = self.container_log_max_file.as_deref();
        if files.is_some_and(|files| !files.parse::<u32>().is_ok_and(|count| count > 0)) {
            return Err(Error::InvalidPrunePolicy {
                reason: "the container log file count is not a positive number".to_string(),
            });
        }
        Ok(())
    }
}

/// Tells whether Docker reads `text` as the `max-size` of the `json-file` log driver: a positive
/// whole number and an optional unit `k`, `m` or `g`.
fn is_docker_log_size(text: &str) -> bool {
    let digits = text.trim_end_matches(|unit: char| "kmgKMG".contains(unit));
    text.len() - digits.len() <= 1 && digits.parse::<u64>().is_ok_and(|size| size > 0)
}

/// Reads an interval such as `24h`, `7d`, `7day` or `7days`; a bare number counts seconds, as
/// earlier releases stored it. Zero and unreadable values give `None`.
pub fn prune_interval_secs(interval: &str) -> Option<u64> {
    let text = interval.trim().to_ascii_lowercase();
    let (number, unit) = if let Some(n) = text.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = ["days", "day", "d"]
        .iter()
        .find_map(|s| text.strip_suffix(s))
    {
        (n, 86_400)
    } else {
        (text.as_str(), 1)
    };
    let secs = number.trim().parse::<u64>().ok()?.checked_mul(unit)?;
    (secs > 0).then_some(secs)
}

/// The result of executing a disk hygiene prune.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PruneResult {
    pub images_deleted: u64,
    pub volumes_deleted: u64,
    pub build_cache_deleted: u64,
    pub containers_deleted: u64,
    pub logs_truncated: u64,
    pub space_reclaimed_bytes: u64,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// The Docker Engine of the server that runs r3v3rs3.
    Local,
    /// A remote server that runs `r3v3rs3 agent`.
    Agent,
}

/// The connection quality of an agent link based on latency, jitter, and packet loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentLinkQuality {
    Excellent,
    Good,
    Degraded,
    Poor,
    Offline,
}

impl AgentLinkQuality {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Excellent => "excellent",
            Self::Good => "good",
            Self::Degraded => "degraded",
            Self::Poor => "poor",
            Self::Offline => "offline",
        }
    }

    /// Weight multiplier used in load balancing. Degraded and Poor links receive reduced traffic.
    pub const fn default_weight(&self) -> u16 {
        match self {
            Self::Excellent | Self::Good => 10,
            Self::Degraded => 5,
            Self::Poor => 1,
            Self::Offline => 0,
        }
    }
}

/// A Docker host that runs the containers of apps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TargetEntry {
    #[schema(value_type = String)]
    pub id: ShortId,
    pub name: String,
    pub kind: TargetKind,
    /// The Unix time in milliseconds of the last contact with an agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<u64>,
    /// Whether an agent enrolled for the target. The local target is always enrolled.
    #[serde(default)]
    pub enrolled: bool,
    /// Whether the target runs containers now: the local target, or a connected agent.
    #[serde(default)]
    pub online: bool,
    /// Whether the target is drained for maintenance (no new traffic is routed to it).
    #[serde(default)]
    pub drained: bool,
    /// The version of the connected agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The round-trip latency to the agent in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// The jitter (latency variance) of the agent connection in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jitter_ms: Option<f64>,
    /// The packet loss percentage of the agent heartbeat pings (0.0 to 100.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet_loss_percent: Option<f64>,
    /// The estimated link quality grade.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<AgentLinkQuality>,
    /// Recent latency samples in milliseconds (most recent last, up to 15 samples).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub latency_samples: Vec<f64>,
    /// The geographical region or location identifier of the target (e.g. "eu", "na", "tr", "apac").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// A new agent target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct TargetRequest {
    #[schema(value_type = String, example = "edge-1")]
    pub name: AppName,
    /// Optional geographical region or location identifier (e.g. "eu", "na", "tr", "apac").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// Request to update the geographical region of a target node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetTargetRegionRequest {
    /// Geographical region identifier (e.g. "eu", "na", "tr", "apac") or null to clear.
    #[serde(default)]
    pub region: Option<String>,
}

/// An agent target with its new enrollment token. The token is shown only once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TargetToken {
    pub target: TargetEntry,
    /// The one-time token of `r3v3rs3 agent --token`.
    pub token: String,
    /// The agent port of the master, which `r3v3rs3 agent --master` names.
    pub agent_port: u16,
    /// The `agent_host` of the `[platform]` section, which the agent dials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_host: Option<String>,
}

/// Where the image of an app comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppSource {
    /// A ready image from a registry.
    Image {
        #[schema(value_type = String, example = "nginx:1.27")]
        image: ImageRef,
    },
    /// A branch of a Git repository that r3v3rs3 builds with its Dockerfile. A private
    /// repository needs a Git provider connection or the Git token of the app.
    Git {
        #[schema(value_type = String, example = "https://github.com/owner/shop.git")]
        repository: RepoUrl,
        #[serde(default = "GitRef::main")]
        #[schema(value_type = String, example = "main")]
        branch: GitRef,
        /// The directory of the repository that Docker receives as the build context.
        #[serde(default = "RelPath::root")]
        #[schema(value_type = String, example = ".")]
        context: RelPath,
        /// The Dockerfile, relative to the context.
        #[serde(default = "RelPath::dockerfile")]
        #[schema(value_type = String, example = "Dockerfile")]
        dockerfile: RelPath,
        /// The Git provider connection that clones the repository and installs its webhook.
        /// Without it the Git token of the app clones a private repository.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<String>)]
        connection: Option<ShortId>,
    },
    /// A branch of a Git repository that r3v3rs3 starts with `docker compose`. A deployment
    /// recreates the changed services instead of running the new version next to the old one.
    Compose {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<String>, example = "https://github.com/owner/shop.git")]
        repository: Option<RepoUrl>,
        #[serde(default = "GitRef::main")]
        #[schema(value_type = String, example = "main")]
        branch: GitRef,
        /// The Compose file. Without it the first of `compose.yaml`, `compose.yml`,
        /// `docker-compose.yaml` and `docker-compose.yml` in the root of the repository.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<String>, example = "compose.yaml")]
        file: Option<RelPath>,
        /// The service that receives the requests of the domains on `port`.
        #[schema(value_type = String, example = "web")]
        service: ServiceName,
        /// The Git provider connection that clones the repository and installs its webhook.
        /// Without it the Git token of the app clones a private repository.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<String>)]
        connection: Option<ShortId>,
        /// Inline Docker Compose YAML specification.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<String>)]
        compose_yaml: Option<String>,
    },
}

impl AppSource {
    /// The repository of a Git or a Compose source and its Git provider connection.
    pub fn repository(&self) -> Option<(&RepoUrl, Option<ShortId>)> {
        match self {
            Self::Image { .. } => None,
            Self::Git {
                repository,
                connection,
                ..
            } => Some((repository, *connection)),
            Self::Compose {
                repository,
                connection,
                ..
            } => repository.as_ref().map(|r| (r, *connection)),
        }
    }

    /// Whether this source is a Docker Compose application.
    pub fn is_compose(&self) -> bool {
        matches!(self, Self::Compose { .. })
    }
}

/// Alert thresholds for CPU and memory usage, triggering webhook notifications when exceeded.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    ToSchema,
    schemars::JsonSchema,
)]
pub struct AlertRules {
    /// The CPU percentage threshold (e.g. 80 for 80%). When CPU usage meets or exceeds this, an alert is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u32>,
    /// The memory threshold in bytes (e.g. 524288000 for 500MB). When memory meets or exceeds this, an alert is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// The memory percentage threshold against the container memory limit (e.g. 90 for 90%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_percent: Option<u32>,
}

impl AlertRules {
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(mem_pct) = self.memory_percent
            && (mem_pct == 0 || mem_pct > 100)
        {
            return Err(invalid(
                "the memory alert percentage must be between 1 and 100",
            ));
        }
        if let Some(cpu_pct) = self.cpu_percent
            && cpu_pct == 0
        {
            return Err(invalid("the cpu alert percentage must be greater than 0"));
        }
        Ok(())
    }
}

/// Alert thresholds for host nodes, triggering webhook notifications when free disk space is low, bandwidth spikes, or file descriptors and sockets are exhausted.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct NodeAlertRules {
    /// Whether node-level threshold alerts are enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Minimum free disk space percentage before an alert is fired (e.g. 10 for < 10% free space).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_percent: Option<u8>,
    /// Network bandwidth spike threshold in bytes per second (e.g. 104_857_600 for 100 MB/s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_spike_bytes_per_sec: Option<u64>,
    /// Maximum open file descriptor ratio percentage before an alert is fired (e.g. 80 for >= 80% of max limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fd_ratio_percent: Option<u8>,
    /// Maximum TCP TIME_WAIT socket count before an alert is fired (e.g. 10000 for >= 10000 sockets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_time_wait_sockets: Option<u32>,
}

impl Default for NodeAlertRules {
    fn default() -> Self {
        Self {
            enabled: true,
            min_free_disk_percent: Some(10),
            bandwidth_spike_bytes_per_sec: None,
            max_fd_ratio_percent: Some(80),
            max_time_wait_sockets: None,
        }
    }
}

impl NodeAlertRules {
    pub fn validate(&self) -> Result<(), Error> {
        self.validate_disk_and_bandwidth()?;
        self.validate_fd_and_sockets()
    }

    fn validate_disk_and_bandwidth(&self) -> Result<(), Error> {
        if let Some(pct) = self.min_free_disk_percent
            && (pct == 0 || pct > 90)
        {
            return Err(invalid(
                "the minimum free disk percentage must be between 1 and 90",
            ));
        }
        if let Some(bw) = self.bandwidth_spike_bytes_per_sec
            && bw == 0
        {
            return Err(invalid(
                "the bandwidth spike threshold must be greater than 0",
            ));
        }
        Ok(())
    }

    fn validate_fd_and_sockets(&self) -> Result<(), Error> {
        if let Some(fd_pct) = self.max_fd_ratio_percent
            && (fd_pct == 0 || fd_pct > 100)
        {
            return Err(invalid(
                "the maximum file descriptor ratio percentage must be between 1 and 100",
            ));
        }
        if let Some(tw) = self.max_time_wait_sockets
            && tw == 0
        {
            return Err(invalid(
                "the maximum TIME_WAIT socket threshold must be greater than 0",
            ));
        }
        Ok(())
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_true(b: &bool) -> bool {
    *b
}

/// What a deployment of an app runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct AppSpec {
    pub source: AppSource,

    /// The port that the container listens on.
    #[schema(example = 8080)]
    pub port: u16,

    /// The host names that route to the app.
    #[serde(default)]
    #[schema(value_type = Vec<String>, example = json!(["app.example.com"]))]
    pub domains: Vec<SubjectName>,

    /// The main domain of the app: one of `domains`. A request for another domain of the app
    /// gets `301` to the same path and query on this domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "app.example.com")]
    pub canonical_domain: Option<SubjectName>,

    /// The names or the ids of the ports that serve this app. Empty means the ports of
    /// `proxy_ports` in the `[platform]` section, or every HTTP and HTTPS port when that
    /// list is also empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>, example = json!(["http", "https"]))]
    pub ports: Vec<String>,

    /// An HTTP path that answers 2xx or 3xx when the app is ready. Without it a deployment waits
    /// until the port accepts a connection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "/healthz")]
    pub health_check_path: Option<String>,

    #[serde(default)]
    pub volumes: Vec<VolumeMount>,

    #[serde(default)]
    pub restart: RestartPolicy,

    #[serde(default)]
    pub limits: ResourceLimits,

    /// The fixed host port on `127.0.0.1` that every deployment publishes the container port
    /// on. Without it a deployment takes a free port, so the address changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = 5432)]
    pub host_port: Option<u16>,

    /// The key of the engine in the catalog that this app serves, for example `postgres`. A
    /// database app has no domains, so it gets no
    /// proxy: clients reach it on the host port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,

    /// The id of the database app that this app uses. A deployment injects its connection
    /// into the environment of the container.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub uses_database: Option<ShortId>,

    /// When this database is a read replica, the id of the primary database it replicates from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub replica_of: Option<ShortId>,

    /// Whether updates to the app image (newer tag or digest) should be deployed automatically.
    #[serde(default)]
    pub auto_deploy: bool,

    /// Whether deployments of this app require manual approval before proceeding.
    #[serde(default)]
    pub require_approval: bool,

    /// An optional daily UTC time window (e.g. `22:00-04:00`) when deployments are allowed to
    /// run automatically. Deployments outside this window require approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_window: Option<String>,

    /// Optional tag pattern (e.g. `v*`, `release-*`) that triggers an automatic deployment when pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_trigger: Option<String>,

    /// Repository paths that a branch push must change to deploy a Git or Compose app: a file,
    /// or a directory with every file below it. Empty deploys on every push of the branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_paths: Vec<String>,

    /// Ports of the host that the r3v3rs3 firewall opens while the app runs, such as
    /// `udp/49160-49240` for the relay range of a TURN server on the host network.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Vec<String>, example = json!(["udp/3478", "udp/49160-49240"]))]
    pub host_ports: Vec<crate::firewall::HostPort>,

    /// Optional app store catalog entry id that this app was installed from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_app_id: Option<String>,

    /// Optional target nodes to deploy replicas of this app on. When set, deployments run across
    /// all specified targets, and the master proxies traffic across all active replicas with unified load balancing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<ShortId>,

    /// Optional load balancing algorithm across replica targets (default: round_robin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_balancing: Option<LoadBalancing>,

    /// Optional resource alert rules that send notifications when CPU or memory exceeds the threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert_rules: Option<AlertRules>,

    /// Optional sticky session (cookie-based) across replica targets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticky: Option<StickyCookie>,

    /// Optional Git-based environment configuration file loaded during deployment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_config: Option<GitConfigFile>,

    /// Environment variable groups whose variables are injected into the app's environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = [String])]
    pub env_groups: Vec<ShortId>,

    /// Optional ephemeral preview deployment configuration for Pull Requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewConfig>,

    /// If this app is an ephemeral preview environment, the id of the parent app and PR number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_of: Option<PreviewParent>,

    /// Optional BuildKit configuration for Git-based image builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buildkit: Option<BuildKitConfig>,

    /// When true, blocks automated AI scrapers and aggressive bots.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bot_blocker: bool,

    /// When true, enables gRPC-Web proxy translation for browser clients.
    #[serde(default, skip_serializing_if = "is_false")]
    pub grpc_web: bool,

    /// Optional project that this app belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub project_id: Option<ShortId>,

    /// Optional environment within the project that this app belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub environment_id: Option<ShortId>,

    /// When true (default), enables anti-framing protection (SAMEORIGIN / frame-ancestors 'self') on the generated proxy.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub frame_protection: bool,

    /// When true (default), the generated proxy compresses text responses with zstd, br or
    /// gzip, so the app needs no compression of its own behind the proxy.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub compression: bool,

    /// `timeouts.request` of the generated proxy: the wait for the response headers after the
    /// request body ends, the time that the request body may go without a new part, and the
    /// time that an upgraded connection such as a WebSocket may pass no byte. `0s` disables
    /// these limits. Without a value the proxy uses its default of 60 s.
    #[serde(
        default,
        with = "crate::duration::option",
        skip_serializing_if = "Option::is_none"
    )]
    #[schema(value_type = Option<String>, example = "5m")]
    #[schemars(with = "Option<String>")]
    pub request_timeout: Option<Duration>,

    /// Optional deployment lifecycle hooks (pre-deploy migration, post-deploy cache warmup, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_hooks: Option<DeploymentLifecycleHooks>,
}

/// Commands executed before or after a deployment lifecycle stage.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct DeploymentLifecycleHooks {
    /// Command executed in an ephemeral container using the new image before routing traffic.
    /// If non-zero, deployment fails and previous container remains active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "php artisan migrate --force")]
    pub pre_deploy: Option<String>,

    /// Command executed inside the new running container after health check succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "curl -s http://localhost/warmup")]
    pub post_deploy: Option<String>,
}

/// Configuration for BuildKit remote builders and cache mounts.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
pub struct BuildKitConfig {
    /// Whether BuildKit is enabled for building this app's image.
    #[serde(default)]
    pub enabled: bool,

    /// Remote BuildKit daemon address (e.g. `tcp://buildkitd:1234` or `unix:///run/buildkit/buildkitd.sock`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "tcp://buildkitd:1234")]
    pub remote_addr: Option<String>,

    /// Preset cache mounts to enable for popular language ecosystems.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cache_mounts: Vec<CacheMountPreset>,

    /// Additional custom directory paths to mount as BuildKit cache.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(example = json!(["/root/.cargo/registry", "/root/.npm"]))]
    pub custom_cache_paths: Vec<String>,

    /// Optional external cache source for `--cache-from` (e.g. `type=local,src=/tmp/cache` or `type=registry,ref=...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "type=registry,ref=myregistry/cache:app")]
    pub cache_from: Option<String>,

    /// Optional external cache destination for `--cache-to` (e.g. `type=local,dest=/tmp/cache,mode=max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "type=registry,ref=myregistry/cache:app,mode=max")]
    pub cache_to: Option<String>,
}

/// Popular language ecosystem cache mount presets.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CacheMountPreset {
    Cargo,
    Npm,
    Pnpm,
    Yarn,
    Go,
    Pip,
    Maven,
    Gradle,
}

impl CacheMountPreset {
    pub fn id(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Go => "go",
            Self::Pip => "pip",
            Self::Maven => "maven",
            Self::Gradle => "gradle",
        }
    }

    pub fn paths(self) -> &'static [&'static str] {
        match self {
            Self::Cargo => &["/root/.cargo/registry", "/root/.cargo/git", "/app/target"],
            Self::Npm => &["/root/.npm"],
            Self::Pnpm => &["/root/.local/share/pnpm/store"],
            Self::Yarn => &["/usr/local/share/.cache/yarn"],
            Self::Go => &["/root/.cache/go-build", "/go/pkg/mod"],
            Self::Pip => &["/root/.cache/pip"],
            Self::Maven => &["/root/.m2"],
            Self::Gradle => &["/root/.gradle"],
        }
    }
}

/// Configuration for ephemeral preview deployments for pull/merge requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct PreviewConfig {
    /// Whether ephemeral preview deployments are enabled for this app.
    #[serde(default)]
    pub enabled: bool,
    /// Optional custom domain template (e.g. `pr-{pr}.app.example.com`).
    /// Supported placeholders: `{pr}` (pull request number) and `{app}` (app name).
    /// If omitted or empty, defaults to `pr-{pr}.{primary_domain}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "pr-{pr}.app.example.com")]
    pub domain_template: Option<String>,
}

/// Metadata identifying an ephemeral preview environment created from a parent app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct PreviewParent {
    #[schema(value_type = String)]
    pub parent_id: ShortId,
    pub pr_number: u64,
}

/// A Git-based environment configuration file loaded during deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct GitConfigFile {
    /// Optional repository URL (if omitted for a Git/Compose app, uses the app's git repository).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "https://github.com/owner/configs.git")]
    pub repository: Option<RepoUrl>,
    /// Optional branch or ref (if omitted, uses the app's branch or main).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "main")]
    pub branch: Option<GitRef>,
    /// The relative path of the file in the repository (e.g. `.env`, `config/production.env`).
    #[schema(value_type = String, example = ".env")]
    pub path: RelPath,
}

/// Parses environment variables from a `.env`-style file content.
pub fn parse_env_file(content: &str) -> Vec<(EnvKey, String)> {
    let mut vars = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key_str, val_str)) = line.split_once('=') else {
            continue;
        };
        let key_str = key_str.trim();
        let Ok(key) = key_str.parse::<EnvKey>() else {
            continue;
        };
        vars.push((key, parse_env_value(val_str)));
    }
    vars
}

/// The value of a `.env` line, from the text after its `=`: without the quotes around it and
/// without an inline comment. A `#` starts a comment only after a space or a closing quote.
pub(crate) fn parse_env_value(raw: &str) -> String {
    quoted_env_value(raw.trim()).unwrap_or_else(|| {
        raw.match_indices('#')
            .find(|(at, _)| raw[..*at].ends_with(char::is_whitespace))
            .map_or(raw, |(at, _)| &raw[..at])
            .trim()
            .to_string()
    })
}

/// The text between the quotes of a quoted value, or `None` for a value without them.
fn quoted_env_value(value: &str) -> Option<String> {
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let body = &value[1..];
    let end = closing_quote(body, quote)
        .filter(|end| {
            let rest = body[end + 1..].trim_start();
            rest.is_empty() || rest.starts_with('#')
        })
        // A quote inside the value that no backslash marks: the last one closes the value.
        .or_else(|| body.strip_suffix(quote).map(str::len))?;
    let inner = &body[..end];
    Some(if quote == '"' {
        unescape_env_value(inner)
    } else {
        inner.to_string()
    })
}

/// The position of the first `quote` that ends the value. Only a double-quoted value has
/// escapes.
fn closing_quote(body: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    for (at, c) in body.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' && quote == '"' {
            escaped = true;
        } else if c == quote {
            return Some(at);
        }
    }
    None
}

/// Replaces the escapes of a double-quoted value. An unknown escape stays as it is.
fn unescape_env_value(text: &str) -> String {
    let mut value = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            value.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => value.push('\n'),
            Some('r') => value.push('\r'),
            Some('t') => value.push('\t'),
            Some(escaped @ ('"' | '\\')) => value.push(escaped),
            Some(other) => value.extend(['\\', other]),
            None => value.push('\\'),
        }
    }
    value
}

impl AppSpec {
    /// Takes over the settings of `saved` that the proxy of a running app follows without a
    /// deployment. Every other field keeps the value that the running containers were started
    /// with.
    ///
    /// The pattern of `take_over` names every field, so a new field does not compile before it
    /// gets its place there.
    pub fn apply_live_fields(&mut self, saved: &Self) {
        self.take_over(saved, false);
    }

    /// Whether the running containers, which were started with `running`, need a deployment to
    /// get these saved settings. A setting that applies at once, or that only decides when a
    /// deployment starts, needs none.
    pub fn needs_deployment(&self, running: &Self) -> bool {
        let mut running = running.clone();
        running.take_over(self, true);
        running != *self
    }

    /// Takes over the live settings of `saved`, and with `policy` also the settings that no
    /// container uses.
    fn take_over(&mut self, saved: &Self, policy: bool) {
        let Self {
            domains,
            canonical_domain,
            ports,
            load_balancing,
            sticky,
            bot_blocker,
            grpc_web,
            frame_protection,
            compression,
            request_timeout,
            // The containers use these, so a change needs a deployment. The deployment probes
            // `health_check_path` too: a path that only the new image serves would mark the
            // running container as unhealthy.
            source: _,
            port: _,
            health_check_path: _,
            volumes: _,
            restart: _,
            limits: _,
            host_port: _,
            host_ports: _,
            targets: _,
            database: _,
            uses_database: _,
            replica_of: _,
            git_config: _,
            env_groups: _,
            buildkit: _,
            project_id: _,
            environment_id: _,
            // These say when and how a deployment starts, and what the platform watches.
            auto_deploy,
            require_approval,
            deploy_window,
            tag_trigger,
            watch_paths,
            store_app_id,
            alert_rules,
            preview,
            preview_of,
            lifecycle_hooks,
        } = saved;
        self.domains.clone_from(domains);
        self.canonical_domain.clone_from(canonical_domain);
        self.ports.clone_from(ports);
        self.load_balancing = *load_balancing;
        self.sticky.clone_from(sticky);
        self.bot_blocker = *bot_blocker;
        self.grpc_web = *grpc_web;
        self.frame_protection = *frame_protection;
        self.compression = *compression;
        self.request_timeout = *request_timeout;
        if !policy {
            return;
        }
        self.auto_deploy = *auto_deploy;
        self.require_approval = *require_approval;
        self.deploy_window.clone_from(deploy_window);
        self.tag_trigger.clone_from(tag_trigger);
        self.watch_paths.clone_from(watch_paths);
        self.store_app_id.clone_from(store_app_id);
        self.alert_rules.clone_from(alert_rules);
        self.preview.clone_from(preview);
        self.preview_of.clone_from(preview_of);
        self.lifecycle_hooks.clone_from(lifecycle_hooks);
    }

    /// The branch or tag that a Git or Compose app deploys.
    pub fn source_branch(&self) -> Option<&GitRef> {
        match &self.source {
            AppSource::Git { branch, .. } | AppSource::Compose { branch, .. } => Some(branch),
            AppSource::Image { .. } => None,
        }
    }

    /// Replaces the branch or tag of a Git or Compose app. An image app has none.
    pub fn set_source_branch(&mut self, new: GitRef) {
        match &mut self.source {
            AppSource::Git { branch, .. } | AppSource::Compose { branch, .. } => *branch = new,
            AppSource::Image { .. } => {}
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.port == 0 {
            return Err(invalid("the port must be between 1 and 65535"));
        }
        self.validate_project_and_environment()?;
        self.validate_domains()?;
        self.validate_compose()?;
        self.validate_runtime_policies()?;
        self.validate_build_options()?;
        self.validate_volumes()?;
        self.validate_database()?;
        self.validate_targets()
    }

    fn validate_project_and_environment(&self) -> Result<(), Error> {
        if self.environment_id.is_some() && self.project_id.is_none() {
            return Err(invalid(
                "an environment cannot be specified without a project",
            ));
        }
        Ok(())
    }

    fn validate_runtime_policies(&self) -> Result<(), Error> {
        if let Some(path) = &self.health_check_path {
            validate_health_path(path)?;
        }
        if let Some(window) = &self.deploy_window {
            validate_deploy_window(window)?;
        }
        if let Some(rules) = &self.alert_rules {
            rules.validate()?;
        }
        if let Some(sticky) = &self.sticky {
            sticky.validate()?;
        }
        Ok(())
    }

    fn validate_build_options(&self) -> Result<(), Error> {
        self.validate_git_config()?;
        self.validate_buildkit()?;
        self.validate_tag_trigger()?;
        self.validate_watch_paths()?;
        self.validate_host_ports()
    }

    fn validate_host_ports(&self) -> Result<(), Error> {
        match self.host_ports.len() > MAX_HOST_PORTS {
            true => Err(invalid(&format!(
                "host_ports holds at most {MAX_HOST_PORTS} entries"
            ))),
            false => Ok(()),
        }
    }

    fn validate_watch_paths(&self) -> Result<(), Error> {
        if self.watch_paths.is_empty() {
            return Ok(());
        }
        if matches!(self.source, AppSource::Image { .. }) {
            return Err(invalid("watch_paths needs a Git or Compose app"));
        }
        if self.watch_paths.len() > MAX_WATCH_PATHS {
            return Err(invalid(&format!(
                "watch_paths holds at most {MAX_WATCH_PATHS} paths"
            )));
        }
        match self
            .watch_paths
            .iter()
            .find(|path| !is_valid_watch_path(path))
        {
            Some(path) => Err(invalid(&format!(
                "the watch path {path:?} must be a relative repository path without `..`"
            ))),
            None => Ok(()),
        }
    }

    fn validate_buildkit(&self) -> Result<(), Error> {
        let Some(buildkit) = &self.buildkit else {
            return Ok(());
        };
        if buildkit.enabled && !matches!(self.source, AppSource::Git { .. }) {
            return Err(invalid(
                "BuildKit can only be enabled for Git-based applications",
            ));
        }
        for path in &buildkit.custom_cache_paths {
            if !is_valid_cache_path(path) {
                return Err(invalid(
                    "custom cache path must be an absolute path without whitespace, commas, or injection characters",
                ));
            }
        }
        Ok(())
    }

    fn validate_git_config(&self) -> Result<(), Error> {
        let Some(config) = &self.git_config else {
            return Ok(());
        };
        if matches!(self.source, AppSource::Image { .. }) && config.repository.is_none() {
            return Err(invalid("git_config requires repository for image apps"));
        }
        Ok(())
    }

    fn validate_tag_trigger(&self) -> Result<(), Error> {
        let Some(pattern) = &self.tag_trigger else {
            return Ok(());
        };
        validate_tag_pattern(pattern)
    }

    fn validate_volumes(&self) -> Result<(), Error> {
        let mut targets = HashSet::new();
        if let Some(mount) = self
            .volumes
            .iter()
            .find(|m| !targets.insert(m.target.as_str()))
        {
            return Err(invalid(&format!(
                "the path {} is mounted twice",
                mount.target.as_str()
            )));
        }
        Ok(())
    }

    /// A database app is an image app without domains: its clients reach it on the host port,
    /// so a route and a certificate would only expose it. A database server cannot use another
    /// database, and its engine must be in the installed catalog.
    fn validate_database(&self) -> Result<(), Error> {
        if let Some(engine) = &self.database {
            if engine_info(engine).is_none() {
                return Err(invalid(&format!(
                    "the engine {engine} is not in the database catalog"
                )));
            }
            if !matches!(self.source, AppSource::Image { .. }) {
                return Err(invalid(&format!(
                    "a database app runs an image, not a {} source",
                    engine
                )));
            }
            if let Some(domain) = self.domains.first() {
                return Err(invalid(&format!(
                    "a database app has no domains, but {} is listed",
                    domain
                )));
            }
            if self.uses_database.is_some() {
                return Err(invalid("a database app cannot use another database"));
            }
        }
        Ok(())
    }

    fn validate_targets(&self) -> Result<(), Error> {
        if self.database.is_some() && !self.targets.is_empty() {
            return Err(invalid("a database app cannot run across multiple targets"));
        }
        let mut seen = HashSet::new();
        for target in &self.targets {
            if !seen.insert(*target) {
                return Err(invalid("replica targets must be distinct"));
            }
        }
        Ok(())
    }

    /// The target nodes that run replicas of this app. Returns `[primary]` when `self.targets` is empty.
    pub fn targets_or_default(&self, primary: ShortId) -> Vec<ShortId> {
        if self.targets.is_empty() {
            vec![primary]
        } else {
            self.targets.clone()
        }
    }

    /// A domain gets a certificate from ACME, so it is one DNS name, not a wildcard or an IP
    /// address.
    fn validate_domains(&self) -> Result<(), Error> {
        let mut seen = HashSet::new();
        for domain in &self.domains {
            let SubjectName::DnsName(name) = domain else {
                return Err(invalid(&format!("the domain {domain} is not a DNS name")));
            };
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(invalid(&format!("the domain {domain} is listed twice")));
            }
        }
        self.validate_canonical_domain(&seen)
    }

    /// The main domain must be one of the domains of the app: the redirect would leave the app.
    fn validate_canonical_domain(&self, domains: &HashSet<String>) -> Result<(), Error> {
        match &self.canonical_domain {
            Some(SubjectName::DnsName(name)) if domains.contains(&name.to_ascii_lowercase()) => {
                Ok(())
            }
            Some(domain) => Err(Error::InvalidCanonicalDomain {
                domain: domain.to_string(),
            }),
            None => Ok(()),
        }
    }

    /// The Compose file sets the volumes, the restart policy and the limits of its services.
    fn validate_compose(&self) -> Result<(), Error> {
        let AppSource::Compose {
            repository,
            compose_yaml,
            service,
            ..
        } = &self.source
        else {
            return Ok(());
        };
        let customized = !self.volumes.is_empty()
            || self.restart != RestartPolicy::default()
            || self.limits != ResourceLimits::default();
        if customized {
            return Err(invalid(
                "a Compose app sets its volumes, restart policy and limits in its Compose file",
            ));
        }
        if repository.is_none() && compose_yaml.is_none() {
            return Err(invalid(
                "a Compose app requires either a repository or inline compose_yaml",
            ));
        }
        if let Some(yaml) = compose_yaml {
            validate_compose_yaml(yaml, service.as_str())?;
        }
        Ok(())
    }
}

/// Validates compose YAML syntax and checks whether the primary routing service exists.
pub fn validate_compose_yaml(yaml: &str, service: &str) -> Result<(), Error> {
    let services = parse_compose_services(yaml)
        .map_err(|err| invalid(&format!("invalid compose YAML: {err}")))?;
    if !services.is_empty() && !services.iter().any(|s| s == service) {
        return Err(invalid(&format!(
            "service '{service}' not found in compose YAML (declared: {})",
            services.join(", ")
        )));
    }
    Ok(())
}

/// Parses compose YAML and extracts declared service names.
pub fn parse_compose_services(yaml: &str) -> Result<Vec<String>, String> {
    let val: serde_yaml::Value = serde_yaml::from_str(yaml).map_err(|err| {
        let line = err.location().map(|l| l.line()).unwrap_or(1);
        format!("Line {line}: {err}")
    })?;
    let Some(map) = val.as_mapping() else {
        return Err("compose YAML must be a mapping of top-level keys".into());
    };
    let Some(services) = map
        .get(serde_yaml::Value::String("services".into()))
        .and_then(|s| s.as_mapping())
    else {
        return Ok(Vec::new());
    };
    let names = services
        .keys()
        .filter_map(|k| k.as_str().map(|s| s.to_string()))
        .collect();
    Ok(names)
}

fn validate_health_path(path: &str) -> Result<(), Error> {
    let valid = path.starts_with('/')
        && path.len() <= MAX_HEALTH_PATH_LENGTH
        && path.chars().all(|c| c.is_ascii_graphic());
    if valid {
        Ok(())
    } else {
        Err(invalid(&format!("invalid health check path: {path}")))
    }
}

/// Validates that a deployment window has the form `HH:MM-HH:MM`.
pub fn validate_deploy_window(window: &str) -> Result<(), Error> {
    let Some((start, end)) = window.split_once('-') else {
        return Err(invalid("deploy window must be in format HH:MM-HH:MM"));
    };
    validate_window_time(start)?;
    validate_window_time(end)
}

fn validate_window_time(s: &str) -> Result<(), Error> {
    let Some((h_str, m_str)) = s.split_once(':') else {
        return Err(invalid("deploy window time must be in format HH:MM"));
    };
    let Ok(h) = h_str.parse::<u32>() else {
        return Err(invalid("invalid hour in deploy window"));
    };
    let Ok(m) = m_str.parse::<u32>() else {
        return Err(invalid("invalid minute in deploy window"));
    };
    if h > 23 || m > 59 {
        return Err(invalid("hour must be 0-23 and minute 0-59"));
    }
    Ok(())
}

/// Checks whether the given hour and minute (UTC) fall within `HH:MM-HH:MM`.
pub fn is_within_deploy_window(window: &str, hour: u32, minute: u32) -> bool {
    let Some((start_str, end_str)) = window.split_once('-') else {
        return true;
    };
    let (Some(start), Some(end)) = (
        parse_window_minutes(start_str),
        parse_window_minutes(end_str),
    ) else {
        return true;
    };
    let cur = hour * 60 + minute;
    if start <= end {
        cur >= start && cur < end
    } else {
        cur >= start || cur < end
    }
}

fn parse_window_minutes(s: &str) -> Option<u32> {
    let (h_str, m_str) = s.split_once(':')?;
    let (h, m) = (h_str.parse::<u32>().ok()?, m_str.parse::<u32>().ok()?);
    Some(h * 60 + m)
}

/// The most entries of [`AppSpec::watch_paths`].
pub const MAX_WATCH_PATHS: usize = 50;

/// The most entries of [`AppSpec::host_ports`].
pub const MAX_HOST_PORTS: usize = 32;

/// The longest entry of [`AppSpec::watch_paths`], in bytes.
const MAX_WATCH_PATH_LEN: usize = 256;

/// A watch path is a relative repository path: no leading `/`, no `..` or empty segment, and
/// no control character or backslash.
fn is_valid_watch_path(path: &str) -> bool {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    !trimmed.is_empty()
        && path.len() <= MAX_WATCH_PATH_LEN
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && trimmed
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Whether the repository file `changed` is a watched path or lies below one.
pub fn is_watched(watch_paths: &[String], changed: &str) -> bool {
    watch_paths.iter().any(|watched| {
        let dir = watched.strip_suffix('/').unwrap_or(watched);
        changed == dir
            || changed
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Validates a git tag pattern.
pub fn validate_tag_pattern(pattern: &str) -> Result<(), Error> {
    if pattern.is_empty() || pattern.len() > 128 {
        return Err(invalid("tag pattern must be between 1 and 128 characters"));
    }
    if !pattern.chars().all(is_valid_tag_char) {
        return Err(invalid(
            "tag pattern contains invalid characters (allowed: alphanumeric, ., -, _, *, ?, /, +, @)",
        ));
    }
    Ok(())
}

fn is_valid_tag_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || ".-_*?/+@".contains(c)
}

fn char_matches(p: u8, t: u8) -> bool {
    p == t || p == b'?'
}

fn skip_trailing_stars(p: &[u8], mut idx: usize) -> usize {
    while idx < p.len() && p[idx] == b'*' {
        idx += 1;
    }
    idx
}

/// Matches a git tag against a pattern supporting `*` (zero or more chars) and `?` (single char).
pub fn matches_tag_pattern(pattern: &str, tag: &str) -> bool {
    let p = pattern.as_bytes();
    let t = tag.as_bytes();
    let mut p_idx = 0;
    let mut t_idx = 0;
    let mut star = None;
    let mut match_idx = 0;

    while t_idx < t.len() {
        if p_idx < p.len() && char_matches(p[p_idx], t[t_idx]) {
            p_idx += 1;
            t_idx += 1;
        } else if p_idx < p.len() && p[p_idx] == b'*' {
            star = Some(p_idx);
            p_idx += 1;
            match_idx = t_idx;
        } else if let Some(s) = star {
            p_idx = s + 1;
            match_idx += 1;
            t_idx = match_idx;
        } else {
            return false;
        }
    }

    skip_trailing_stars(p, p_idx) == p.len()
}

fn invalid(reason: &str) -> Error {
    Error::InvalidContainerSpec {
        reason: reason.to_string(),
    }
}

fn has_invalid_cache_char(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, ',' | '"' | '\'' | '`' | '\\' | '=' | ';')
}

/// Validates whether a custom cache path is safe for BuildKit mount injection.
/// Must be an absolute path and free of commas, whitespace, newlines, and injection characters.
pub fn is_valid_cache_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() < 2 || path.contains("..") {
        return false;
    }
    for c in path.chars() {
        if has_invalid_cache_char(c) {
            return false;
        }
    }
    true
}

/// The body that creates a database. The version is one image tag of the catalog entry of
/// the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct DatabaseRequest {
    #[schema(value_type = String, example = "main-postgres")]
    pub name: AppName,
    pub engine: String,
    #[schema(value_type = String, example = "postgres:17-alpine")]
    pub version: String,
    /// A fixed port of `127.0.0.1`. Empty takes a free port, which stays the port of the
    /// database afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = 5432)]
    pub host_port: Option<u16>,
    /// Container resource limits (memory, CPU, swap).
    #[serde(default)]
    pub limits: ResourceLimits,
    /// Optional project that this database belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub project_id: Option<ShortId>,
    /// Optional environment within the project that this database belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub environment_id: Option<ShortId>,
}

/// The body that clones an existing database into a new branch database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseCloneRequest {
    #[schema(value_type = String, example = "main-postgres-clone")]
    pub name: AppName,
    /// A fixed port of `127.0.0.1`. Empty takes a free port, which stays the port of the
    /// database afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = 5433)]
    pub host_port: Option<u16>,
    /// Optional container resource limits. When omitted, inherits the source limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ResourceLimits>,
}

/// The maximum number of autonomous read replicas allowed per primary database.
pub const MAX_REPLICAS_PER_PRIMARY: usize = 5;

/// The body that creates a read replica of an existing primary database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseReplicaRequest {
    #[schema(value_type = String, example = "main-postgres-replica")]
    pub name: AppName,
    /// A fixed port of `127.0.0.1`. Empty takes a free port, which stays the port of the
    /// database afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = 5433)]
    pub host_port: Option<u16>,
    /// Container resource limits (memory, CPU, swap).
    #[serde(default)]
    pub limits: ResourceLimits,
    /// Optional project that this database belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub project_id: Option<ShortId>,
    /// Optional environment within the project that this database belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub environment_id: Option<ShortId>,
}

/// The new database. The password is shown once, like a webhook secret.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseCreated {
    pub app: AppEntry,
    /// The generated password. `None` for an engine that takes no password, such as Redis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The fixed port of `127.0.0.1` that every deployment publishes the port on.
    pub host_port: u16,
    /// The user that the connection string names.
    pub user: String,
    /// The database that the connection string names.
    pub database: String,
}

/// One account of a database with its password: the root account, or the account of one
/// tenant of a shared server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseAccount {
    /// The tenant of the account. `None` for the root account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    pub user: String,
    pub password: String,
    /// The database of the account. Empty for an engine without databases, such as Redis.
    pub database: String,
    /// The prefix that the keys of a Redis tenant start with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
    /// The connection string on `127.0.0.1` of the r3v3rs3 server.
    pub url: String,
    /// The connection string for an app on the shared network of the target: the host name
    /// `r3v3rs3-<database id>` and the container port.
    #[serde(default)]
    pub internal_url: String,
}

/// The accounts of a database with their passwords. Only an Admin account reads them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseCredentials {
    /// The root account. Its user and password are empty for an engine without a password,
    /// such as Redis.
    pub root: DatabaseAccount,
    /// The accounts of the tenants of a shared server.
    pub tenants: Vec<DatabaseAccount>,
}

/// One tenant of a shared database server, without its password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabaseTenant {
    /// The name of the tenant: the name of its user and its database.
    pub name: String,
    /// The apps that connect as this tenant. Empty for a tenant whose apps left the server;
    /// its database stays until it is deleted.
    #[schema(value_type = Vec<String>)]
    pub apps: Vec<ShortId>,
}

/// The body that sets a new password for an account of a database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabasePasswordRequest {
    /// The tenant whose password changes. `None` changes the root password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// The new password of an account, shown once, and the apps that a new deployment gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DatabasePasswordReset {
    pub account: DatabaseAccount,
    /// The connected apps whose new deployment started with the new password.
    #[schema(value_type = Vec<String>)]
    pub redeployed: Vec<ShortId>,
    /// The connected apps whose new deployment did not start; they keep the old password
    /// until their next deployment.
    #[schema(value_type = Vec<String>)]
    pub failed: Vec<ShortId>,
}

/// The body that creates or replaces an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct AppRequest {
    #[schema(value_type = String, example = "shop")]
    pub name: AppName,
    /// The id of the target that runs the app.
    #[schema(value_type = String, example = "local")]
    pub target: ShortId,
    pub spec: AppSpec,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AppEntry {
    #[schema(value_type = String)]
    pub id: ShortId,
    #[schema(value_type = String)]
    pub name: AppName,
    #[schema(value_type = String)]
    pub target: ShortId,
    pub spec: AppSpec,
    /// Whether the app has a Git token. The admin API never returns the token.
    #[serde(default)]
    pub git_token_set: bool,
    /// Whether the app has a webhook secret, so that `POST /hooks/apps/{id}` deploys it. The
    /// admin API returns the secret only once, when it creates the secret.
    #[serde(default)]
    pub webhook_secret_set: bool,
    /// The webhook that the Git provider connection of the app installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook: Option<AppHook>,
    /// The image update status of the app, when checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<ImageUpdateStatus>,
    /// A newer version of this app is available in the app store catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_update: Option<CatalogUpdateStatus>,
    /// Whether an account stopped the app: its containers do not run, its domains answer 503,
    /// and automatic deployments and scheduled commands are skipped until it starts again.
    #[serde(default)]
    pub stopped: bool,
    /// Whether the saved settings of the containers or the saved environment variables differ
    /// from those of the running deployment, so they apply only at the next deployment. An app
    /// without a running deployment answers `false`.
    #[serde(default)]
    pub deploy_needed: bool,
    /// Whether the running deployment is a rollback. A deployment then ends the rollback: it
    /// runs the saved settings again.
    #[serde(default)]
    pub running_rollback: bool,
    /// The Unix time in milliseconds.
    pub created_at: u64,
    /// The Unix time in milliseconds.
    pub updated_at: u64,
}

/// The app store catalog update status of an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CatalogUpdateStatus {
    pub store_app_id: String,
    pub current_version: String,
    pub catalog_version: String,
}

/// The image update status of an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ImageUpdateStatus {
    /// Whether an update is available (either a newer tag or a newer digest for current tag).
    pub update_available: bool,
    /// The current image tag of the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tag: Option<String>,
    /// The newer tag found in registry, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_tag: Option<String>,
    /// The digest of the running deployment, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_digest: Option<String>,
    /// The remote digest of the latest tag or current tag in the registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_digest: Option<String>,
    /// The Unix time in milliseconds when the check was performed.
    pub checked_at: u64,
}

/// The webhook of an app at the Git provider of its connection. It sends the push events of the
/// repository to `POST /hooks/apps/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AppHook {
    #[schema(value_type = String)]
    pub connection: ShortId,
    /// The repository at the provider.
    #[schema(example = "owner/shop")]
    pub repository: String,
    /// Whether the provider holds the webhook.
    pub installed: bool,
    /// Why the last installation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The JSON of the API error of a failed installation, which a client shows in its own
    /// language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The Unix time in milliseconds of the last installation.
    pub updated_at: u64,
}

/// The access token that clones the private repository of a Git app.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GitTokenRequest {
    pub token: String,
}

/// The token stays out of debug output and logs.
impl std::fmt::Debug for GitTokenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitTokenRequest").finish_non_exhaustive()
    }
}

/// A new webhook secret of an app. The admin API returns it only in this response.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct WebhookSecret {
    /// The secret that signs the requests of the Git provider.
    pub secret: String,
}

/// The secret stays out of debug output and logs.
impl std::fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookSecret").finish_non_exhaustive()
    }
}

/// What a webhook request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookOutcome {
    /// The request started a deployment.
    Deployed,
    /// A deployment of the app was running, so a new deployment starts after it.
    Queued,
    /// An ephemeral preview environment deployment was created or updated for a pull request.
    PreviewDeployed,
    /// An ephemeral preview environment was deleted because the pull request was closed.
    PreviewDestroyed,
    /// The request was a ping, or an event or a branch that does not deploy the app.
    Ignored,
    /// The app is stopped, so the request deploys nothing until the app starts.
    SkippedStopped,
}

/// The response of a webhook request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HookResponse {
    pub outcome: HookOutcome,
    /// The deployment that the request started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentEntry>,
}

/// The container log of the running deployment of an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AppLog {
    /// The last lines of stdout and stderr. Empty when the app has no running deployment.
    pub log: String,
    /// Whether the app has a running deployment.
    pub running: bool,
}

/// The query of an app log request.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct AppLogQuery {
    /// The number of lines, from 1 to 1000. The default is 200.
    pub tail: Option<u32>,
    /// Optional service name to fetch logs from in a Compose app.
    pub service: Option<String>,
}

/// Status and health of one service container in a Compose application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ComposeServiceStatus {
    /// The service name from the Compose specification.
    pub service: String,
    /// The container name.
    pub container: String,
    /// The container state (e.g. "running", "exited").
    pub state: String,
    /// The container healthcheck status, if configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<ContainerHealth>,
    /// Exit code of the container if it exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
}

/// One entry of a directory inside a volume of an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct FileEntry {
    /// The name of the entry, without its directory.
    #[schema(value_type = String, example = "app.db")]
    pub name: String,
    /// The size of a file in bytes, and `0` for a directory.
    pub size: u64,
    /// Whether the entry is a directory.
    pub dir: bool,
}

/// The query of an app file request.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FilePathQuery {
    /// The absolute path of the file or directory inside the container, for example `/data/app.db`.
    pub path: String,
}

/// One environment variable of an app. The admin API does not return the value of a secret
/// variable. An update without a value keeps the current value of a secret variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct EnvEntry {
    #[schema(value_type = String, example = "DATABASE_URL")]
    pub key: EnvKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub secret: bool,
}

/// An environment variable group that can be shared across multiple apps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvGroup {
    pub id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<EnvEntry>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Summary of an environment variable group in list views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvGroupSummary {
    pub id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub variable_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Request to create or update an environment variable group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct EnvGroupSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<EnvEntry>,
}

impl EnvGroupSpec {
    pub fn validate(&self) -> Result<(), Error> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Error::InvalidEnvGroup {
                reason: "name cannot be empty".to_string(),
            });
        }
        let mut seen = std::collections::HashSet::new();
        for var in &self.variables {
            if !seen.insert(var.key.as_str()) {
                return Err(Error::InvalidEnvGroup {
                    reason: format!("duplicate key: {}", var.key.as_str()),
                });
            }
        }
        Ok(())
    }
}

/// A platform project that groups related applications and environments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Project {
    pub id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub environments: Vec<ProjectEnvironmentSummary>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Summary of a project in list views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectSummary {
    pub id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub environments_count: usize,
    pub apps_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Request to create or update a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct ProjectSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_environments: Vec<String>,
}

impl ProjectSpec {
    pub fn validate(&self) -> Result<(), Error> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Error::InvalidProject {
                reason: "name cannot be empty".to_string(),
            });
        }
        for env_name in &self.default_environments {
            if env_name.trim().is_empty() {
                return Err(Error::InvalidEnvironment {
                    reason: "environment name cannot be empty".to_string(),
                });
            }
        }
        Ok(())
    }
}

/// An environment under a project (e.g. production, staging, development) with its shared variables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectEnvironment {
    pub id: ShortId,
    pub project_id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<EnvEntry>,
    pub apps_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Summary of a project environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectEnvironmentSummary {
    pub id: ShortId,
    pub project_id: ShortId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub variable_count: usize,
    pub apps_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Request to create or update an environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl EnvironmentSpec {
    pub fn validate(&self) -> Result<(), Error> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Error::InvalidEnvironment {
                reason: "name cannot be empty".to_string(),
            });
        }
        Ok(())
    }
}

/// Request to replace the environment variables of a project environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, schemars::JsonSchema)]
pub struct EnvironmentEnvSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<EnvEntry>,
}

impl EnvironmentEnvSpec {
    pub fn validate(&self) -> Result<(), Error> {
        let mut seen = std::collections::HashSet::new();
        for var in &self.variables {
            if !seen.insert(var.key.as_str()) {
                return Err(Error::InvalidEnvironment {
                    reason: format!("duplicate key: {}", var.key.as_str()),
                });
            }
        }
        Ok(())
    }
}

/// Status of an environment variable when comparing two project environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnvDiffStatus {
    /// Key and value are identical in both environments.
    Identical,
    /// Both environments have the key, but values or secret flags differ.
    Different,
    /// Key exists in the source environment but is missing in the target environment.
    MissingInTarget,
    /// Key exists in the target environment but is missing in the source environment.
    MissingInSource,
}

/// A single compared variable between source and target environments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvDiffEntry {
    #[schema(value_type = String, example = "DATABASE_URL")]
    pub key: EnvKey,
    pub status: EnvDiffStatus,
    pub source_present: bool,
    pub target_present: bool,
    pub source_secret: bool,
    pub target_secret: bool,
    /// Source value if not secret; None if secret or not present in source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_value: Option<String>,
    /// Target value if not secret; None if secret or not present in target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_value: Option<String>,
}

/// Comparison report of environment variables between two environments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentDiffReport {
    pub project_id: ShortId,
    pub source_env_id: ShortId,
    pub source_env_name: String,
    pub target_env_id: ShortId,
    pub target_env_name: String,
    pub entries: Vec<EnvDiffEntry>,
    pub total_keys: usize,
    pub missing_in_target: usize,
    pub missing_in_source: usize,
    pub different_values: usize,
    pub identical: usize,
}

/// Mode of synchronization from source environment to target environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentSyncMode {
    /// Synchronize only keys present in source that are missing in target.
    #[default]
    SyncMissing,
    /// Replace all target variables with source variables (full clone).
    CloneAll,
    /// Synchronize only the specified list of keys from source to target.
    SelectedKeys,
}

/// Request to synchronize environment variables and secrets from source to target environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentSyncRequest {
    pub source_env_id: ShortId,
    pub target_env_id: ShortId,
    #[serde(default)]
    pub mode: EnvironmentSyncMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = [String])]
    pub keys: Vec<EnvKey>,
}

impl EnvironmentSyncRequest {
    pub fn validate(&self) -> Result<(), Error> {
        if self.source_env_id == self.target_env_id {
            return Err(Error::InvalidEnvironment {
                reason: "source and target environments must be different".to_string(),
            });
        }
        if self.mode == EnvironmentSyncMode::SelectedKeys && self.keys.is_empty() {
            return Err(Error::InvalidEnvironment {
                reason: "at least one key must be selected for synchronization".to_string(),
            });
        }
        Ok(())
    }
}

/// Result of synchronizing environment variables between environments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EnvironmentSyncReport {
    pub project_id: ShortId,
    pub source_env_id: ShortId,
    pub target_env_id: ShortId,
    pub target_env_name: String,
    pub synced_count: usize,
    #[schema(value_type = [String])]
    pub added_keys: Vec<EnvKey>,
    #[schema(value_type = [String])]
    pub updated_keys: Vec<EnvKey>,
    pub total_variables: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentStatus {
    Queued,
    PendingApproval,
    Building,
    Deploying,
    Running,
    /// A newer deployment of the app replaced this one.
    Superseded,
    Failed,
    Cancelled,
}

impl DeploymentStatus {
    pub fn is_unfinished(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::PendingApproval | Self::Building | Self::Deploying
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::PendingApproval => "pending_approval",
            Self::Building => "building",
            Self::Deploying => "deploying",
            Self::Running => "running",
            Self::Superseded => "superseded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentTrigger {
    Manual,
    Webhook,
    Rollback,
    Api,
    Auto,
}

impl DeploymentTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Webhook => "webhook",
            Self::Rollback => "rollback",
            Self::Api => "api",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DeploymentEntry {
    #[schema(value_type = String)]
    pub id: ShortId,
    #[schema(value_type = String)]
    pub app: ShortId,
    pub status: DeploymentStatus,
    pub trigger: DeploymentTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    /// The image digest that the deployment runs. A rollback starts this digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// The account that started the deployment.
    pub username: String,
    /// The Unix time in milliseconds.
    pub started_at: u64,
    /// The Unix time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    /// The reason of a failure, or a warning that starts with `warning:` on a deployment that
    /// did not fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn default_true() -> bool {
    true
}

/// A scheduled command configured for an app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AppScheduledCommand {
    #[schema(value_type = String)]
    pub id: ShortId,
    #[schema(value_type = String)]
    pub app_id: ShortId,
    pub name: String,
    #[serde(alias = "cron")]
    pub schedule: String,
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Request to create or update a scheduled command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ScheduledCommandRequest {
    pub name: String,
    #[serde(alias = "cron")]
    pub schedule: String,
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl ScheduledCommandRequest {
    pub fn validate(&self) -> Result<(), Error> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Error::InvalidScheduledCommand {
                reason: "name cannot be empty".to_string(),
            });
        }
        if name.len() > 100 {
            return Err(Error::InvalidScheduledCommand {
                reason: "name cannot exceed 100 characters".to_string(),
            });
        }
        let command = self.command.trim();
        if command.is_empty() {
            return Err(Error::InvalidScheduledCommand {
                reason: "command cannot be empty".to_string(),
            });
        }
        if command.len() > 8192 {
            return Err(Error::InvalidScheduledCommand {
                reason: "command cannot exceed 8192 characters".to_string(),
            });
        }
        validate_schedule_expression(self.schedule.trim())
    }
}

pub fn validate_schedule_expression(schedule: &str) -> Result<(), Error> {
    if schedule.is_empty() {
        return Err(Error::InvalidScheduledCommand {
            reason: "schedule cannot be empty".to_string(),
        });
    }
    if validate_daily_time(schedule) || validate_interval(schedule) || validate_cron_5(schedule) {
        Ok(())
    } else {
        Err(Error::InvalidScheduledCommand {
            reason: format!(
                "invalid schedule expression '{schedule}': expected HH:MM, interval (e.g. 15m, 1h, 1d), or 5-field cron"
            ),
        })
    }
}

fn validate_daily_time(schedule: &str) -> bool {
    let Some((hour_str, min_str)) = schedule.split_once(':') else {
        return false;
    };
    let (Ok(hour), Ok(min)) = (hour_str.parse::<u32>(), min_str.parse::<u32>()) else {
        return false;
    };
    hour < 24 && min < 60
}

fn validate_interval(schedule: &str) -> bool {
    let clean = schedule.strip_prefix("@every ").unwrap_or(schedule).trim();
    if matches!(clean, "@hourly" | "hourly" | "@daily" | "daily") {
        return true;
    }
    for (unit, min_val) in [('s', 10), ('m', 1), ('h', 1), ('d', 1)] {
        if let Some(num_str) = clean.strip_suffix(unit)
            && let Ok(num) = num_str.parse::<u64>()
        {
            return num >= min_val;
        }
    }
    false
}

fn validate_cron_part(part: &str, min: u32, max: u32) -> bool {
    if let Some((start_str, end_str)) = part.split_once('-') {
        let (Ok(s), Ok(e)) = (start_str.parse::<u32>(), end_str.parse::<u32>()) else {
            return false;
        };
        s >= min && e <= max && s <= e
    } else {
        let Ok(val) = part.parse::<u32>() else {
            return false;
        };
        val >= min && val <= max
    }
}

fn validate_cron_field(field: &str, min: u32, max: u32) -> bool {
    if field == "*" {
        return true;
    }
    if let Some(step_str) = field.strip_prefix("*/") {
        return step_str
            .parse::<u32>()
            .is_ok_and(|step| step > 0 && step <= max);
    }
    field
        .split(',')
        .all(|part| validate_cron_part(part, min, max))
}

fn validate_cron_5(schedule: &str) -> bool {
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    validate_cron_field(fields[0], 0, 59)
        && validate_cron_field(fields[1], 0, 23)
        && validate_cron_field(fields[2], 1, 31)
        && validate_cron_field(fields[3], 1, 12)
        && validate_cron_field(fields[4], 0, 7)
}

/// The result of running a scheduled command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ScheduledCommandRunResult {
    pub success: bool,
    pub status: String,
    pub output: String,
    pub duration_ms: u64,
}

/// A part of the app dashboard that the container runtime answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppDashboardSection {
    Services,
    Diagnostics,
    LogSize,
}

/// Unified dashboard summary of an application.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AppDashboardSummary {
    /// The parts that the container runtime did not answer. Such a part is empty in this
    /// summary, and the server log holds the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<AppDashboardSection>,
    pub app: AppEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_deployment: Option<DeploymentEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_deployment: Option<DeploymentEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ComposeServiceStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<AppResourceDiagnostics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<AppMetricsPoint>,
    pub logs_preview: String,
    /// Why `logs_preview` is empty when the container log could not be read in time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_seconds: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A monitor such as Healthchecks.io puts its token in the path or the query of the ping
    /// URL, and whoever holds it can send forged pings. An account that only reads the backup
    /// settings must get none of it, and no secret key or password either.
    #[test]
    fn the_shown_backup_settings_hold_no_heartbeat_token_and_no_secret() {
        let stored = BackupConfig {
            s3: Some(S3Config {
                secret_key: "s3-secret".into(),
                ..Default::default()
            }),
            sftp: Some(SftpConfig {
                password: "sftp-password".into(),
                key: "sftp-key".into(),
                ..Default::default()
            }),
            rsync: Some(RsyncConfig {
                password: "rsync-password".into(),
                ..Default::default()
            }),
            heartbeat_url: Some(
                "https://user:url-password@hc.example.com:8443/path-token?key=query-token#frag"
                    .into(),
            ),
            ..Default::default()
        };
        let shown = stored.clone().without_secrets();
        let json = serde_json::to_string(&shown).unwrap();
        let secrets = [
            "s3-secret",
            "sftp-password",
            "sftp-key",
            "rsync-password",
            "url-password",
            "path-token",
            "query-token",
            "frag",
        ];
        for secret in secrets {
            assert!(!json.contains(secret), "{secret} in {json}");
        }
        // The host stays, so an operator sees which monitor is set.
        assert_eq!(
            shown.heartbeat_url.as_deref(),
            Some("https://hc.example.com:8443/[REDACTED]")
        );

        // A value that is no URL can be a bare token.
        let bare = BackupConfig {
            heartbeat_url: Some("bare-token".into()),
            ..Default::default()
        };
        let shown = bare.without_secrets();
        assert_eq!(shown.heartbeat_url.as_deref(), Some("[REDACTED]"));
    }

    /// A client saves the settings that it read. The shown heartbeat URL must then give the
    /// stored one back, and only that one: the shown form of another host stays hidden, so the
    /// caller is told instead of a ping going to a URL that names no monitor.
    #[test]
    fn a_shown_heartbeat_url_gives_only_its_own_stored_url_back() {
        let stored = BackupConfig {
            heartbeat_url: Some("https://hc.example.com/path-token".into()),
            ..Default::default()
        };
        let mut same = stored.clone().without_secrets();
        same.keep_shown_heartbeat(&stored);
        assert_eq!(same.heartbeat_url, stored.heartbeat_url);
        assert!(!same.heartbeat_is_hidden());

        let mut other = BackupConfig {
            heartbeat_url: Some("https://evil.example/[REDACTED]".into()),
            ..Default::default()
        };
        other.keep_shown_heartbeat(&stored);
        assert_eq!(
            other.heartbeat_url.as_deref(),
            Some("https://evil.example/[REDACTED]")
        );
        assert!(other.heartbeat_is_hidden());

        let mut new = BackupConfig {
            heartbeat_url: Some("https://hc.example.com/new-token".into()),
            ..Default::default()
        };
        new.keep_shown_heartbeat(&stored);
        assert_eq!(
            new.heartbeat_url.as_deref(),
            Some("https://hc.example.com/new-token")
        );
        assert!(!new.heartbeat_is_hidden());
    }

    #[test]
    fn prune_intervals_read_hours_days_and_legacy_seconds() {
        let cases = [
            ("12h", 12 * 3600),
            ("24H", 24 * 3600),
            ("7days", 7 * 86_400),
            ("1day", 86_400),
            ("3d", 3 * 86_400),
            ("86400", 86_400),
        ];
        for (text, secs) in cases {
            assert_eq!(prune_interval_secs(text), Some(secs), "{text}");
        }
    }

    #[test]
    fn unreadable_or_zero_prune_intervals_are_refused() {
        for text in ["invalid", "", "0h", "0", "-1d", "h", "1w"] {
            assert_eq!(prune_interval_secs(text), None, "{text}");
        }
    }

    #[test]
    fn a_prune_policy_needs_a_threshold_inside_its_range() {
        let with = |threshold, interval: &str| PrunePolicy {
            disk_pressure_threshold: threshold,
            interval: interval.to_string(),
            ..PrunePolicy::default()
        };
        assert!(with(Some(10), "24h").validate().is_ok());
        assert!(with(Some(99), "7d").validate().is_ok());
        assert!(with(None, "24h").validate().is_ok());
        assert!(with(Some(0), "24h").validate().is_err());
        assert!(with(Some(100), "24h").validate().is_err());
        assert!(with(Some(85), "0h").validate().is_err());
    }

    /// Docker `json-file` log driver options: `max-size` is a positive whole number with an
    /// optional unit k, m or g, and `max-file` is a positive whole number. Docker refuses to
    /// create a container with any other value, so the policy must refuse it first.
    #[test]
    fn a_prune_policy_refuses_log_limits_that_docker_cannot_read() {
        let with = |size: Option<&str>, files: Option<&str>| PrunePolicy {
            container_log_max_size: size.map(str::to_string),
            container_log_max_file: files.map(str::to_string),
            ..PrunePolicy::default()
        };
        for size in ["50m", "10M", "1g", "512k", "1048576"] {
            assert!(with(Some(size), Some("3")).validate().is_ok(), "{size}");
        }
        assert!(with(None, None).validate().is_ok());
        for size in [
            "50x", "", "m", "0", "0m", "-1m", "1.5m", "50mm", "50 m", "5m; rm",
        ] {
            assert!(with(Some(size), Some("3")).validate().is_err(), "{size}");
        }
        for files in ["0", "", "abc", "-1", "1.5", "3 "] {
            assert!(
                with(Some("50m"), Some(files)).validate().is_err(),
                "{files}"
            );
        }
    }

    fn spec(value: serde_json::Value) -> Result<AppSpec, String> {
        let spec: AppSpec = serde_json::from_value(value).map_err(|err| err.to_string())?;
        spec.validate().map_err(|err| err.to_string())?;
        Ok(spec)
    }

    /// Installs a one-engine catalog for the tests that validate a database spec.
    fn install_test_engines() {
        let info = EngineInfo {
            engine: "postgres".to_string(),
            label: "PostgreSQL".to_string(),
            versions: vec![
                "postgres:17-alpine".to_string(),
                "postgres:18-alpine".to_string(),
            ],
            container_port: 5432,
            password_env: "POSTGRES_PASSWORD".to_string(),
            user: "postgres".to_string(),
            default_db: "postgres".to_string(),
            url_scheme: "postgres".to_string(),
            env_prefix: "POSTGRES".to_string(),
            url_database: true,
            data_path: "/var/lib/postgresql/data".to_string(),
            version_data_paths: BTreeMap::from([(
                "postgres:18-alpine".to_string(),
                "/var/lib/postgresql".to_string(),
            )]),
        };
        install_engines(EnginesCatalog {
            version: 1,
            updated_at: 1,
            engines: vec![info],
        });
    }

    #[test]
    fn the_engine_catalog_names_the_newer_version_of_a_database() {
        let info = EngineInfo {
            engine: "postgres".to_string(),
            label: "PostgreSQL".to_string(),
            versions: vec![
                "postgres:17-alpine".to_string(),
                "postgres:18-alpine".to_string(),
            ],
            container_port: 5432,
            password_env: String::new(),
            user: String::new(),
            default_db: String::new(),
            url_scheme: String::new(),
            env_prefix: String::new(),
            url_database: false,
            data_path: String::new(),
            version_data_paths: BTreeMap::new(),
        };
        assert_eq!(
            info.newer_version("postgres:17-alpine"),
            Some("postgres:18-alpine")
        );
        assert_eq!(info.newer_version("postgres:18-alpine"), None);
        assert_eq!(info.newer_version("postgres:16-alpine"), None);
    }

    fn database_spec(image: &str) -> AppSpec {
        serde_json::from_value(json!({
            "source": {"type": "image", "image": image},
            "port": 5432,
            "database": "postgres",
        }))
        .unwrap()
    }

    /// The requirement: compression is on by default, so an app saved before the field existed
    /// compresses after an upgrade, and an app that turned it off stays off after a reload.
    #[test]
    fn an_app_compresses_unless_it_turned_compression_off() {
        let saved = serde_json::from_value::<AppSpec>(json!({
            "source": {"type": "image", "image": "nginx:1.27"},
            "port": 80,
        }))
        .unwrap();
        assert!(saved.compression);
        let off = AppSpec {
            compression: false,
            ..saved
        };
        let stored = serde_json::to_value(&off).unwrap();
        assert_eq!(stored["compression"], json!(false));
        let reloaded: AppSpec = serde_json::from_value(stored).unwrap();
        assert!(!reloaded.compression);
    }

    /// The requirement: the request timeout of an app is the text form of a duration, as the
    /// timeouts of a proxy are. A spec without it keeps the proxy default, `0s` stays zero (no
    /// limit) through a save and a reload, and an empty, malformed, negative or oversized value
    /// is refused instead of read as a default. The JSON schema that MCP clients read names a
    /// text value.
    #[test]
    fn the_request_timeout_of_an_app_is_the_text_form_of_a_duration() {
        let read = |timeout: serde_json::Value| {
            serde_json::from_value::<AppSpec>(json!({
                "source": {"type": "image", "image": "nginx:1.27"},
                "port": 80,
                "request_timeout": timeout,
            }))
        };
        let saved = serde_json::from_value::<AppSpec>(json!({
            "source": {"type": "image", "image": "nginx:1.27"},
            "port": 80,
        }))
        .unwrap();
        assert_eq!(saved.request_timeout, None);
        assert!(serde_json::to_value(&saved).unwrap()["request_timeout"].is_null());
        assert_eq!(
            read(json!("5m")).unwrap().request_timeout,
            Some(Duration::from_secs(300))
        );
        let stored = serde_json::to_value(read(json!("0s")).unwrap()).unwrap();
        assert_eq!(stored["request_timeout"], json!("0s"));
        let reloaded: AppSpec = serde_json::from_value(stored).unwrap();
        assert_eq!(reloaded.request_timeout, Some(Duration::ZERO));
        for invalid in ["", "soon", "-1s", "600000000000y"] {
            assert!(read(json!(invalid)).is_err(), "{invalid:?}");
        }
        let schema = serde_json::to_value(schemars::schema_for!(AppSpec)).unwrap();
        let types = &schema["properties"]["request_timeout"]["type"];
        assert!(
            types
                .as_array()
                .is_some_and(|t| t.contains(&json!("string"))),
            "{schema}"
        );
    }

    #[test]
    fn a_database_mounts_the_data_directory_of_its_image_tag() {
        install_test_engines();
        let info = |image: &str| app_engine_info(&database_spec(image)).unwrap().data_path;
        // postgres:18 refuses to start on a volume at the directory of postgres:17.
        assert_eq!(info("postgres:18-alpine"), "/var/lib/postgresql");
        // postgres:17 declares this directory as its own volume, so data under any other
        // mount would land in an anonymous volume and be lost on the next deployment.
        assert_eq!(info("postgres:17-alpine"), "/var/lib/postgresql/data");
    }

    #[test]
    fn an_app_that_is_not_a_database_has_no_engine() {
        install_test_engines();
        let mut spec = database_spec("postgres:18-alpine");
        spec.database = None;
        assert!(app_engine_info(&spec).is_none());
    }

    /// An official Docker Hub image has the same content under `docker.io/library/`, its
    /// short `library/` form and the Docker Hub mirror of Google (`mirror.gcr.io/library/`),
    /// so each name mounts the data directory of the catalog tag. An image of another
    /// repository with the same last name is a different image and keeps the default.
    #[test]
    fn an_official_image_under_a_registry_prefix_gets_its_version_path() {
        let info: EngineInfo = serde_json::from_value(json!({
            "engine": "postgres", "label": "PostgreSQL", "versions": ["postgres:18-alpine"],
            "container_port": 5432, "password_env": "", "user": "", "default_db": "",
            "url_scheme": "postgres", "env_prefix": "POSTGRES", "url_database": true,
            "data_path": "/var/lib/postgresql/data",
            "version_data_paths": {"postgres:18-alpine": "/var/lib/postgresql"},
        }))
        .unwrap();
        for image in [
            "postgres:18-alpine",
            "library/postgres:18-alpine",
            "docker.io/library/postgres:18-alpine",
            "mirror.gcr.io/library/postgres:18-alpine",
        ] {
            assert_eq!(info.data_path_for(image), "/var/lib/postgresql", "{image}");
        }
        assert_eq!(
            info.data_path_for("example.com/team/postgres:18-alpine"),
            "/var/lib/postgresql/data"
        );
    }

    #[test]
    fn a_catalog_without_version_paths_still_parses() {
        let info: EngineInfo = serde_json::from_value(json!({
            "engine": "redis", "label": "Redis", "versions": ["redis:8-alpine"],
            "container_port": 6379, "password_env": "", "user": "", "default_db": "",
            "url_scheme": "redis", "env_prefix": "REDIS", "url_database": false,
            "data_path": "/data",
        }))
        .unwrap();
        assert_eq!(info.data_path_for("redis:8-alpine"), "/data");
        assert!(
            !serde_json::to_string(&info)
                .unwrap()
                .contains("version_data_paths")
        );
    }

    #[test]
    fn a_spec_with_an_image_and_a_port_is_valid() {
        let parsed = spec(json!({
            "source": {"type": "image", "image": "nginx:1.27"},
            "port": 80,
            "domains": ["shop.example.com"],
            "health_check_path": "/healthz",
            "volumes": [{"volume": "shop-data", "target": "/data"}],
        }))
        .unwrap();
        assert_eq!(parsed.restart, RestartPolicy::UnlessStopped);
        assert_eq!(parsed.limits, ResourceLimits::default());
    }

    #[test]
    fn a_spec_rejects_what_a_deployment_cannot_serve() {
        let base = || json!({"source": {"type": "image", "image": "nginx"}, "port": 80});
        let cases = [
            ("port", json!(0)),
            ("domains", json!(["*.example.com"])),
            ("domains", json!(["192.0.2.1"])),
            ("domains", json!(["a.example.com", "A.example.com"])),
            ("health_check_path", json!("healthz")),
            ("health_check_path", json!("/a b")),
            (
                "volumes",
                json!([
                    {"volume": "a", "target": "/data"},
                    {"volume": "b", "target": "/data"},
                ]),
            ),
        ];
        for (field, value) in cases {
            let mut input = base();
            input[field] = value.clone();
            assert!(spec(input).is_err(), "{field}: {value}");
        }
        let mut unsafe_image = base();
        unsafe_image["source"]["image"] = json!("nginx --privileged");
        assert!(spec(unsafe_image).is_err());
    }

    #[test]
    fn a_database_spec_takes_a_host_port_and_no_domains() {
        install_test_engines();
        let parsed = spec(json!({
            "source": {"type": "image", "image": "postgres:17-alpine"},
            "port": 5432,
            "host_port": 15432,
            "database": "postgres",
            "volumes": [{"volume": "db-data", "target": "/var/lib/postgresql/data"}],
        }))
        .unwrap();
        assert_eq!(parsed.host_port, Some(15432));
        assert_eq!(parsed.database, Some("postgres".to_string()));
    }

    #[test]
    fn a_database_spec_rejects_what_a_database_cannot_be() {
        install_test_engines();
        let base = || {
            json!({
                "source": {"type": "image", "image": "postgres:17-alpine"},
                "port": 5432,
                "database": "postgres",
            })
        };
        let mut with_domain = base();
        with_domain["domains"] = json!(["db.example.com"]);
        assert!(spec(with_domain).is_err());
        let with_git = json!({
            "source": {"type": "git", "repository": "https://example.com/a.git"},
            "port": 5432,
            "database": "postgres",
        });
        assert!(spec(with_git).is_err());
    }

    #[test]
    fn a_git_source_gets_the_default_branch_and_paths() {
        let parsed = spec(json!({
            "source": {"type": "git", "repository": "https://github.com/owner/shop.git"},
            "port": 8080,
        }))
        .unwrap();
        let AppSource::Git {
            branch,
            context,
            dockerfile,
            ..
        } = parsed.source
        else {
            panic!("a git source");
        };
        assert_eq!(
            (branch.as_str(), context.as_str(), dockerfile.as_str()),
            ("main", ".", "Dockerfile")
        );
        for (field, value) in [
            ("repository", "http://github.com/owner/shop"),
            ("branch", "--upload-pack=x"),
            ("context", "../outside"),
            ("dockerfile", "/etc/passwd"),
        ] {
            let mut source = json!({"type": "git", "repository": "https://example.com/a.git"});
            source[field] = json!(value);
            assert!(
                spec(json!({"source": source, "port": 80})).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn a_compose_source_names_its_service_and_leaves_the_rest_to_the_file() {
        let source = json!({
            "type": "compose",
            "repository": "https://github.com/owner/shop.git",
            "service": "web",
        });
        let parsed = spec(json!({"source": source, "port": 80})).unwrap();
        let AppSource::Compose {
            branch,
            file,
            service,
            ..
        } = parsed.source
        else {
            panic!("a compose source");
        };
        assert_eq!((branch.as_str(), service.as_str()), ("main", "web"));
        assert!(file.is_none());

        let mut without_service = source.clone();
        without_service.as_object_mut().unwrap().remove("service");
        assert!(spec(json!({"source": without_service, "port": 80})).is_err());
        for (field, value) in [
            ("volumes", json!([{"volume": "data", "target": "/data"}])),
            ("restart", json!("always")),
            ("limits", json!({"memory_bytes": 1024})),
        ] {
            let mut input = json!({"source": source, "port": 80});
            input[field] = value;
            assert!(spec(input).is_err(), "{field}");
        }
    }

    #[test]
    fn inline_compose_yaml_validation_and_parsing() {
        let valid_yaml =
            "services:\n  web:\n    image: nginx:latest\n  redis:\n    image: redis:alpine\n";
        let services = parse_compose_services(valid_yaml).unwrap();
        assert_eq!(services, vec!["web", "redis"]);

        let spec_json = json!({
            "source": {
                "type": "compose",
                "service": "web",
                "compose_yaml": valid_yaml,
            },
            "port": 80,
        });
        assert!(spec(spec_json).is_ok());

        let invalid_syntax = "services:\n  web: image: broken";
        assert!(parse_compose_services(invalid_syntax).is_err());

        let mismatch_service = json!({
            "source": {
                "type": "compose",
                "service": "nonexistent",
                "compose_yaml": valid_yaml,
            },
            "port": 80,
        });
        assert!(spec(mismatch_service).is_err());
    }

    #[test]
    fn install_rejects_a_catalog_that_cannot_be_served() {
        let info = |engine: &str| EngineInfo {
            engine: engine.to_string(),
            label: "X".to_string(),
            versions: vec!["x:1".to_string()],
            container_port: 1,
            password_env: String::new(),
            user: String::new(),
            default_db: String::new(),
            url_scheme: "x".to_string(),
            env_prefix: "X".to_string(),
            url_database: false,
            data_path: "/data".to_string(),
            version_data_paths: BTreeMap::new(),
        };
        let catalog = |engines: Vec<EngineInfo>| EnginesCatalog {
            version: 1,
            updated_at: 1,
            engines,
        };
        assert!(!install_engines(catalog(Vec::new())));
        assert!(!install_engines(catalog(vec![info("")])));
        assert!(!install_engines(catalog(vec![info("Postgres")])));
        assert!(!install_engines(catalog(vec![info("pg"), info("pg")])));
    }

    #[test]
    fn a_secret_env_entry_omits_its_value() {
        let entry = EnvEntry {
            key: "TOKEN".parse().unwrap(),
            value: None,
            secret: true,
        };
        assert_eq!(
            serde_json::to_value(&entry).unwrap(),
            json!({"key": "TOKEN", "secret": true})
        );
    }

    #[test]
    fn deploy_window_validation_and_check() {
        assert!(validate_deploy_window("22:00-04:00").is_ok());
        assert!(validate_deploy_window("09:00-17:00").is_ok());
        assert!(validate_deploy_window("invalid").is_err());
        assert!(validate_deploy_window("25:00-04:00").is_err());
        assert!(validate_deploy_window("22:00-04:65").is_err());

        // Overnight window: 22:00 to 04:00
        assert!(is_within_deploy_window("22:00-04:00", 23, 0));
        assert!(is_within_deploy_window("22:00-04:00", 2, 30));
        assert!(is_within_deploy_window("22:00-04:00", 22, 0));
        assert!(!is_within_deploy_window("22:00-04:00", 4, 0));
        assert!(!is_within_deploy_window("22:00-04:00", 12, 0));

        // Daytime window: 09:00 to 17:00
        assert!(is_within_deploy_window("09:00-17:00", 9, 0));
        assert!(is_within_deploy_window("09:00-17:00", 12, 0));
        assert!(!is_within_deploy_window("09:00-17:00", 8, 59));
        assert!(!is_within_deploy_window("09:00-17:00", 17, 0));
    }

    /// A watch path names a file or directory inside the repository. A path that leaves the
    /// repository (`..`, absolute) or an image app, which has no repository push, is refused.
    #[test]
    fn watch_paths_accept_only_relative_repository_paths_of_git_apps() {
        let git = |paths: serde_json::Value| {
            spec(json!({
                "source": {"type": "git", "repository": "https://github.com/owner/shop.git"},
                "port": 8080,
                "watch_paths": paths,
            }))
        };
        assert!(git(json!(["turn/", "Dockerfile", "a/b.txt"])).is_ok());
        for bad in ["", "/etc", "../x", "a/../b", "a//b", "./a", "a\\b", "a\nb"] {
            assert!(git(json!([bad])).is_err(), "{bad:?}");
        }
        assert!(git(json!(["a".repeat(257)])).is_err());
        let many: Vec<String> = (0..=MAX_WATCH_PATHS).map(|i| format!("d{i}")).collect();
        assert!(git(json!(many)).is_err());
        let image = spec(json!({
            "source": {"type": "image", "image": "nginx:1.27"},
            "port": 80,
            "watch_paths": ["src/"],
        }));
        assert!(image.is_err());
    }

    /// Host ports open holes in the host firewall, so a malformed entry or an oversized list
    /// is refused before it reaches the nft script.
    #[test]
    fn host_ports_accept_only_valid_ports_up_to_the_limit() {
        let app = |ports: serde_json::Value| {
            spec(json!({
                "source": {"type": "image", "image": "coturn/coturn:4"},
                "port": 3478,
                "host_ports": ports,
            }))
        };
        let parsed = app(json!(["udp/3478", "udp/49160-49240", "tcp/5349"])).unwrap();
        assert_eq!(parsed.host_ports.len(), 3);
        for bad in ["udp/0", "udp/3478-", "sctp/1", "udp/9-1", ""] {
            assert!(app(json!([bad])).is_err(), "{bad:?}");
        }
        let many: Vec<String> = (1..=MAX_HOST_PORTS + 1)
            .map(|p| format!("udp/{p}"))
            .collect();
        assert!(app(json!(many)).is_err());
    }

    /// A watched directory covers every file below it, and nothing outside it whose name only
    /// starts the same way.
    #[test]
    fn a_watched_directory_covers_the_files_below_it() {
        let watched = vec![
            "turn".to_string(),
            "api/".to_string(),
            "Dockerfile".to_string(),
        ];
        assert!(is_watched(&watched, "turn/turnserver.conf"));
        assert!(is_watched(&watched, "turn"));
        assert!(is_watched(&watched, "api/src/main.rs"));
        assert!(is_watched(&watched, "Dockerfile"));
        assert!(!is_watched(&watched, "turnkey/a"));
        assert!(!is_watched(&watched, "apiary/a"));
        assert!(!is_watched(&watched, "web/Dockerfile"));
        assert!(!is_watched(&watched, "README.md"));
    }

    #[test]
    fn tag_pattern_validation_and_matching() {
        assert!(validate_tag_pattern("v*").is_ok());
        assert!(validate_tag_pattern("release-*").is_ok());
        assert!(validate_tag_pattern("*").is_ok());
        assert!(validate_tag_pattern("v1.2.3").is_ok());
        assert!(validate_tag_pattern("").is_err());
        assert!(validate_tag_pattern("v 1.0").is_err());
        assert!(validate_tag_pattern("v$1").is_err());

        assert!(matches_tag_pattern("v*", "v1.0.0"));
        assert!(matches_tag_pattern("v*", "v"));
        assert!(!matches_tag_pattern("v*", "1.0.0"));
        assert!(matches_tag_pattern("*", "anything"));
        assert!(matches_tag_pattern("release-*", "release-2026.1"));
        assert!(!matches_tag_pattern("release-*", "rel-2026.1"));
        assert!(matches_tag_pattern("*-prod", "v1.0-prod"));
        assert!(!matches_tag_pattern("*-prod", "v1.0-dev"));
        assert!(matches_tag_pattern("v?.*", "v1.2"));
        assert!(!matches_tag_pattern("v?.*", "v10.2"));
        assert!(matches_tag_pattern("v1.0", "v1.0"));
        assert!(!matches_tag_pattern("v1.0", "v1.0.1"));
    }

    #[test]
    fn replica_targets_validation_and_resolution() {
        let primary: ShortId = "fzn-txd".parse().unwrap();
        let target2: ShortId = "abc-123".parse().unwrap();

        // Default targets resolution
        let s = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"]
        }))
        .unwrap();
        assert_eq!(s.targets_or_default(primary), vec![primary]);

        // Explicit multiple targets
        let s2 = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "targets": ["fzn-txd", "abc-123"],
            "load_balancing": "round_robin"
        }))
        .unwrap();
        assert_eq!(s2.targets_or_default(primary), vec![primary, target2]);
        assert_eq!(s2.load_balancing, Some(LoadBalancing::RoundRobin));

        // Rejects duplicates
        assert!(
            spec(json!({
                "source": {"type": "image", "image": "nginx:alpine"},
                "port": 80,
                "domains": ["app.example.com"],
                "targets": ["fzn-txd", "fzn-txd"]
            }))
            .is_err()
        );

        // Rejects replica targets on databases
        assert!(
            spec(json!({
                "source": {"type": "image", "image": "postgres:16"},
                "port": 5432,
                "database": "postgres",
                "targets": ["fzn-txd", "abc-123"]
            }))
            .is_err()
        );
    }

    #[test]
    fn alert_rules_validation() {
        let valid = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "alert_rules": {
                "cpu_percent": 80,
                "memory_bytes": 524288000,
                "memory_percent": 90
            }
        }));
        assert!(valid.is_ok());

        let invalid_cpu = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "alert_rules": {
                "cpu_percent": 0
            }
        }));
        assert!(invalid_cpu.is_err());

        let invalid_mem = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "alert_rules": {
                "memory_percent": 150
            }
        }));
        assert!(invalid_mem.is_err());
    }

    #[test]
    fn node_alert_rules_validation() {
        let default_rules = NodeAlertRules::default();
        assert!(default_rules.enabled);
        assert_eq!(default_rules.min_free_disk_percent, Some(10));
        assert_eq!(default_rules.bandwidth_spike_bytes_per_sec, None);
        assert_eq!(default_rules.max_fd_ratio_percent, Some(80));
        assert_eq!(default_rules.max_time_wait_sockets, None);
        assert!(default_rules.validate().is_ok());

        let custom = NodeAlertRules {
            enabled: true,
            min_free_disk_percent: Some(15),
            bandwidth_spike_bytes_per_sec: Some(104_857_600),
            max_fd_ratio_percent: Some(75),
            max_time_wait_sockets: Some(5000),
        };
        assert!(custom.validate().is_ok());

        let invalid_disk = NodeAlertRules {
            enabled: true,
            min_free_disk_percent: Some(95),
            bandwidth_spike_bytes_per_sec: None,
            max_fd_ratio_percent: None,
            max_time_wait_sockets: None,
        };
        assert!(invalid_disk.validate().is_err());

        let zero_bw = NodeAlertRules {
            enabled: true,
            min_free_disk_percent: None,
            bandwidth_spike_bytes_per_sec: Some(0),
            max_fd_ratio_percent: None,
            max_time_wait_sockets: None,
        };
        assert!(zero_bw.validate().is_err());

        let invalid_fd = NodeAlertRules {
            enabled: true,
            min_free_disk_percent: None,
            bandwidth_spike_bytes_per_sec: None,
            max_fd_ratio_percent: Some(105),
            max_time_wait_sockets: None,
        };
        assert!(invalid_fd.validate().is_err());

        let zero_tw = NodeAlertRules {
            enabled: true,
            min_free_disk_percent: None,
            bandwidth_spike_bytes_per_sec: None,
            max_fd_ratio_percent: None,
            max_time_wait_sockets: Some(0),
        };
        assert!(zero_tw.validate().is_err());
    }

    #[test]
    fn parse_env_file_parses_values_comments_and_exports() {
        let content = r#"
# Comment line
DATABASE_URL=postgres://user:pass@localhost:5432/db
PORT=3000 # inline comment
export SECRET_KEY="super secret value"
SINGLE_QUOTED='another-secret'
EMPTY_VAL=
"#;
        let vars = parse_env_file(content);
        assert_eq!(vars.len(), 5);
        assert_eq!(vars[0].0.as_str(), "DATABASE_URL");
        assert_eq!(vars[0].1, "postgres://user:pass@localhost:5432/db");
        assert_eq!(vars[1].0.as_str(), "PORT");
        assert_eq!(vars[1].1, "3000");
        assert_eq!(vars[2].0.as_str(), "SECRET_KEY");
        assert_eq!(vars[2].1, "super secret value");
        assert_eq!(vars[3].0.as_str(), "SINGLE_QUOTED");
        assert_eq!(vars[3].1, "another-secret");
        assert_eq!(vars[4].0.as_str(), "EMPTY_VAL");
        assert_eq!(vars[4].1, "");
    }

    /// The `.env` syntax of Docker Compose: an inline comment follows a space or a closing quote,
    /// a `#` inside quotes or inside a word belongs to the value, double quotes know escapes and
    /// single quotes are literal.
    #[test]
    fn a_quoted_env_value_can_have_an_inline_comment() {
        for (line, value) in [
            (
                r#"A="postgres://u:p@host/db" # production"#,
                "postgres://u:p@host/db",
            ),
            ("A=\"value\"# comment", "value"),
            ("A='value' # it's a comment", "value"),
            (r#"A="value" # say "hi""#, "value"),
            (r#"A="a # b" # comment"#, "a # b"),
            (r#"A="say \"hi\" # now" # comment"#, r#"say "hi" # now"#),
            (r#"A="line 1\nline 2""#, "line 1\nline 2"),
            (r#"A="C:\\data""#, r"C:\data"),
            (r"A='line 1\nline 2'", r"line 1\nline 2"),
            ("A=pass#word", "pass#word"),
            ("A=#ff0000", "#ff0000"),
            ("A= # only a comment", ""),
            ("A=value\t# comment", "value"),
            (r#"A="" # empty"#, ""),
            (r#"A=""#, "\""),
        ] {
            let vars = parse_env_file(line);
            assert_eq!(vars.len(), 1, "{line}");
            assert_eq!(vars[0].1, value, "{line}");
        }
    }

    #[test]
    fn git_config_validation() {
        // Image source requires repository
        let invalid_image = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "git_config": {
                "path": ".env"
            }
        }));
        assert!(invalid_image.is_err());

        // Image source with repository is valid
        let valid_image = spec(json!({
            "source": {"type": "image", "image": "nginx:alpine"},
            "port": 80,
            "domains": ["app.example.com"],
            "git_config": {
                "repository": "https://github.com/example/config.git",
                "path": ".env"
            }
        }));
        assert!(valid_image.is_ok());

        // Git source without explicit repository inherits app repository
        let valid_git = spec(json!({
            "source": {
                "type": "git",
                "repository": "https://github.com/example/app.git",
                "branch": "main"
            },
            "port": 80,
            "domains": ["app.example.com"],
            "git_config": {
                "path": "config/production.env"
            }
        }));
        assert!(valid_git.is_ok());
    }

    #[test]
    fn env_group_validation() {
        let empty_name = EnvGroupSpec {
            name: "   ".to_string(),
            description: None,
            variables: Vec::new(),
        };
        assert!(empty_name.validate().is_err());

        let duplicate_key = EnvGroupSpec {
            name: "Shared".to_string(),
            description: None,
            variables: vec![
                EnvEntry {
                    key: "KEY".parse().unwrap(),
                    value: Some("1".to_string()),
                    secret: false,
                },
                EnvEntry {
                    key: "KEY".parse().unwrap(),
                    value: Some("2".to_string()),
                    secret: false,
                },
            ],
        };
        assert!(duplicate_key.validate().is_err());

        let valid = EnvGroupSpec {
            name: "Production Shared".to_string(),
            description: Some("Common secrets".to_string()),
            variables: vec![
                EnvEntry {
                    key: "KEY1".parse().unwrap(),
                    value: Some("val1".to_string()),
                    secret: false,
                },
                EnvEntry {
                    key: "KEY2".parse().unwrap(),
                    value: None,
                    secret: true,
                },
            ],
        };
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn project_and_environment_validation() {
        let empty_project = ProjectSpec {
            name: "  ".to_string(),
            description: None,
            default_environments: vec!["production".to_string()],
        };
        assert!(empty_project.validate().is_err());

        let invalid_env_name = ProjectSpec {
            name: "Shop".to_string(),
            description: None,
            default_environments: vec!["   ".to_string()],
        };
        assert!(invalid_env_name.validate().is_err());

        let valid_project = ProjectSpec {
            name: "E-Commerce".to_string(),
            description: Some("Storefront and APIs".to_string()),
            default_environments: vec!["production".to_string(), "staging".to_string()],
        };
        assert!(valid_project.validate().is_ok());

        let empty_env = EnvironmentSpec {
            name: " ".to_string(),
            description: None,
        };
        assert!(empty_env.validate().is_err());

        let valid_env = EnvironmentSpec {
            name: "production".to_string(),
            description: Some("Live traffic".to_string()),
        };
        assert!(valid_env.validate().is_ok());

        let dup_env_vars = EnvironmentEnvSpec {
            variables: vec![
                EnvEntry {
                    key: "DB_PORT".parse().unwrap(),
                    value: Some("5432".to_string()),
                    secret: false,
                },
                EnvEntry {
                    key: "DB_PORT".parse().unwrap(),
                    value: Some("5433".to_string()),
                    secret: false,
                },
            ],
        };
        assert!(dup_env_vars.validate().is_err());

        // Cross-environment sync request validation
        let same_env_sync = EnvironmentSyncRequest {
            source_env_id: "env-1".parse().unwrap(),
            target_env_id: "env-1".parse().unwrap(),
            mode: EnvironmentSyncMode::SyncMissing,
            keys: Vec::new(),
        };
        assert!(same_env_sync.validate().is_err());

        let empty_keys_sync = EnvironmentSyncRequest {
            source_env_id: "env-1".parse().unwrap(),
            target_env_id: "env-2".parse().unwrap(),
            mode: EnvironmentSyncMode::SelectedKeys,
            keys: Vec::new(),
        };
        assert!(empty_keys_sync.validate().is_err());

        let valid_sync = EnvironmentSyncRequest {
            source_env_id: "env-1".parse().unwrap(),
            target_env_id: "env-2".parse().unwrap(),
            mode: EnvironmentSyncMode::SyncMissing,
            keys: Vec::new(),
        };
        assert!(valid_sync.validate().is_ok());

        let valid_selected = EnvironmentSyncRequest {
            source_env_id: "env-1".parse().unwrap(),
            target_env_id: "env-2".parse().unwrap(),
            mode: EnvironmentSyncMode::SelectedKeys,
            keys: vec!["DB_HOST".parse().unwrap()],
        };
        assert!(valid_selected.validate().is_ok());
    }

    #[test]
    fn app_dashboard_summary_serde() {
        let entry = AppEntry {
            id: "app-123".parse().unwrap(),
            name: "web-app".parse().unwrap(),
            target: "local".parse().unwrap(),
            spec: spec(json!({
                "source": {"type": "image", "image": "nginx:alpine"},
                "port": 80,
                "domains": ["example.com"],
            }))
            .unwrap(),
            git_token_set: false,
            webhook_secret_set: false,
            hook: None,
            update: None,
            catalog_update: None,
            stopped: false,
            deploy_needed: false,
            running_rollback: false,
            created_at: 1000,
            updated_at: 1000,
        };
        let summary = AppDashboardSummary {
            unavailable: Vec::new(),
            app: entry,
            latest_deployment: None,
            running_deployment: None,
            services: Vec::new(),
            diagnostics: None,
            metrics: Vec::new(),
            logs_preview: "ready to serve\n".to_string(),
            logs_error: None,
            log_size_bytes: Some(1024),
            uptime_seconds: Some(3600),
        };
        let val = serde_json::to_value(&summary).unwrap();
        assert_eq!(val["logs_preview"], "ready to serve\n");
        assert_eq!(val["uptime_seconds"], 3600);
        let back: AppDashboardSummary = serde_json::from_value(val).unwrap();
        assert_eq!(back.app.name.as_str(), "web-app");
    }

    #[test]
    fn test_deserialize_dashboard_summary_from_real_server() {
        let raw = r#"{"app":{"id":"hrs-tdv","name":"web-app","target":"local","spec":{"source":{"type":"git","repository":"https://git.example.com/acme/web-app.git","branch":"main","context":".","dockerfile":"Dockerfile","connection":"wrb-wrv"},"port":3000,"domains":["app.example.com"],"health_check_path":"/","volumes":[],"restart":"unless-stopped","limits":{},"auto_deploy":false,"require_approval":false},"git_token_set":false,"webhook_secret_set":true,"hook":{"connection":"wrb-wrv","repository":"acme/web-app","installed":true,"updated_at":1792063885616},"created_at":1792006338202,"updated_at":1792064271851},"latest_deployment":{"id":"flr-rnq","app":"hrs-tdv","status":"running","trigger":"webhook","commit_sha":"e03406e9e3ce7a32308617e579b591c3026c17eb","image_digest":"sha256:5325836377a32b8c8c95e5adadd14b97d64d9eb56974ff5de92da2f1f3546140","username":"webhook","started_at":1792089442195,"finished_at":1792089445489},"running_deployment":{"id":"flr-rnq","app":"hrs-tdv","status":"running","trigger":"webhook","commit_sha":"e03406e9e3ce7a32308617e579b591c3026c17eb","image_digest":"sha256:5325836377a32b8c8c95e5adadd14b97d64d9eb56974ff5de92da2f1f3546140","username":"webhook","started_at":1792089442195,"finished_at":1792089445489},"diagnostics":{"app_id":"hrs-tdv","app_name":"web-app","running":true,"status":"healthy","cpu_percent":0.0036278521208588745,"cpu_throttled_percent":0.0,"cpu_throttled_periods":0,"cpu_total_periods":0,"cpu_throttled_time_ms":0,"memory_bytes":28413952,"memory_limit":1003077632,"memory_percent":2.832677261813371,"memory_fail_count":0,"oom_killed":false,"exit_code":0,"recommendation":null},"metrics":[{"ts":1792952329691,"running":true,"health":"","cpu":0.003603053513290405,"memory":29450240,"rx_bytes":1137,"tx_bytes":4616,"requests":0}],"logs_preview":"listening on 3000\n","log_size_bytes":88,"uptime_seconds":866464}"#;
        let summary: AppDashboardSummary =
            serde_json::from_str(raw).expect("failed to deserialize real server payload");
        assert_eq!(summary.app.id.to_string(), "hrs-tdv");
    }

    #[test]
    fn test_custom_cache_path_validation() {
        assert!(is_valid_cache_path("/root/.cache"));
        assert!(is_valid_cache_path("/var/cache/app_1"));
        assert!(!is_valid_cache_path("relative/path"));
        assert!(!is_valid_cache_path("/"));
        assert!(!is_valid_cache_path("/cache/../escape"));
        assert!(!is_valid_cache_path(
            "/cache --mount=type=bind,source=/,target=/host_root"
        ));
        assert!(!is_valid_cache_path("/cache,target=/etc"));
        assert!(!is_valid_cache_path("/cache\nRUN id"));
        assert!(!is_valid_cache_path("/cache;rm -rf /"));
    }

    #[test]
    fn test_environment_without_project_rejected() {
        let env_id = "env-123".parse::<ShortId>().unwrap();
        let result = spec(json!({
            "source": { "type": "image", "image": "nginx:alpine" },
            "port": 80,
            "environment_id": env_id,
        }));
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .contains("an environment cannot be specified without a project")
        );
    }

    #[test]
    fn test_scheduled_command_request_validation() {
        let valid = ScheduledCommandRequest {
            name: "Backup Database".to_string(),
            schedule: "04:30".to_string(),
            command: "pg_dump -Fc mydb > backup.dump".to_string(),
            enabled: true,
        };
        assert!(valid.validate().is_ok());

        // Empty name
        let mut empty_name = valid.clone();
        empty_name.name = "   ".to_string();
        assert!(empty_name.validate().is_err());

        // Empty command
        let mut empty_cmd = valid.clone();
        empty_cmd.command = "".to_string();
        assert!(empty_cmd.validate().is_err());

        // Valid intervals
        let mut interval_cmd = valid.clone();
        interval_cmd.schedule = "15m".to_string();
        assert!(interval_cmd.validate().is_ok());
        interval_cmd.schedule = "@every 2h".to_string();
        assert!(interval_cmd.validate().is_ok());
        interval_cmd.schedule = "1d".to_string();
        assert!(interval_cmd.validate().is_ok());

        // Valid cron
        let mut cron_cmd = valid.clone();
        cron_cmd.schedule = "*/5 * * * *".to_string();
        assert!(cron_cmd.validate().is_ok());
        cron_cmd.schedule = "0 2 * * 1-5".to_string();
        assert!(cron_cmd.validate().is_ok());

        // Invalid schedules
        let mut invalid_sched = valid.clone();
        invalid_sched.schedule = "0s".to_string();
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "5s".to_string();
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "-1s".to_string();
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "invalid-schedule".to_string();
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "25:00".to_string();
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "* * * *".to_string(); // only 4 fields
        assert!(invalid_sched.validate().is_err());
        invalid_sched.schedule = "60 * * * *".to_string(); // minute > 59
        assert!(invalid_sched.validate().is_err());
    }

    #[test]
    fn sftp_config_omits_empty_secrets_when_serializing() {
        let sftp = SftpConfig {
            host: "backup.example.com".to_string(),
            port: 22,
            user: "backupuser".to_string(),
            path: "/backups".to_string(),
            host_key: String::new(),
            password: String::new(),
            key: String::new(),
        };
        let json = serde_json::to_string(&sftp).unwrap();
        assert!(!json.contains("password"));
        assert!(!json.contains("key"));

        let deserialized: SftpConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.host, "backup.example.com");
        assert_eq!(deserialized.password, "");
        assert_eq!(deserialized.key, "");
    }
}
