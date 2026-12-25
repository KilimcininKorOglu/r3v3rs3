//! The container runtimes of the deployment platform. The deploy pipeline talks only to
//! [`ContainerRuntime`], so the same pipeline deploys to the local Docker Engine and, through an
//! agent, to a remote one.

pub mod docker;

use r3v3rs3_api::container::{
    AppName, ContainerInfo, ContainerName, ContainerSpec, ContainerStats, ContainerSummary,
    ImageInfo, ImageRef, NetworkName, ProjectName, ResourceLimits,
};
use r3v3rs3_api::git::RelPath;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::BuildKitConfig;
use serde_derive::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The pieces of an archive as they arrive.
pub type ArchiveStream = futures::stream::BoxStream<'static, std::io::Result<bytes::Bytes>>;

/// The content of a file that is read while it is sent.
pub type FileContent = Box<dyn tokio::io::AsyncRead + Send + Unpin>;

/// The stopped containers that a prune keeps: those of stopped apps and those of apps that a job
/// holds, because the start or the job starts them again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneKeep {
    /// Every container with the label of these apps. An older agent ignores the field.
    #[serde(default)]
    pub apps: Vec<ShortId>,
    #[serde(default)]
    pub containers: Vec<ContainerName>,
    /// Every container of these Compose projects.
    #[serde(default)]
    pub projects: Vec<ProjectName>,
}

impl PruneKeep {
    pub fn is_empty(&self) -> bool {
        self.apps.is_empty() && self.containers.is_empty() && self.projects.is_empty()
    }

    /// Whether the container with `name` and `labels` must stay.
    pub fn keeps(&self, name: &str, labels: &BTreeMap<String, String>) -> bool {
        let app = labels.get(r3v3rs3_api::container::APP_LABEL);
        let project = labels.get(r3v3rs3_api::container::COMPOSE_PROJECT_LABEL);
        self.containers.iter().any(|kept| kept.as_str() == name)
            || app.is_some_and(|app| self.apps.iter().any(|kept| kept.to_string() == *app))
            || project
                .is_some_and(|project| self.projects.iter().any(|kept| kept.as_str() == project))
    }
}

/// The bytes of one piece of a file transfer between a container and the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferPieces {
    /// The bytes of one read from a container.
    pub read: u64,
    /// The bytes of one write into a container, below the upload limit of the runtime.
    pub write: usize,
}

impl Default for TransferPieces {
    fn default() -> Self {
        Self {
            read: 32 << 20,
            write: 8 << 20,
        }
    }
}

#[async_trait::async_trait]
pub trait ContainerRuntime: Send + Sync {
    /// The piece sizes of a file transfer on this runtime. Only a test runtime returns smaller
    /// pieces, so a test moves a base in several pieces without a base of tens of megabytes.
    fn transfer_pieces(&self) -> TransferPieces {
        TransferPieces::default()
    }

    /// The version of the container engine.
    async fn version(&self) -> anyhow::Result<String>;

    /// Pulls the image from its registry.
    async fn pull_image(&self, image: &ImageRef) -> anyhow::Result<()>;

    /// Pulls the image from its registry, optionally using authentication credentials.
    async fn pull_image_with_auth(
        &self,
        image: &ImageRef,
        auth: Option<&r3v3rs3_api::platform::RegistryAuth>,
    ) -> anyhow::Result<()> {
        let _ = auth;
        self.pull_image(image).await
    }

    /// Returns `None` when the image is not present.
    async fn inspect_image(&self, image: &ImageRef) -> anyhow::Result<Option<ImageInfo>>;

    /// Builds an image from a tar archive of the build context and tags it with `tag`.
    /// `dockerfile` is relative to the root of the context. An enabled `buildkit` builds with
    /// BuildKit on the host of the runtime, and its failure is the failure of the build.
    /// Returns the image id.
    async fn build_image(
        &self,
        context: Vec<u8>,
        dockerfile: &RelPath,
        tag: &ImageRef,
        buildkit: Option<&BuildKitConfig>,
    ) -> anyhow::Result<String>;

    /// Removes an image reference. A missing image, and an image that a container still uses,
    /// are not errors.
    async fn remove_image(&self, image: &ImageRef) -> anyhow::Result<()>;

    /// Removes the unused images that a Compose project built: the untagged ones, or with `all`
    /// every one that no container uses.
    async fn prune_project_images(&self, project: &ProjectName, all: bool) -> anyhow::Result<()>;

    /// Executes disk hygiene prune according to the policy and returns the results. The
    /// containers of `keep` stay.
    async fn run_prune(
        &self,
        _policy: &r3v3rs3_api::platform::PrunePolicy,
        _keep: &PruneKeep,
    ) -> anyhow::Result<r3v3rs3_api::platform::PruneResult> {
        anyhow::bail!("the runtime does not prune its host");
    }

    /// The prune of an agent host: the stopped containers of the platform except `keep`, the
    /// dangling image layers and the build cache. The other containers, the tagged images and
    /// the volumes of the host can belong to software outside the platform, so they stay.
    async fn prune_platform(
        &self,
        _policy: &r3v3rs3_api::platform::PrunePolicy,
        _keep: &PruneKeep,
    ) -> anyhow::Result<r3v3rs3_api::platform::PruneResult> {
        anyhow::bail!("the runtime does not prune its host");
    }

    /// The usage of the disk that holds the Docker data of the host. `None` when the disk
    /// cannot be read.
    async fn disk_space(&self) -> anyhow::Result<Option<r3v3rs3_api::dashboard::DiskSpace>> {
        anyhow::bail!("the runtime does not measure its disk");
    }

    /// Creates a bridge network unless it exists.
    async fn ensure_network(&self, network: &NetworkName, app: &AppName) -> anyhow::Result<()>;

    /// Removes a network. A missing network is not an error.
    async fn remove_network(&self, network: &NetworkName) -> anyhow::Result<()>;

    /// Creates a container and returns its id.
    async fn create_container(&self, spec: &ContainerSpec) -> anyhow::Result<String>;

    /// Starts a container. A running container is not an error.
    async fn start_container(&self, name: &ContainerName) -> anyhow::Result<()>;

    /// Stops a container, and kills it when it has not stopped after `timeout`. A stopped
    /// container is not an error.
    async fn stop_container(&self, name: &ContainerName, timeout: Duration) -> anyhow::Result<()>;

    /// Removes a container and kills it first when it runs. A missing container is not an error.
    async fn remove_container(&self, name: &ContainerName) -> anyhow::Result<()>;

    /// Returns `None` when the container does not exist.
    async fn inspect_container(
        &self,
        name: &ContainerName,
    ) -> anyhow::Result<Option<ContainerInfo>>;

    /// The containers of an app, running or not.
    async fn list_containers(&self, app: &AppName) -> anyhow::Result<Vec<ContainerSummary>>;

    /// Changes the resource limits of a running container without a restart. Returns `false` when
    /// the container kept its limits, because it does not exist or the runtime cannot change them.
    async fn update_container_limits(
        &self,
        name: &ContainerName,
        limits: &ResourceLimits,
    ) -> anyhow::Result<bool> {
        let _ = (name, limits);
        Ok(false)
    }

    /// The containers of a Compose project.
    async fn list_project_containers(
        &self,
        project: &ProjectName,
    ) -> anyhow::Result<Vec<ContainerSummary>> {
        let _ = project;
        Ok(Vec::new())
    }

    /// The last `tail` lines of the standard output and the standard error of a container.
    async fn logs(&self, name: &ContainerName, tail: u32) -> anyhow::Result<String>;

    /// Returns a streaming HTTP response of the container logs with `follow=true`.
    async fn logs_stream(
        &self,
        name: &ContainerName,
        tail: u32,
    ) -> anyhow::Result<(bool, hyper::Response<hyper::body::Incoming>)> {
        let _ = (name, tail);
        anyhow::bail!("the runtime does not support log streaming");
    }

    /// Opens an interactive shell in the container. Every runtime states its answer: the local
    /// Docker runtime opens the shell, an agent target refuses until the terminal travels its
    /// own link. A default body let the Docker runtime fall through to the refusal unnoticed.
    async fn exec(
        &self,
        name: &ContainerName,
        cols: u16,
        rows: u16,
        cmd: &[&str],
    ) -> anyhow::Result<docker::ExecHandle>;

    /// Runs a command in the container, captures its standard output and fails on a non-zero
    /// exit code. `env` carries `KEY=value` entries. Like the files of a container, only the
    /// local runtime carries it.
    async fn exec_capture(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
    ) -> anyhow::Result<Vec<u8>> {
        let _ = (name, command, env);
        anyhow::bail!("the runtime does not support a captured command");
    }

    /// [`Self::exec_capture`] for a command that may run for `limit` at most. The runtime kills
    /// every process of a command that still runs then, and only after that answers with an
    /// error, so the caller can start the command again.
    async fn exec_capture_within(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
        limit: Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let _ = (name, command, env, limit);
        anyhow::bail!("the runtime does not support a captured command");
    }

    /// [`Self::exec_capture`] for a command that ends when `stop` is cancelled. The runtime
    /// kills every process of the command first and then fails with `Error::PlatformDisabled`.
    /// A command whose token is cancelled already does not start.
    async fn exec_capture_until(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
        stop: &CancellationToken,
    ) -> anyhow::Result<Vec<u8>> {
        let _ = (name, command, env, stop);
        anyhow::bail!("the runtime does not support a captured command");
    }

    /// The resource usage of the container. Like the files of a container, only the local
    /// runtime carries it.
    async fn stats(&self, name: &ContainerName) -> anyhow::Result<ContainerStats> {
        let _ = name;
        anyhow::bail!("the runtime does not carry the stats of a container");
    }

    /// The entries of a directory inside the container. Like `exec`, only the local runtime
    /// carries the files of a container.
    async fn list_dir(
        &self,
        name: &ContainerName,
        path: &str,
    ) -> anyhow::Result<Vec<r3v3rs3_api::platform::FileEntry>> {
        let _ = (name, path);
        anyhow::bail!("the runtime does not carry the files of a container");
    }

    /// The size of the file at `path` inside the container, and the file as a stream of a tar
    /// archive. A path that is no regular file is refused before the stream starts.
    async fn read_file(
        &self,
        name: &ContainerName,
        path: &str,
    ) -> anyhow::Result<(u64, ArchiveStream)> {
        let _ = (name, path);
        anyhow::bail!("the runtime does not carry the files of a container");
    }

    /// Writes the `size` bytes of `content` into a file inside the container, of any size.
    async fn write_file(
        &self,
        name: &ContainerName,
        path: &str,
        content: FileContent,
        size: u64,
    ) -> anyhow::Result<()> {
        let _ = (name, path, content, size);
        anyhow::bail!("the runtime does not carry the files of a container");
    }

    /// Writes a small file inside the container.
    async fn upload_file(
        &self,
        name: &ContainerName,
        path: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        let _ = (name, path, bytes);
        anyhow::bail!("the runtime does not carry the files of a container");
    }

    /// Removes a file or a directory inside the container.
    async fn remove_path(&self, name: &ContainerName, path: &str) -> anyhow::Result<()> {
        let _ = (name, path);
        anyhow::bail!("the runtime does not carry the files of a container");
    }

    /// The entire content of a directory inside the container as a tar archive.
    async fn download_archive(&self, name: &ContainerName, path: &str) -> anyhow::Result<Vec<u8>> {
        let _ = (name, path);
        anyhow::bail!("the runtime does not carry the archives of a container");
    }

    /// Extracts a tar archive into a directory inside the container.
    async fn upload_archive(
        &self,
        name: &ContainerName,
        path: &str,
        archive_tar: Vec<u8>,
    ) -> anyhow::Result<()> {
        let _ = (name, path, archive_tar);
        anyhow::bail!("the runtime does not carry the archives of a container");
    }

    /// Returns container log file sizes and status.
    async fn container_log_info(
        &self,
        _name: &ContainerName,
    ) -> anyhow::Result<Option<r3v3rs3_api::container::ContainerLogInfo>> {
        Ok(None)
    }

    /// Truncates/vacuums the log files for the named container.
    async fn vacuum_container_logs(
        &self,
        _name: &ContainerName,
    ) -> anyhow::Result<r3v3rs3_api::container::LogVacuumResult> {
        Ok(r3v3rs3_api::container::LogVacuumResult::default())
    }

    /// Vacuums all container logs across the runtime exceeding the optional byte threshold.
    async fn vacuum_all_logs(
        &self,
        _threshold_bytes: Option<u64>,
    ) -> anyhow::Result<r3v3rs3_api::container::LogVacuumResult> {
        Ok(r3v3rs3_api::container::LogVacuumResult::default())
    }
}
