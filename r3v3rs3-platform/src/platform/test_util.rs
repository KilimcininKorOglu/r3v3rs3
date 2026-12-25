//! What the Docker tests in `tests/docker` reach from outside the crate: the helpers of the
//! unit tests, a few internals of the platform and the test runtimes.
//!
//! The module exists only for the unit tests and under the `test-util` feature, so a release
//! build holds none of it.

use super::*;
use r3v3rs3_api::container::ContainerName;
use r3v3rs3_api::platform::{
    AppEntry, AppSource, AppSpec, LOCAL_TARGET, RestoreFromS3Response, WalSegment,
};
use std::future::Future;

pub use super::aof::WRITES_BEFORE_STOP;
pub use super::backup::{DumpFile, dump_for_test, gzip, mongodb_uri, restore_for_test};
pub use super::bounded_runtime::{BoundedRuntime, SMALL_PIECES};
pub use super::fake::FakeRuntime;
pub use super::history::Archive;
pub use super::wal::BaseBackup;

/// A directory under the system temporary directory that goes away with the value.
pub struct TempDir(pub PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A platform on a runtime in memory, with short deployment durations.
pub async fn platform_with(
    platform: &PlatformConfig,
    command: mpsc::Sender<ServerCommand>,
) -> anyhow::Result<(Platform, Arc<fake::FakeRuntime>, TempDir)> {
    let dir = TempDir(std::env::temp_dir().join(format!(
        "r3v3rs3-platform-{}",
        hex::encode(rand::random::<[u8; 8]>())
    )));
    std::fs::create_dir_all(&dir.0)?;
    let config = AppConfig {
        platform: PlatformConfig {
            enabled: true,
            ..platform.clone()
        },
        ..Default::default()
    };
    let mut platform = Platform::open(&config, &dir.0, command, None, None).await?;
    let runtime = Arc::new(fake::FakeRuntime::default());
    platform.local = runtime.clone();
    platform.timing = deploy::Timing {
        health_timeout: Duration::from_secs(2),
        health_interval: Duration::from_millis(20),
        probe_timeout: Duration::from_secs(1),
        drain: Duration::ZERO,
        stop_timeout: Duration::ZERO,
        fast_checkpoint: false,
        command_timeout: Duration::from_secs(300),
    };
    Ok((platform, runtime, dir))
}

pub fn request(name: &str) -> AppRequest {
    AppRequest {
        name: name.parse().unwrap(),
        target: LOCAL_TARGET.parse().unwrap(),
        spec: AppSpec {
            source: AppSource::Image {
                image: "nginx:1.27".parse().unwrap(),
            },
            port: 80,
            domains: Vec::new(),
            canonical_domain: None,
            ports: Vec::new(),
            health_check_path: None,
            volumes: Vec::new(),
            restart: Default::default(),
            limits: Default::default(),
            host_port: None,
            database: None,
            uses_database: None,
            replica_of: None,
            auto_deploy: false,
            require_approval: false,
            deploy_window: None,
            tag_trigger: None,
            watch_paths: Vec::new(),
            host_ports: Vec::new(),
            store_app_id: None,
            targets: Vec::new(),
            load_balancing: None,
            alert_rules: None,
            sticky: None,
            git_config: None,
            env_groups: Vec::new(),
            preview: None,
            preview_of: None,
            buildkit: None,
            bot_blocker: false,
            grpc_web: false,
            frame_protection: true,
            compression: true,
            project_id: None,
            environment_id: None,
            lifecycle_hooks: None,
            request_timeout: None,
        },
    }
}

impl Platform {
    /// Replaces the runtime of the local target.
    pub fn set_local(&mut self, runtime: Arc<dyn ContainerRuntime>) {
        self.local = runtime;
    }

    /// The directory that holds the backups of the apps and of their volumes.
    pub fn backup_root(&self) -> &Path {
        &self.backup_dir
    }

    /// The durations of a deployment, for a test that waits longer than the default.
    pub fn timing_mut(&mut self) -> &mut deploy::Timing {
        &mut self.timing
    }
}

/// The internals of the platform that the Docker tests call. The methods keep their names, so
/// a test reads like a call of the platform itself.
pub trait PlatformInternals {
    fn busy_apps(&self) -> std::sync::MutexGuard<'_, HashSet<ShortId>>;

    fn database_container(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<(AppEntry, ContainerName, Arc<dyn ContainerRuntime>)>> + Send;

    fn pull_wal(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<Vec<WalSegment>>> + Send;

    fn take_base_backup(
        &self,
        db_id: ShortId,
        stop: &CancellationToken,
    ) -> impl Future<Output = anyhow::Result<BaseBackup>> + Send;

    fn list_base_backups(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<Vec<BaseBackup>>> + Send;

    fn base_dir(&self, db_id: ShortId) -> impl Future<Output = anyhow::Result<PathBuf>> + Send;

    fn archives(&self, db_id: ShortId)
    -> impl Future<Output = anyhow::Result<Vec<Archive>>> + Send;

    fn restore_dump_file<'a>(
        &'a self,
        db_id: ShortId,
        backup_id: &'a str,
    ) -> impl Future<Output = anyhow::Result<DumpFile>> + Send;

    fn restore_s3_into_existing<'a>(
        &'a self,
        target_id: ShortId,
        dump: DumpFile,
        requested_engine: Option<&'a str>,
    ) -> impl Future<Output = anyhow::Result<RestoreFromS3Response>> + Send;
}

impl PlatformInternals for Platform {
    fn busy_apps(&self) -> std::sync::MutexGuard<'_, HashSet<ShortId>> {
        Platform::busy_apps(self)
    }

    fn database_container(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<(AppEntry, ContainerName, Arc<dyn ContainerRuntime>)>> + Send
    {
        Platform::database_container(self, db_id)
    }

    fn pull_wal(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<Vec<WalSegment>>> + Send {
        Platform::pull_wal(self, db_id)
    }

    fn take_base_backup(
        &self,
        db_id: ShortId,
        stop: &CancellationToken,
    ) -> impl Future<Output = anyhow::Result<BaseBackup>> + Send {
        Platform::take_base_backup(self, db_id, stop)
    }

    fn list_base_backups(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<Vec<BaseBackup>>> + Send {
        Platform::list_base_backups(self, db_id)
    }

    fn base_dir(&self, db_id: ShortId) -> impl Future<Output = anyhow::Result<PathBuf>> + Send {
        Platform::base_dir(self, db_id)
    }

    fn archives(
        &self,
        db_id: ShortId,
    ) -> impl Future<Output = anyhow::Result<Vec<Archive>>> + Send {
        Platform::archives(self, db_id)
    }

    fn restore_dump_file<'a>(
        &'a self,
        db_id: ShortId,
        backup_id: &'a str,
    ) -> impl Future<Output = anyhow::Result<DumpFile>> + Send {
        Platform::restore_dump_file(self, db_id, backup_id)
    }

    fn restore_s3_into_existing<'a>(
        &'a self,
        target_id: ShortId,
        dump: DumpFile,
        requested_engine: Option<&'a str>,
    ) -> impl Future<Output = anyhow::Result<RestoreFromS3Response>> + Send {
        Platform::restore_s3_into_existing(self, target_id, dump, requested_engine)
    }
}
