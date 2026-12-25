//! The deploy pipeline of an app on the local target. A deployment is blue-green: the old
//! container serves until the new container passes its health check, then the proxy switches to
//! the new container and the old container stops after a drain period. A Compose app deploys by
//! recreate instead (`compose.rs`).

mod compose;
mod container;
mod environment;
mod hooks;
mod pipeline;
mod queue;
#[cfg(test)]
mod tests;

use super::backup::FirstRestore;
use super::build::GitBuild;
use super::compose::{ComposeBuild, ComposeJob, SourceRevision, project_name};
use super::notices::DeploymentRef;
use super::store::{NewDeployment, StoredEnv};
use super::{Backend, JobGuard, Platform, is_local, not_found, proxy};
use crate::agent::executor::{HOOK_PREFIX, RESOURCE_PREFIX};
use crate::build::{GitCredential, Revision, read_text, real_file, remove_dir};
use crate::clock::unix_ms;
use crate::notify::NotificationEvent;
use crate::runtime::ContainerRuntime;
use anyhow::{Context as _, anyhow, bail, ensure};
pub(crate) use container::{SHARED_NETWORK, app_host};
pub use environment::database_command;
pub(crate) use environment::format_url;
use r3v3rs3_api::container::{
    APP_LABEL, AppName, ContainerName, ContainerSpec, EnvVar, ImageInfo, ImageRef, NetworkName,
    RestartPolicy, VolumeMount,
};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::git::{GitRef, RelPath, RepoUrl};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppEntry, AppSource, AppSpec, DeploymentEntry, DeploymentStatus, DeploymentTrigger,
};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// The error of the step that a cancellation ended.
const CANCELLED: &str = "the deployment was cancelled";

/// The label that names the deployment of a container.
pub const DEPLOYMENT_LABEL: &str = "r3v3rs3.deployment";

/// The log lines of a failed container that the failure message carries.
const LOG_TAIL: u32 = 20;

/// The longest status line of a health check response.
const MAX_STATUS_LINE: usize = 1024;

/// The durations of a deployment.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// The time that a new container has to pass its health check.
    pub health_timeout: Duration,
    /// The time between two health checks.
    pub health_interval: Duration,
    /// The time of one health check.
    pub probe_timeout: Duration,
    /// The time that an old container keeps running after the switch, so that its requests end.
    pub drain: Duration,
    /// The time that a stopping container has before Docker kills it.
    pub stop_timeout: Duration,
    /// Whether a PostgreSQL base backup asks for an immediate checkpoint. The default spreads the
    /// checkpoint over minutes, which keeps the I/O of a live server flat. Tests set it so a
    /// base backup does not wait for that spread.
    pub fast_checkpoint: bool,
    /// The time that a scheduled command may run before its processes are killed.
    pub command_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(300),
            health_timeout: Duration::from_secs(120),
            health_interval: Duration::from_secs(1),
            probe_timeout: Duration::from_secs(5),
            drain: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(10),
            fast_checkpoint: false,
        }
    }
}

struct PreviousCompose {
    deployment: ShortId,
    source: ComposeBuild,
    port: u16,
    /// The spec of the deployment and the target of the app, which name its database.
    spec: AppSpec,
    app_target: ShortId,
    /// The variables without the connection of the database, which each target adds.
    env: Vec<EnvVar>,
    container: ContainerName,
    targets: Vec<ShortId>,
    /// Whether a user stopped the app.
    stopped: bool,
}

/// What one deployment runs. The pipeline reads only this snapshot, so an edit of the app during
/// the deployment does not change it.
struct Job {
    app: ShortId,
    /// The name and the trigger name the deployment in its notifications.
    app_name: AppName,
    app_target: ShortId,
    trigger: DeploymentTrigger,
    deployment: ShortId,
    /// The name of the container that receives the requests of the new deployment.
    container: ContainerName,
    /// The runtime and the Compose runner of the target of the app at the start of the
    /// deployment.
    backend: Backend,
    spec: AppSpec,
    env: Vec<StoredEnv>,
    image: JobImage,
    /// The data that a new database takes before it serves.
    restore: Option<FirstRestore>,
    /// A cancellation ends the step that waits, and the job then takes its changes back. A stop
    /// of the platform cancels the job too.
    cancel: CancellationToken,
}

/// What a deployment changed on its targets before it serves. Its failure and its cancellation
/// take these changes back.
#[derive(Default)]
struct Changes {
    /// The targets that can have the new container.
    reached: Vec<ShortId>,
    /// The old containers that gave their host port to the new one.
    stopped: Vec<(ShortId, Vec<ContainerName>)>,
    /// The Compose deployment whose services the new one replaces.
    previous: Option<PreviousCompose>,
    /// The targets of the running deployment that the new one does not use. Their containers go
    /// once the new deployment serves.
    left: Vec<ShortId>,
}

/// Runs a step until it ends or `cancel` fires, which drops the step at its current await.
pub(super) async fn until_cancelled<T>(
    cancel: &CancellationToken,
    step: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let result = cancel.run_until_cancelled(step).await;
    result.unwrap_or_else(|| Err(anyhow!(CANCELLED)))
}

/// The app of a deployment as the user of a database.
struct DatabaseUser<'a> {
    app: ShortId,
    /// The target of the app, where its database must run too.
    target: ShortId,
    spec: &'a AppSpec,
}

impl Job {
    fn database_user(&self) -> DatabaseUser<'_> {
        DatabaseUser {
            app: self.app,
            target: self.app_target,
            spec: &self.spec,
        }
    }

    /// Fails after a cancellation. A step that must not stop halfway checks it before its start.
    fn ensure_active(&self) -> anyhow::Result<()> {
        ensure!(!self.cancel.is_cancelled(), CANCELLED);
        Ok(())
    }

    fn notice(&self) -> DeploymentRef<'_> {
        DeploymentRef {
            id: self.deployment,
            app: self.app,
            app_name: &self.app_name,
            trigger: self.trigger,
        }
    }
}

/// Where the image of a deployment comes from.
enum JobImage {
    /// The image of the app, or the digest of the deployment that a rollback repeats.
    Pull(ImageRef),
    Build(GitBuild),
    /// The services of a Compose file, which Compose builds and starts itself.
    Compose(ComposeBuild),
}

impl From<AppSource> for JobImage {
    fn from(source: AppSource) -> Self {
        match source {
            AppSource::Image { image } => Self::Pull(image),
            AppSource::Git {
                repository,
                branch,
                context,
                dockerfile,
                connection,
            } => Self::Build(GitBuild {
                repository,
                branch,
                context,
                dockerfile,
                connection,
                buildkit: None,
            }),
            AppSource::Compose {
                repository,
                branch,
                file,
                service,
                connection,
                compose_yaml,
            } => Self::Compose(ComposeBuild {
                repository,
                revision: SourceRevision::Branch(branch),
                file,
                service,
                connection,
                compose_yaml,
            }),
        }
    }
}

impl JobImage {
    pub fn from_spec(spec: &AppSpec) -> Self {
        match &spec.source {
            AppSource::Image { image } => Self::Pull(image.clone()),
            AppSource::Git {
                repository,
                branch,
                context,
                dockerfile,
                connection,
            } => Self::Build(GitBuild {
                repository: repository.clone(),
                branch: branch.clone(),
                context: context.clone(),
                dockerfile: dockerfile.clone(),
                connection: *connection,
                buildkit: spec.buildkit.clone(),
            }),
            AppSource::Compose {
                repository,
                branch,
                file,
                service,
                connection,
                compose_yaml,
            } => Self::Compose(ComposeBuild {
                repository: repository.clone(),
                revision: SourceRevision::Branch(branch.clone()),
                file: file.clone(),
                service: service.clone(),
                connection: *connection,
                compose_yaml: compose_yaml.clone(),
            }),
        }
    }

    /// What a rollback to `source` starts: the image that it ran, or for a Compose app its
    /// commit.
    fn rollback(spec: &AppSpec, source: &DeploymentEntry) -> Result<Self, Error> {
        let unavailable = || Error::RollbackUnavailable { id: source.id };
        let mut image = Self::from(spec.source.clone());
        if let Self::Compose(build) = &mut image {
            if build.repository.is_none() {
                return Ok(image);
            }
            let commit = source
                .commit_sha
                .as_deref()
                .and_then(|sha| sha.parse().ok());
            build.revision = SourceRevision::Commit(commit.ok_or_else(unavailable)?);
            return Ok(image);
        }
        let digest = source.image_digest.as_deref().and_then(|d| d.parse().ok());
        Ok(Self::Pull(digest.ok_or_else(unavailable)?))
    }
}

fn job_image_for_entry(entry: &DeploymentEntry, spec: &AppSpec) -> Result<JobImage, Error> {
    match entry.trigger {
        DeploymentTrigger::Rollback => JobImage::rollback(spec, entry),
        _ => Ok(JobImage::from(spec.source.clone())),
    }
}

fn ensure_pending_approval(id: ShortId, status: DeploymentStatus) -> anyhow::Result<()> {
    if status != DeploymentStatus::PendingApproval {
        Err(Error::DeploymentNotPendingApproval { id }.into())
    } else {
        Ok(())
    }
}

/// Holds the app of a running pipeline, so that the app gets one pipeline at a time.
pub struct AppLock {
    busy: Arc<std::sync::Mutex<HashSet<ShortId>>>,
    app: ShortId,
}

impl Drop for AppLock {
    fn drop(&mut self) {
        match self.busy.lock() {
            Ok(mut busy) => {
                busy.remove(&self.app);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(&self.app);
            }
        }
    }
}

pub(crate) enum LockOrQueued {
    Lock(AppLock),
    Queued,
}
