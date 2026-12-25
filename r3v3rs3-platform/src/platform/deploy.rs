//! The deploy pipeline of an app on the local target. A deployment is blue-green: the old
//! container serves until the new container passes its health check, then the proxy switches to
//! the new container and the old container stops after a drain period. A Compose app deploys by
//! recreate instead (`compose.rs`).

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

/// The pre-deploy command of an app, when it has one.
fn pre_deploy_command(spec: &AppSpec) -> Option<&str> {
    let command = spec.lifecycle_hooks.as_ref()?.pre_deploy.as_deref()?;
    Some(command).filter(|command| !command.trim().is_empty())
}

/// The name of the container that runs the pre-deploy command of a deployment.
fn hook_container(job: &Job) -> anyhow::Result<ContainerName> {
    Ok(format!("{HOOK_PREFIX}{}-{}", job.app, job.deployment).parse()?)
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

impl Platform {
    pub(crate) fn lock_or_queue_hook(
        &self,
        id: ShortId,
        target_ref: Option<GitRef>,
    ) -> LockOrQueued {
        let mut busy = self.busy_apps();
        if busy.contains(&id) {
            self.queued_hooks().insert(id, target_ref);
            LockOrQueued::Queued
        } else {
            busy.insert(id);
            LockOrQueued::Lock(AppLock {
                busy: self.busy.clone(),
                app: id,
            })
        }
    }

    /// Takes the app for one pipeline or one deletion.
    pub fn lock_app(&self, app: &AppEntry) -> Result<AppLock, Error> {
        if !self.busy_apps().insert(app.id) {
            return Err(Error::AppBusy {
                name: app.name.to_string(),
            });
        }
        Ok(AppLock {
            busy: self.busy.clone(),
            app: app.id,
        })
    }

    async fn insert_pending(&self, new: NewDeployment<'_>) -> anyhow::Result<DeploymentEntry> {
        self.store.insert_deployment(&new).await?;
        self.store
            .deployment(new.id)
            .await?
            .context("the new deployment was not stored")
    }

    fn spawn_job(self: &Arc<Self>, lock: AppLock, job: Job, guard: JobGuard) {
        let platform = self.clone();
        platform.register_cancellation(job.deployment, job.cancel.clone());
        tokio::spawn(async move {
            platform.run_job(&job).await;
            platform.remove_cancellation(job.deployment);
            drop(lock);
            platform.run_queued_hook(job.app).await;
            drop(guard);
        });
    }

    /// Starts a deployment of the current spec and environment of an app, and returns it while
    /// it is queued.
    pub async fn deploy(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
        trigger: DeploymentTrigger,
    ) -> anyhow::Result<DeploymentEntry> {
        self.deploy_with_ref(id, username, trigger, None).await
    }

    async fn sync_image_spec(&self, app: &AppEntry, spec: &AppSpec) -> anyhow::Result<()> {
        if matches!(app.spec.source, AppSource::Image { .. }) && spec.source != app.spec.source {
            let request = r3v3rs3_api::platform::AppRequest {
                name: app.name.clone(),
                target: app.target,
                spec: spec.clone(),
            };
            self.update_app(app.id, request, unix_ms()).await?;
        }
        Ok(())
    }

    /// Starts a deployment of an app, optionally overriding the source branch or tag.
    pub async fn deploy_with_ref(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
        trigger: DeploymentTrigger,
        git_ref: Option<GitRef>,
    ) -> anyhow::Result<DeploymentEntry> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        self.deploy_app_locked(lock, &app, username, trigger, git_ref)
            .await
    }

    pub(crate) async fn deploy_app_locked(
        self: &Arc<Self>,
        lock: AppLock,
        app: &AppEntry,
        username: &str,
        trigger: DeploymentTrigger,
        git_ref: Option<GitRef>,
    ) -> anyhow::Result<DeploymentEntry> {
        let mut spec = app.spec.clone();
        apply_target_ref(&mut spec, git_ref.as_ref());
        self.sync_image_spec(app, &spec).await?;
        let env = self.store.env(app.id).await?;
        let new = NewDeployment::new(app, trigger, username, &spec, &env)?
            .with_app_branch(overridden_branch(&app.spec, &spec));
        if let Some(reason) = needs_approval(&spec) {
            drop(lock);
            self.clone().run_queued_hook(app.id).await;
            return self.insert_pending(new.pending(reason)).await;
        }
        let image = JobImage::from_spec(&spec);
        self.start_job(lock, app, new, image, None).await
    }

    /// Starts the first deployment of a new database, which takes `restore` before it serves.
    /// The platform writes the spec of such a database itself, without an approval or a deploy
    /// window, so the deployment never waits for an approval that would lose the restore.
    pub(super) async fn deploy_restored(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
        restore: FirstRestore,
    ) -> anyhow::Result<DeploymentEntry> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let env = self.store.env(id).await?;
        let trigger = DeploymentTrigger::Manual;
        let new = NewDeployment::new(&app, trigger, username, &app.spec, &env)?;
        let image = JobImage::from_spec(&app.spec);
        self.start_job(lock, &app, new, image, Some(restore)).await
    }

    async fn rollback_source(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(DeploymentEntry, AppSpec, Vec<StoredEnv>)> {
        let source = self.deployment(id).await?;
        let (spec, env) = self
            .store
            .deployment_snapshot(id)
            .await?
            .ok_or_else(|| not_found(id))?;
        Ok((source, spec, env))
    }

    /// Starts a deployment that repeats the image digest, or for a Compose app the commit, the
    /// spec and the environment of an earlier deployment.
    pub async fn rollback(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
    ) -> anyhow::Result<DeploymentEntry> {
        let (source, spec, env) = self.rollback_source(id).await?;
        let app = self.app(source.app).await?;
        let app_branch = self.store.deployment_app_branch(id).await?;
        let digest = source.image_digest.as_deref();
        let commit = source.commit_sha.as_deref();
        let new = NewDeployment::new(&app, DeploymentTrigger::Rollback, username, &spec, &env)?
            .with_source_info(digest, commit)
            .with_app_branch(app_branch.as_deref());
        if let Some(reason) = needs_approval(&app.spec) {
            return self.insert_pending(new.pending(reason)).await;
        }
        let image = JobImage::rollback(&spec, &source)?;
        let lock = self.lock_app(&app)?;
        self.start_job(lock, &app, new, image, None).await
    }

    /// Approves a pending deployment and starts its pipeline.
    pub async fn approve_deployment(
        self: &Arc<Self>,
        id: ShortId,
        _username: &str,
    ) -> anyhow::Result<DeploymentEntry> {
        let (entry, app, lock) = self.lock_pending_deployment(id).await?;
        self.approve_locked(lock, entry, app).await
    }

    /// Approves a pending deployment whose deploy window opened, which no person asked for.
    /// Returns `None` and leaves the deployment pending when the app is stopped: the caller read
    /// the app before the lock, so a stop that ended in between must keep the app stopped.
    pub(super) async fn approve_window_deployment(
        self: &Arc<Self>,
        id: ShortId,
    ) -> anyhow::Result<Option<DeploymentEntry>> {
        let (entry, app, lock) = self.lock_pending_deployment(id).await?;
        if self.skips_stopped(&app, &format!("window deployment {id}")) {
            self.release_skipped(lock, app.id).await;
            return Ok(None);
        }
        self.approve_locked(lock, entry, app).await.map(Some)
    }

    /// Takes the app of a pending deployment, and reads the app as it is under the lock.
    async fn lock_pending_deployment(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(DeploymentEntry, AppEntry, AppLock)> {
        let entry = self.deployment(id).await?;
        ensure_pending_approval(id, entry.status)?;
        let app = self.app(entry.app).await?;
        let lock = self.lock_app(&app)?;
        let app = self.app(entry.app).await?;
        Ok((entry, app, lock))
    }

    /// Gives back the lock of an automatic job that a stopped app skipped, and lets a push that
    /// was queued behind the lock run: it reads the stop mark itself.
    pub(super) async fn release_skipped(self: &Arc<Self>, lock: AppLock, app: ShortId) {
        drop(lock);
        self.clone().run_queued_hook(app).await;
    }

    /// Starts a deployment that no person asked for, such as an image auto-update. Returns
    /// `None` when the app is stopped. The app is read under its lock, so a stop that ended
    /// after the check of the caller keeps the app stopped.
    pub(super) async fn deploy_automatic(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
        trigger: DeploymentTrigger,
        job: &str,
    ) -> anyhow::Result<Option<DeploymentEntry>> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let app = self.app(id).await?;
        if self.skips_stopped(&app, job) {
            self.release_skipped(lock, id).await;
            return Ok(None);
        }
        let started = self.deploy_app_locked(lock, &app, username, trigger, None);
        started.await.map(Some)
    }

    async fn approve_locked(
        self: &Arc<Self>,
        lock: AppLock,
        entry: DeploymentEntry,
        app: AppEntry,
    ) -> anyhow::Result<DeploymentEntry> {
        let guard = self.begin_job()?;
        let id = entry.id;
        let (spec, env) = self.load_deployment_snapshot(id).await?;
        let job = self.build_approval_job(&entry, &app, spec, env)?;
        if !self.store.approve_deployment(id, unix_ms()).await? {
            return Err(Error::DeploymentNotPendingApproval { id }.into());
        }
        self.spawn_job(lock, job, guard);
        self.deployment(id).await
    }

    /// Rejects a pending deployment with cancelled status.
    pub async fn reject_deployment(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
    ) -> anyhow::Result<DeploymentEntry> {
        let entry = self.deployment(id).await?;
        ensure_pending_approval(id, entry.status)?;
        let app = self.app(entry.app).await?;
        let _lock = self.lock_app(&app)?;
        let message = format!("Rejected by {username}");
        if !self
            .store
            .reject_deployment(id, &message, unix_ms())
            .await?
        {
            return Err(Error::DeploymentNotPendingApproval { id }.into());
        }
        self.deployment(id).await
    }

    /// Cancels an in-progress or pending deployment.
    pub async fn cancel_deployment(
        self: &Arc<Self>,
        id: ShortId,
        username: &str,
    ) -> anyhow::Result<DeploymentEntry> {
        let entry = self.deployment(id).await?;
        if !entry.status.is_unfinished() {
            return Err(Error::DeploymentNotActive { id }.into());
        }
        if entry.status == DeploymentStatus::PendingApproval {
            return self.reject_deployment(id, username).await;
        }
        let message = format!("Cancelled by {username}");
        let now = unix_ms();
        let cancelled = self
            .store
            .fail_deployment(id, DeploymentStatus::Cancelled, &message, now)
            .await?;
        if !cancelled {
            // The deployment serves or ended since it was read.
            return Err(Error::DeploymentNotActive { id }.into());
        }
        // The job releases the app itself. Without a job, whoever holds the app is another job.
        self.cancel_running_job(id);
        self.deployment(id).await
    }

    async fn load_deployment_snapshot(
        &self,
        id: ShortId,
    ) -> anyhow::Result<(AppSpec, Vec<StoredEnv>)> {
        self.store
            .deployment_snapshot(id)
            .await?
            .ok_or_else(|| not_found(id))
    }

    fn build_approval_job(
        &self,
        entry: &DeploymentEntry,
        app: &AppEntry,
        spec: AppSpec,
        env: Vec<StoredEnv>,
    ) -> anyhow::Result<Job> {
        let image = job_image_for_entry(entry, &spec)?;
        Ok(Job {
            app: entry.app,
            app_name: app.name.clone(),
            app_target: app.target,
            trigger: entry.trigger,
            deployment: entry.id,
            container: proxy::container_name(entry.app, entry.id)?,
            backend: self.backend(app.target),
            spec,
            env,
            image,
            restore: None,
            // A shutdown that begins before the job is registered must cancel it too.
            cancel: self.shutdown_token.child_token(),
        })
    }

    async fn start_job(
        self: &Arc<Self>,
        lock: AppLock,
        app: &AppEntry,
        new: NewDeployment<'_>,
        image: JobImage,
        restore: Option<FirstRestore>,
    ) -> anyhow::Result<DeploymentEntry> {
        let guard = self.begin_job()?;
        let container = proxy::container_name(new.app, new.id)?;
        self.store.insert_deployment(&new).await?;
        let entry = self
            .store
            .deployment(new.id)
            .await?
            .context("the new deployment was not stored")?;
        let job = Job {
            app: new.app,
            app_name: app.name.clone(),
            app_target: app.target,
            trigger: new.trigger,
            deployment: new.id,
            container,
            backend: self.backend(app.target),
            spec: new.spec.clone(),
            env: new.env.to_vec(),
            image,
            restore,
            // A shutdown that begins before the job is registered must cancel it too.
            cancel: self.shutdown_token.child_token(),
        };
        self.spawn_job(lock, job, guard);
        Ok(entry)
    }

    async fn run_job(&self, job: &Job) {
        self.run_pipeline(job).await;
        // A failed deployment can leave a built image too, so the cleanup follows every build.
        for target in job.spec.targets_or_default(job.app_target) {
            let runtime = &*self.backend(target).runtime;
            let pruned = match job.spec.source {
                AppSource::Git { .. } => self.prune_builds(runtime, job.app).await,
                AppSource::Compose { .. } => self.prune_compose_images(runtime, job.app).await,
                AppSource::Image { .. } => Ok(()),
            };
            if let Err(err) = pruned {
                error!(app = %job.app, target = %target, "failed to remove the old built images: {err:#}");
            }
        }
    }

    /// Cancels the job of a deployment whose cancellation was stored before the job had its
    /// token: such a cancellation found no job to stop.
    async fn cancel_if_stored(&self, job: &Job) {
        match self.store.deployment(job.deployment).await {
            Ok(Some(entry)) if entry.status == DeploymentStatus::Cancelled => job.cancel.cancel(),
            Ok(_) => {}
            Err(err) => {
                error!(deployment = %job.deployment, "failed to read the deployment: {err:#}");
            }
        }
    }

    async fn run_pipeline(&self, job: &Job) {
        self.cancel_if_stored(job).await;
        info!(app = %job.app, deployment = %job.deployment, "deployment started");
        let started = NotificationEvent::DeploymentStarted;
        let notice = self.notify_deployment(started, job.notice(), None);
        job.cancel.run_until_cancelled(notice).await;
        let mut changes = Changes::default();
        if let Err(err) = self.start_and_serve(job, &mut changes).await {
            self.take_back(job, &changes).await;
            self.end_failed_job(job, &err).await;
            return;
        }
        self.publish().await;
        if let Err(err) = self.remove_replaced(job).await {
            // The deployment serves already, so only the log shows the failed end of its job.
            error!(app = %job.app, deployment = %job.deployment, "failed to end the deployment: {err:#}");
        }
        // After the drain time of `remove_replaced`, like the old containers of the kept targets.
        self.leave_targets(job, &changes.left).await;
        if job.spec.database.is_some() && job.spec.project_id.is_none() {
            self.restore_tenants(job.app).await;
        }
        self.run_post_deploy_hook(job).await;
        info!(app = %job.app, deployment = %job.deployment, "deployment finished");
        self.notify_deployment(NotificationEvent::DeploymentRunning, job.notice(), None)
            .await;
    }

    /// Starts the new container and marks the deployment running once it passed its health
    /// check. `changes` names what an error leaves to take back.
    async fn start_and_serve(&self, job: &Job, changes: &mut Changes) -> anyhow::Result<()> {
        let kept = job.spec.targets_or_default(job.app_target);
        changes.left = self.running_targets(job.app, job.app_target).await?;
        changes.left.retain(|target| !kept.contains(target));
        match &job.image {
            JobImage::Compose(source) => self.start_compose(job, source, changes).await?,
            _ => self.start_container(job, changes).await?,
        }
        job.ensure_active()?;
        if !self.store.serve_deployment(job.app, job.deployment).await? {
            // The cancellation is stored, but it did not reach the job yet.
            job.cancel.cancel();
            bail!(CANCELLED);
        }
        // The new container answers the requests from now on, so a shutdown must not cancel the
        // job any more.
        self.remove_cancellation(job.deployment);
        Ok(())
    }

    /// Takes the changes of a deployment that does not serve back: the new container goes, and
    /// the old containers run again.
    async fn take_back(&self, job: &Job, changes: &Changes) {
        if changes.reached.is_empty() && changes.stopped.is_empty() {
            return;
        }
        if matches!(job.image, JobImage::Compose(_)) {
            self.take_back_compose(job, changes).await;
        } else {
            // The new container holds the host port that the old ones need.
            self.remove_new_container(job, &changes.reached).await;
            self.restart_stopped(&changes.stopped).await;
        }
        // A container can have another port after its start. A stopping platform does not send
        // the routes, because the server loop waits for it; the next start sends them.
        let publish = self.publish();
        self.shutdown_token.run_until_cancelled(publish).await;
    }

    /// Starts the services of the previous Compose deployment again. A failed deployment without
    /// a previous one keeps its services for their log; a cancelled one removes them.
    async fn take_back_compose(&self, job: &Job, changes: &Changes) {
        let previous = changes.previous.as_ref();
        if job.cancel.is_cancelled() {
            let kept = previous.map(|previous| previous.targets.as_slice());
            for &target in &changes.reached {
                if !kept.is_some_and(|kept| kept.contains(&target)) {
                    self.take_compose_down(job.app, target).await;
                }
            }
        }
        if let Some(previous) = previous {
            self.rollback_previous_compose(job.app, previous).await;
        }
        self.remove_compose_checkout(job.app, job.deployment).await;
    }

    async fn take_compose_down(&self, app: ShortId, target: ShortId) {
        let down = match project_name(app) {
            Ok(name) => self.backend(target).compose.down(&name).await,
            Err(err) => Err(err),
        };
        if let Err(err) = down {
            error!(app = %app, target = %target, "failed to remove the cancelled services: {err:#}");
        }
    }

    /// Stores and reports the end of a deployment that does not serve. A cancellation by a user
    /// is stored already. After a cancellation by a stop of the platform, the next start ends the
    /// deployment and reports it.
    async fn end_failed_job(&self, job: &Job, err: &anyhow::Error) {
        let message = format!("{err:#}");
        if !job.cancel.is_cancelled() && self.store_failure(job, &message).await {
            error!(app = %job.app, deployment = %job.deployment, %message, "deployment failed");
            // The notification follows the stored state, so a reader of the API sees the failure.
            return self.notify_failure(job, message).await;
        }
        info!(app = %job.app, deployment = %job.deployment, "deployment cancelled");
        match self.deployment(job.deployment).await {
            Ok(entry) if entry.status == DeploymentStatus::Cancelled => {
                self.notify_failure(job, "Cancelled".to_string()).await;
            }
            Ok(_) => {}
            Err(err) => {
                error!(deployment = %job.deployment, "failed to read the cancelled deployment: {err:#}");
            }
        }
    }

    /// Returns false when a cancellation ended the deployment first.
    async fn store_failure(&self, job: &Job, message: &str) -> bool {
        let (id, status) = (job.deployment, DeploymentStatus::Failed);
        let stored = self.store.fail_deployment(id, status, message, unix_ms());
        stored.await.unwrap_or_else(|err| {
            error!(deployment = %id, "failed to store the failure: {err:#}");
            true
        })
    }

    /// Does not wait for the server loop while the platform stops, because the loop waits for
    /// the platform.
    async fn notify_failure(&self, job: &Job, message: String) {
        let event = NotificationEvent::DeploymentFailed;
        let notice = self.notify_deployment(event, job.notice(), Some(message));
        self.shutdown_token.run_until_cancelled(notice).await;
    }

    /// Starts the services of a Compose deployment on its targets in turn, and waits for the
    /// health check of the container that receives the requests.
    async fn start_compose(
        &self,
        job: &Job,
        source: &ComposeBuild,
        changes: &mut Changes,
    ) -> anyhow::Result<()> {
        let app_env = self.effective_env(job).await?;
        changes.previous = self.previous_compose(job.app).await;
        let user = job.database_user();
        for target in job.spec.targets_or_default(job.app_target) {
            let backend = self.backend(target);
            let env = self.compose_env(&app_env, &user, &*backend.runtime).await?;
            let compose = ComposeJob {
                runner: &*backend.compose,
                app: job.app,
                deployment: job.deployment,
                port: job.spec.port,
                source,
                env: &env,
                shared_network: job.spec.uses_database.is_some(),
                container: &job.container,
            };
            self.start_services(job, target, &compose, changes).await?;
            let healthy = self.wait_healthy(&*backend.runtime, &job.container, &job.spec);
            until_cancelled(&job.cancel, healthy).await?;
        }
        Ok(())
    }

    async fn start_services(
        &self,
        job: &Job,
        target: ShortId,
        compose: &ComposeJob<'_>,
        changes: &mut Changes,
    ) -> anyhow::Result<()> {
        let _permit = self.build_permit(&job.cancel).await?;
        let files = self.check_out_compose(compose, &job.cancel).await?;
        self.store
            .set_status(job.deployment, DeploymentStatus::Deploying)
            .await?;
        job.ensure_active()?;
        // The command runs once for a deployment, on its first target.
        let first = changes.reached.is_empty();
        changes.reached.push(target);
        if first {
            self.run_compose_hook(job, target, compose, &files).await?;
        }
        // The command of an agent ran to its end. A cancel in that time must not start the
        // new services.
        job.ensure_active()?;
        let up = self.compose_up(compose, &files);
        if is_local(target) {
            return until_cancelled(&job.cancel, up).await;
        }
        // An agent runs the command to its end, also when nobody waits for the answer. The
        // previous services can start only after it.
        up.await
    }

    /// Runs the pre-deploy command of a Compose app in a new container of its traffic service,
    /// before the services of the deployment start. The services of the previous deployment
    /// run on, so a failed command leaves them as they are.
    async fn run_compose_hook(
        &self,
        job: &Job,
        target: ShortId,
        compose: &ComposeJob<'_>,
        files: &[PathBuf],
    ) -> anyhow::Result<()> {
        let Some(command) = pre_deploy_command(&job.spec) else {
            return Ok(());
        };
        info!(app = %job.app, deployment = %job.deployment, command = %command, "running pre-deploy hook");
        let hook = hook_container(job)?;
        let backend = self.backend(target);
        // A container that an interrupted run left has the name that this run needs.
        backend.runtime.remove_container(&hook).await?;
        let run = async {
            let run = self.compose_run(compose, files, &hook, command);
            run.await.context("pre-deploy hook failed")
        };
        // An agent runs the command to its end, also when nobody waits for the answer.
        let result = if is_local(target) {
            until_cancelled(&job.cancel, run).await
        } else {
            run.await
        };
        // A stopped `docker` process leaves its container running.
        if let Err(err) = backend.runtime.remove_container(&hook).await {
            error!(container = %hook, "failed to remove the hook container: {err:#}");
        }
        result
    }

    async fn previous_compose(&self, app: ShortId) -> Option<PreviousCompose> {
        let prev_id = self.store.running_deployment(app).await.ok().flatten()?;
        let prev_entry = self.store.deployment(prev_id).await.ok().flatten()?;
        let (prev_spec, prev_stored_env) = self
            .store
            .deployment_snapshot(prev_id)
            .await
            .ok()
            .flatten()?;
        let JobImage::Compose(source) = JobImage::rollback(&prev_spec, &prev_entry).ok()? else {
            return None;
        };
        let container = proxy::container_name(app, prev_id).ok()?;
        let env = self
            .effective_env_for(app, prev_id, &prev_spec, &prev_stored_env)
            .await
            .ok()?;
        let app_entry = self.app(app).await.ok()?;
        let targets = prev_spec.targets_or_default(app_entry.target);
        Some(PreviousCompose {
            deployment: prev_id,
            source,
            port: prev_spec.port,
            spec: prev_spec,
            app_target: app_entry.target,
            env,
            container,
            targets,
            stopped: app_entry.stopped,
        })
    }

    /// Brings the services of the previous deployment back. The services of a stopped app exist
    /// for its next start, but they do not run.
    async fn restore_services(
        &self,
        compose: &ComposeJob<'_>,
        stopped: bool,
    ) -> anyhow::Result<()> {
        self.rollback_compose(compose).await?;
        if stopped {
            compose.runner.stop(&project_name(compose.app)?).await?;
        }
        Ok(())
    }

    /// The variables of a Compose deployment on one target: those of the app and the connection
    /// of its database. A variable of the connection replaces one of the app with its name.
    async fn compose_env(
        &self,
        app_env: &[EnvVar],
        user: &DatabaseUser<'_>,
        runtime: &dyn ContainerRuntime,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let mut env = app_env.to_vec();
        merge_env_vars(&mut env, self.database_env(user, runtime).await?);
        Ok(env)
    }

    /// Starts the services of the previous deployment on one target again.
    async fn restore_previous(
        &self,
        app: ShortId,
        prev: &PreviousCompose,
        backend: &Backend,
    ) -> anyhow::Result<()> {
        let user = DatabaseUser {
            app,
            target: prev.app_target,
            spec: &prev.spec,
        };
        let env = self
            .compose_env(&prev.env, &user, &*backend.runtime)
            .await?;
        let compose = ComposeJob {
            runner: &*backend.compose,
            app,
            deployment: prev.deployment,
            port: prev.port,
            source: &prev.source,
            env: &env,
            shared_network: prev.spec.uses_database.is_some(),
            container: &prev.container,
        };
        self.restore_services(&compose, prev.stopped).await
    }

    async fn rollback_previous_compose(&self, app: ShortId, prev: &PreviousCompose) {
        for &target in &prev.targets {
            let backend = self.backend(target);
            if let Err(err) = self.restore_previous(app, prev, &backend).await {
                error!(
                    app = %app,
                    deployment = %prev.deployment,
                    target = %target,
                    "failed to rollback compose deployment: {err:#}"
                );
            }
        }
    }

    /// Starts the new container on the targets in turn and waits for its health checks.
    async fn start_container(&self, job: &Job, changes: &mut Changes) -> anyhow::Result<()> {
        let digest = self.prepare_image(job).await?;
        self.store.set_image_digest(job.deployment, &digest).await?;
        self.warn_unmounted_volumes(job, &digest).await?;
        self.run_pre_deploy_hook(job, &digest).await?;
        let targets = job.spec.targets_or_default(job.app_target);
        job.ensure_active()?;
        changes.stopped = self.stop_old_on_targets(job, &targets).await;
        for target in targets {
            changes.reached.push(target);
            self.deploy_target(job, &digest, target).await?;
        }
        Ok(())
    }

    async fn deploy_target(&self, job: &Job, digest: &str, target: ShortId) -> anyhow::Result<()> {
        let backend = self.backend(target);
        let image = self.ensure_target_image(&*backend.runtime, job);
        until_cancelled(&job.cancel, image).await?;
        self.run_container(&backend, job, digest).await
    }

    async fn ensure_target_image(
        &self,
        runtime: &dyn ContainerRuntime,
        job: &Job,
    ) -> anyhow::Result<()> {
        if let JobImage::Pull(image) = &job.image {
            self.resolve_image(runtime, image).await?;
        }
        Ok(())
    }

    async fn remove_new_container(&self, job: &Job, targets: &[ShortId]) {
        for &target in targets {
            let runtime = self.runtime(target);
            if let Err(err) = runtime.remove_container(&job.container).await {
                error!(container = %job.container, target = %target, "failed to remove the new container: {err:#}");
            }
        }
    }

    async fn stop_old_on_targets(
        &self,
        job: &Job,
        targets: &[ShortId],
    ) -> Vec<(ShortId, Vec<ContainerName>)> {
        if job.spec.host_port.is_none() {
            return Vec::new();
        }
        let mut stopped = Vec::new();
        for &target in targets {
            let containers = self.stop_old_containers(target, job.app).await;
            stopped.push((target, containers));
        }
        stopped
    }

    async fn stop_old_containers(&self, target: ShortId, app: ShortId) -> Vec<ContainerName> {
        let runtime = self.runtime(target);
        let label = match app_label(app) {
            Ok(label) => label,
            Err(err) => {
                error!(app = %app, "failed to name the old containers: {err:#}");
                return Vec::new();
            }
        };
        let running = match runtime.list_containers(&label).await {
            Ok(containers) => containers
                .into_iter()
                .filter(|container| container.state == "running")
                .filter_map(|container| container.name.parse().ok())
                .collect::<Vec<_>>(),
            Err(err) => {
                error!(app = %app, "failed to list the old containers: {err:#}");
                return Vec::new();
            }
        };
        for container in &running {
            if let Err(err) = runtime
                .stop_container(container, Duration::from_secs(10))
                .await
            {
                error!(container = %container, target = %target, "failed to stop the old container: {err:#}");
            }
        }
        running
    }

    async fn restart_stopped(&self, stopped: &[(ShortId, Vec<ContainerName>)]) {
        for (target, containers) in stopped {
            let runtime = self.runtime(*target);
            for container in containers {
                if let Err(err) = runtime.start_container(container).await {
                    error!(container = %container, target = %target, "failed to start the old container again: {err:#}");
                }
            }
        }
    }

    /// Pulls or builds the image of the deployment, and returns the reference that pins it.
    async fn prepare_image(&self, job: &Job) -> anyhow::Result<String> {
        let deployment = job.deployment;
        match &job.image {
            JobImage::Pull(image) => {
                self.store
                    .set_status(deployment, DeploymentStatus::Deploying)
                    .await?;
                let digest = self.resolve_image(&*job.backend.runtime, image);
                until_cancelled(&job.cancel, digest).await
            }
            JobImage::Build(source) => {
                self.store
                    .set_status(deployment, DeploymentStatus::Building)
                    .await?;
                let runtime = &*job.backend.runtime;
                let id = self
                    .build(runtime, job.app, deployment, source, &job.cancel)
                    .await?;
                self.store
                    .set_status(deployment, DeploymentStatus::Deploying)
                    .await?;
                Ok(id)
            }
            JobImage::Compose(_) => bail!("a Compose deployment has no image of its own"),
        }
    }

    /// Writes a warning into the deployment for every path that the image declares as
    /// `VOLUME` and the app does not mount. Docker gives such a path a new anonymous volume in
    /// every container, so its data does not reach the next deployment. A database app is
    /// left out: the platform mounts its data directory itself.
    async fn warn_unmounted_volumes(&self, job: &Job, digest: &str) -> anyhow::Result<()> {
        if job.spec.database.is_some() {
            return Ok(());
        }
        let Some(info) = job.backend.runtime.inspect_image(&digest.parse()?).await? else {
            return Ok(());
        };
        let paths = unmounted_volumes(&info.volumes, &job.spec.volumes);
        if paths.is_empty() {
            return Ok(());
        }
        let message = format!(
            "warning: the image declares {} as VOLUME without a mounted volume; data written \
             there is lost on the next deployment",
            paths.join(", ")
        );
        self.store.set_message(job.deployment, &message).await
    }

    /// The present image of a pinned reference, which needs no pull.
    async fn present_image(
        runtime: &dyn ContainerRuntime,
        image: &ImageRef,
    ) -> anyhow::Result<Option<ImageInfo>> {
        match runtime.inspect_image(image).await? {
            Some(info) if pinned(image) => Ok(Some(info)),
            // An image id names a built image, which no registry has.
            None if image.as_str().starts_with("sha256:") => {
                bail!("the image {image} is no longer present")
            }
            _ => Ok(None),
        }
    }

    /// Pulls the image unless it is present, and returns the reference that pins it: a
    /// repository digest, or the image id of an image that has none.
    async fn resolve_image(
        &self,
        runtime: &dyn ContainerRuntime,
        image: &ImageRef,
    ) -> anyhow::Result<String> {
        let info = match Self::present_image(runtime, image).await? {
            Some(info) => info,
            None => {
                let auth = self.registry_auth_for_image(image.as_str()).await?;
                runtime.pull_image_with_auth(image, auth.as_ref()).await?;
                runtime
                    .inspect_image(image)
                    .await?
                    .ok_or_else(|| anyhow!("the image {image} is missing after its pull"))?
            }
        };
        let prefix = format!("{}@", image.repository());
        let digest = info
            .repo_digests
            .iter()
            .find(|digest| digest.starts_with(&prefix))
            .or_else(|| info.repo_digests.first())
            .cloned()
            .unwrap_or(info.id);
        Ok(digest)
    }

    async fn run_container(
        &self,
        backend: &Backend,
        job: &Job,
        digest: &str,
    ) -> anyhow::Result<()> {
        let (runtime, name) = (&*backend.runtime, &job.container);
        let app_label = app_label(job.app)?;
        let network = ensure_shared_network(runtime).await?;
        let spec = self
            .build_container_spec(job, name, digest, runtime, &app_label, &network)
            .await?;
        job.ensure_active()?;
        runtime.create_container(&spec).await?;
        runtime.start_container(name).await?;
        let healthy = self.wait_healthy(runtime, name, &job.spec);
        until_cancelled(&job.cancel, healthy).await?;
        // The database step has its own time limit. It must not stop halfway, because it changes
        // the data that the old container uses again.
        self.prepare_database(backend, job, name).await?;
        self.restore_first(backend, job, name).await
    }

    /// Loads the data of a new database before its first container serves. No old container uses
    /// the data, so a cancellation can stop the restore at any point.
    async fn restore_first(
        &self,
        backend: &Backend,
        job: &Job,
        name: &ContainerName,
    ) -> anyhow::Result<()> {
        let Some(restore) = &job.restore else {
            return Ok(());
        };
        let restored = self.restore_new_database(job.app, restore, (&backend.runtime, name));
        until_cancelled(&job.cancel, restored).await?;
        // The restore of Redis sets the AOF aside, so the AOF is turned on again.
        self.prepare_database(backend, job, name).await
    }

    /// The step of a database engine between the health check of a new container and its
    /// switch: MongoDB joins its replica set, and an archiving Redis turns its AOF on.
    async fn prepare_database(
        &self,
        backend: &Backend,
        job: &Job,
        name: &ContainerName,
    ) -> anyhow::Result<()> {
        let engine = job.spec.database.as_deref();
        if super::mongo::replica_set(engine, job.app_target) {
            return self
                .ensure_replica_set(job.app, &*backend.runtime, name, job.spec.port)
                .await;
        }
        if engine == Some("redis") && super::wal::archives(engine, job.app_target) {
            return self.ensure_aof(job.app, &backend.runtime, name).await;
        }
        Ok(())
    }

    async fn build_container_spec(
        &self,
        job: &Job,
        name: &ContainerName,
        digest: &str,
        runtime: &dyn ContainerRuntime,
        app_label: &AppName,
        network: &NetworkName,
    ) -> anyhow::Result<ContainerSpec> {
        let mut env = self.effective_env(job).await?;
        let user = job.database_user();
        env.extend(self.database_env(&user, runtime).await?);
        // The archive is derived at deploy time, so a database that ran before archiving gets
        // it on its next deployment without a change of its stored spec.
        let archive = super::wal::archives(job.spec.database.as_deref(), job.app_target);
        // The prune policy holds the log rotation limits of every new container.
        let log_limits = self.prune_policy().await?;
        Ok(ContainerSpec {
            name: name.clone(),
            image: digest.parse()?,
            env,
            labels: BTreeMap::from([
                (APP_LABEL.to_string(), app_label.to_string()),
                (DEPLOYMENT_LABEL.to_string(), job.deployment.to_string()),
            ]),
            network: Some(network.clone()),
            volumes: super::wal::container_volumes(job.app, &job.spec, archive)?,
            restart: job.spec.restart,
            limits: job.spec.limits,
            publish: Some(job.spec.port),
            host_port: job.spec.host_port,
            aliases: vec![app_host(job.app)],
            extra_networks: Vec::new(),
            log_max_size: log_limits.container_log_max_size,
            log_max_file: log_limits.container_log_max_file,
            command: database_command(job.spec.database.as_deref(), archive),
        })
    }

    async fn effective_env(&self, job: &Job) -> anyhow::Result<Vec<EnvVar>> {
        self.effective_env_for(job.app, job.deployment, &job.spec, &job.env)
            .await
    }

    async fn resolve_environment_vars(&self, spec: &AppSpec) -> anyhow::Result<Vec<EnvVar>> {
        let Some(env_id) = spec.environment_id else {
            return Ok(Vec::new());
        };
        if let Some(env) = self.store.environment(env_id).await? {
            if Some(env.project_id) != spec.project_id {
                bail!("environment does not match app project");
            }
        } else {
            bail!("environment not found");
        }
        let env_stored = self.store.environment_vars(env_id).await?;
        self.open_env(env_id, &env_stored)
    }

    async fn effective_env_for(
        &self,
        app: ShortId,
        deployment: ShortId,
        spec: &AppSpec,
        stored_env: &[StoredEnv],
    ) -> anyhow::Result<Vec<EnvVar>> {
        let mut vars = if let Some(config) = &spec.git_config {
            self.fetch_git_config_env(app, deployment, spec, config)
                .await?
        } else {
            Vec::new()
        };
        for &group_id in &spec.env_groups {
            let group_stored = self.store.env_group_vars(group_id).await?;
            let group_vars = self.open_env(group_id, &group_stored)?;
            merge_env_vars(&mut vars, group_vars);
        }
        let env_vars = self.resolve_environment_vars(spec).await?;
        merge_env_vars(&mut vars, env_vars);
        let panel_env = self.open_env(app, stored_env)?;
        merge_env_vars(&mut vars, panel_env);
        Ok(vars)
    }

    async fn fetch_git_config_env(
        &self,
        app: ShortId,
        deployment: ShortId,
        spec: &AppSpec,
        config: &r3v3rs3_api::platform::GitConfigFile,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let (repo, default_branch, connection) = match &config.repository {
            Some(repo) => (
                repo.clone(),
                config.branch.clone().unwrap_or_else(GitRef::main),
                None,
            ),
            None => match &spec.source {
                AppSource::Git {
                    repository,
                    branch,
                    connection,
                    ..
                } => (repository.clone(), branch.clone(), *connection),
                AppSource::Compose {
                    repository: Some(repository),
                    branch,
                    connection,
                    ..
                } => (repository.clone(), branch.clone(), *connection),
                AppSource::Compose {
                    repository: None, ..
                }
                | AppSource::Image { .. } => {
                    bail!("git_config requires repository for image or inline compose apps");
                }
            },
        };
        let branch = config.branch.as_ref().unwrap_or(&default_branch);
        let checkout_dir = self.build_dir.join(format!("git-env-{deployment}"));
        let credential = self.git_credential(app, connection).await?;
        let content = self
            .fetch_file(
                &repo,
                branch,
                credential.as_ref(),
                &config.path,
                &checkout_dir,
            )
            .await;
        if let Err(err) = remove_dir(&checkout_dir).await {
            error!(dir = %checkout_dir.display(), "failed to remove a configuration checkout: {err}");
        }
        let parsed = r3v3rs3_api::platform::parse_env_file(&content?);
        let vars = parsed
            .into_iter()
            .map(|(key, value)| EnvVar { key, value })
            .collect();
        Ok(vars)
    }

    /// Checks out `branch` into `dir` and reads the text file `path` of it.
    async fn fetch_file(
        &self,
        repo: &RepoUrl,
        branch: &GitRef,
        credential: Option<&GitCredential>,
        path: &RelPath,
        dir: &Path,
    ) -> anyhow::Result<String> {
        tokio::fs::create_dir_all(dir).await?;
        self.fetcher
            .fetch(repo, Revision::Branch(branch), credential, dir)
            .await?;
        read_text(&real_file(dir, path)?)
            .await
            .with_context(|| format!("failed to read git config file: {path}"))
    }

    fn open_env(&self, app: ShortId, env: &[StoredEnv]) -> anyhow::Result<Vec<EnvVar>> {
        env.iter()
            .map(|var| {
                Ok(EnvVar {
                    key: var.key.parse()?,
                    value: self.open_value(app, var)?,
                })
            })
            .collect()
    }
}

fn merge_env_vars(target: &mut Vec<EnvVar>, new_vars: Vec<EnvVar>) {
    for var in new_vars {
        if let Some(existing) = target.iter_mut().find(|v| v.key == var.key) {
            existing.value = var.value;
        } else {
            target.push(var);
        }
    }
}

impl Platform {
    /// The connection of the database that the app uses, as the environment of the container.
    /// The app and the database are on the shared network, so the app reaches the database and
    /// its replicas by their host names and container ports.
    async fn database_env(
        &self,
        user: &DatabaseUser<'_>,
        runtime: &dyn ContainerRuntime,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let Some(db_id) = user.spec.uses_database else {
            return Ok(Vec::new());
        };
        let db = self.app(db_id).await?;
        let Some(engine) = db.spec.database.clone() else {
            bail!("the app {} is not a database", db.name);
        };
        let info = r3v3rs3_api::platform::engine_info(&engine)
            .ok_or_else(|| anyhow!("the engine {} is not in the database catalog", engine))?;
        if db.target != user.target {
            bail!(
                "the database {} runs on another target than the app",
                db.name
            );
        }
        ensure_database_running(runtime, db_id, &db.name).await?;
        let credentials = self.database_credentials(&db, user, &info).await?;
        let replicas = self.running_replicas(db_id, runtime).await;
        let primary = (app_host(db_id), db.spec.port);
        connection_env(connection_values(&info, &primary, &credentials, &replicas))
    }

    /// The account that the app connects with: its tenant on a shared server, or the root
    /// account of a database of its own project environment.
    async fn database_credentials(
        &self,
        db: &AppEntry,
        user: &DatabaseUser<'_>,
        info: &r3v3rs3_api::platform::EngineInfo,
    ) -> anyhow::Result<super::tenant::Credentials> {
        if super::tenant::is_shared(db) {
            let (project, environment) = (user.spec.project_id, user.spec.environment_id);
            let tenant = super::tenant::tenant_name(user.app, project, environment);
            return self.ensure_tenant(db.id, &tenant).await;
        }
        Self::check_database_scope(db, user)?;
        let password = self.open_password(db.id, info).await?;
        Ok(super::tenant::Credentials::root(info, password))
    }

    fn check_database_scope(db: &AppEntry, user: &DatabaseUser<'_>) -> anyhow::Result<()> {
        if db.spec.project_id != user.spec.project_id
            || db.spec.environment_id != user.spec.environment_id
        {
            bail!(
                "the database {} belongs to a different project or environment",
                db.name
            );
        }
        Ok(())
    }

    /// Opens the password of the database, which its creation stored as a secret variable.
    pub async fn open_password(
        &self,
        db_id: ShortId,
        info: &r3v3rs3_api::platform::EngineInfo,
    ) -> anyhow::Result<String> {
        let stored = self.store.env(db_id).await?;
        match stored
            .iter()
            .find(|var| var.key.as_str() == info.password_env)
        {
            Some(var) => self.open_value(db_id, var),
            None => Ok(String::new()),
        }
    }

    /// The running read replicas of the database, with the container port of each.
    async fn running_replicas(
        &self,
        db_id: ShortId,
        runtime: &dyn ContainerRuntime,
    ) -> Vec<(ShortId, u16)> {
        let Ok(apps) = self.store.apps().await else {
            return Vec::new();
        };
        let mut replicas = Vec::new();
        for app in apps {
            if app.spec.replica_of == Some(db_id)
                && ensure_database_running(runtime, app.id, &app.name)
                    .await
                    .is_ok()
            {
                replicas.push((app.id, app.spec.port));
            }
        }
        replicas
    }

    async fn run_pre_deploy_hook(&self, job: &Job, digest: &str) -> anyhow::Result<()> {
        let Some(cmd) = pre_deploy_command(&job.spec) else {
            return Ok(());
        };
        info!(app = %job.app, deployment = %job.deployment, command = %cmd, "running pre-deploy hook");
        let backend = self.backend(job.app_target);
        let runtime = &*backend.runtime;
        let hook_name = hook_container(job)?;
        let app_label = app_label(job.app)?;
        let network = ensure_shared_network(runtime).await?;
        let mut spec = self
            .build_container_spec(job, &hook_name, digest, runtime, &app_label, &network)
            .await?;
        spec.publish = None;
        spec.host_port = None;
        // The hook container must not answer for the app on the network of the app.
        spec.aliases.clear();
        spec.restart = RestartPolicy::No;
        spec.command = Some(vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            cmd.to_string(),
        ]);
        let _ = runtime.remove_container(&hook_name).await;
        job.ensure_active()?;
        let result = self.run_hook_container(job, runtime, &spec).await;
        if let Err(err) = runtime.remove_container(&hook_name).await {
            error!(container = %hook_name, "failed to remove the hook container: {err:#}");
        }
        result
    }

    async fn run_hook_container(
        &self,
        job: &Job,
        runtime: &dyn ContainerRuntime,
        spec: &ContainerSpec,
    ) -> anyhow::Result<()> {
        runtime.create_container(spec).await?;
        runtime.start_container(&spec.name).await?;
        let exit = Self::wait_hook_exit(runtime, &spec.name, self.timing.health_timeout);
        until_cancelled(&job.cancel, exit).await
    }

    async fn run_post_deploy_hook(&self, job: &Job) {
        let Some(hooks) = &job.spec.lifecycle_hooks else {
            return;
        };
        let Some(cmd) = hooks
            .post_deploy
            .as_deref()
            .filter(|c| !c.trim().is_empty())
        else {
            return;
        };
        let Ok(name) = proxy::container_name(job.app, job.deployment) else {
            return;
        };
        let runtime = &*self.backend(job.app_target).runtime;
        let env = match self.effective_env(job).await {
            Ok(vars) => vars
                .iter()
                .map(|v| format!("{}={}", v.key.as_str(), v.value))
                .collect(),
            Err(_) => Vec::new(),
        };
        let command = vec!["/bin/sh".to_string(), "-c".to_string(), cmd.to_string()];
        info!(app = %job.app, deployment = %job.deployment, command = %cmd, "running post-deploy hook");
        if let Err(err) = runtime.exec_capture(&name, command, env).await {
            warn!(app = %job.app, deployment = %job.deployment, "post-deploy hook failed: {err:#}");
        }
    }

    async fn wait_hook_exit(
        runtime: &dyn ContainerRuntime,
        name: &ContainerName,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let info = runtime
                .inspect_container(name)
                .await?
                .ok_or_else(|| anyhow!("the hook container {name} disappeared"))?;
            if !info.running {
                if info.exit_code != 0 {
                    let log = log_tail(runtime, name).await;
                    bail!("pre-deploy hook exited with code {}{log}", info.exit_code);
                }
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                let log = log_tail(runtime, name).await;
                bail!(
                    "pre-deploy hook timed out after {} seconds{log}",
                    timeout.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Waits until the container passes its health check. A stopped container fails at once.
    async fn wait_healthy(
        &self,
        runtime: &dyn ContainerRuntime,
        name: &ContainerName,
        spec: &AppSpec,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + self.timing.health_timeout;
        loop {
            let info = runtime
                .inspect_container(name)
                .await?
                .ok_or_else(|| anyhow!("the container {name} disappeared"))?;
            if !info.running {
                let log = log_tail(runtime, name).await;
                bail!(
                    "the container stopped with exit code {}{log}",
                    info.exit_code
                );
            }
            let port = info.port_on_host(spec.port);
            if let Some(port) = port
                && probe(port, spec.health_check_path.as_deref(), &self.timing).await
            {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                let log = log_tail(runtime, name).await;
                bail!(
                    "the app did not pass its health check in {} seconds{log}",
                    self.timing.health_timeout.as_secs()
                );
            }
            tokio::time::sleep(self.timing.health_interval).await;
        }
    }

    /// Removes the containers that a serving deployment replaced, after the drain period, and
    /// ends its job. A Compose deployment has no drain period, because Compose stopped the old
    /// container already.
    async fn remove_replaced(&self, job: &Job) -> anyhow::Result<()> {
        let compose = matches!(job.image, JobImage::Compose(_));
        if !compose {
            tokio::time::sleep(self.timing.drain).await;
        }
        for target in job.spec.targets_or_default(job.app_target) {
            let backend = self.backend(target);
            let keep = &job.container;
            if let Err(err) = self.remove_old(&backend, job.app, keep, compose).await {
                // The deployment serves already, so only the log shows the failed cleanup.
                error!(app = %job.app, target = %target, "failed to remove the old containers: {err:#}");
            }
            if compose {
                let app_dir = self.compose_dir.join(job.app.to_string());
                let dir = app_dir.join(job.deployment.to_string());
                if let Err(err) = backend.compose.retain(&app_dir, &dir).await {
                    error!(app = %job.app, target = %target, "failed to remove the old checkouts: {err:#}");
                }
            }
        }
        self.store.end_deployment(job.deployment, unix_ms()).await
    }

    /// Removes the app from the targets that left its target list.
    async fn leave_targets(&self, job: &Job, left: &[ShortId]) {
        for &target in left {
            if let Err(err) = self.leave_target(&self.backend(target), job.app).await {
                // The deployment serves already, so only the log shows the failed cleanup.
                error!(app = %job.app, target = %target, "failed to remove the app from a target that left its list: {err:#}");
            }
        }
    }

    async fn leave_target(&self, backend: &Backend, app: ShortId) -> anyhow::Result<()> {
        self.leave_compose_project(backend, app).await?;
        self.remove_runtime_resources(&*backend.runtime, app).await
    }

    /// Removes the containers of the earlier deployments, also those of another source kind
    /// after a change of the app source.
    async fn remove_old(
        &self,
        backend: &Backend,
        app: ShortId,
        keep: &ContainerName,
        compose: bool,
    ) -> anyhow::Result<()> {
        self.remove_containers(&*backend.runtime, app, Some(keep))
            .await?;
        if !compose {
            self.remove_compose_project(backend, app).await?;
        }
        Ok(())
    }

    /// Stops and removes every container of an app except `keep`.
    pub(super) async fn remove_containers(
        &self,
        runtime: &dyn ContainerRuntime,
        app: ShortId,
        keep: Option<&ContainerName>,
    ) -> anyhow::Result<()> {
        let containers = runtime.list_containers(&app_label(app)?).await?;
        for container in containers {
            let name = container
                .name
                .trim_start_matches('/')
                .parse::<ContainerName>()?;
            if Some(&name) == keep {
                continue;
            }
            runtime
                .stop_container(&name, self.timing.stop_timeout)
                .await?;
            runtime.remove_container(&name).await?;
        }
        Ok(())
    }

    /// Removes the containers, the network, the Compose project and the built images of an app.
    pub(super) async fn remove_app_resources(
        &self,
        backend: &Backend,
        app: ShortId,
    ) -> anyhow::Result<()> {
        self.remove_compose_project(backend, app).await?;
        self.remove_runtime_resources(&*backend.runtime, app).await
    }

    /// Removes the containers, the network and the built images of an app.
    async fn remove_runtime_resources(
        &self,
        runtime: &dyn ContainerRuntime,
        app: ShortId,
    ) -> anyhow::Result<()> {
        self.remove_containers(runtime, app, None).await?;
        runtime.remove_network(&app_network(app)?).await?;
        self.remove_builds(runtime, app).await
    }
}

fn needs_approval(spec: &AppSpec) -> Option<&'static str> {
    if spec.require_approval {
        return Some("Waiting for manual approval");
    }
    if let Some(window) = spec.deploy_window.as_deref() {
        let now = OffsetDateTime::now_utc();
        let hour = now.hour() as u32;
        let minute = now.minute() as u32;
        if !r3v3rs3_api::platform::is_within_deploy_window(window, hour, minute) {
            return Some("Outside deploy window");
        }
    }
    None
}

fn apply_target_ref(spec: &mut AppSpec, target_ref: Option<&GitRef>) {
    let Some(target) = target_ref else {
        return;
    };
    match &mut spec.source {
        AppSource::Git { branch, .. } | AppSource::Compose { branch, .. } => {
            *branch = target.clone();
        }
        AppSource::Image { image } => {
            let repo = image.repository();
            if let Ok(new_image) = format!("{repo}:{target}").parse::<ImageRef>() {
                *image = new_image;
            }
        }
    }
}

/// The branch of the saved app when a deployment runs another branch or a tag.
fn overridden_branch<'a>(saved: &'a AppSpec, deployed: &AppSpec) -> Option<&'a str> {
    let branch = saved.source_branch()?;
    (deployed.source_branch() != Some(branch)).then(|| branch.as_str())
}

/// The last lines of the container log, for a failure message.
async fn log_tail(runtime: &dyn ContainerRuntime, name: &ContainerName) -> String {
    match runtime.logs(name, LOG_TAIL).await {
        Ok(log) if !log.trim().is_empty() => format!("\n{}", log.trim_end()),
        Ok(_) => String::new(),
        Err(err) => format!("\nthe log is not readable: {err:#}"),
    }
}

/// Whether a reference names one image version, so that a present image needs no pull.
fn pinned(image: &ImageRef) -> bool {
    image.as_str().contains('@') || image.as_str().starts_with("sha256:")
}

/// The value of the app label. It is the app id, because an app can be renamed.
fn app_label(app: ShortId) -> anyhow::Result<AppName> {
    Ok(app.to_string().parse()?)
}

/// The network of every app and database container of the platform, like the shared network
/// of other deployment platforms. Each container answers on it to its host name, so an app
/// reaches a database, and an administration app such as phpMyAdmin reaches a server, by name.
pub(crate) const SHARED_NETWORK: &str = "r3v3rs3-shared";

/// Creates the shared network on the target when it is missing.
async fn ensure_shared_network(runtime: &dyn ContainerRuntime) -> anyhow::Result<NetworkName> {
    let network: NetworkName = SHARED_NETWORK.parse()?;
    runtime
        .ensure_network(&network, &SHARED_NETWORK.parse()?)
        .await?;
    Ok(network)
}

/// The `VOLUME` paths of an image that no mount of the app covers, in the image's order. Docker
/// treats `/data/` and `/data` as one path, but a mount on a parent path does not cover a
/// `VOLUME` on a child path: Docker still gives the child an anonymous volume.
fn unmounted_volumes(declared: &[String], mounts: &[VolumeMount]) -> Vec<String> {
    let trim = |path: &str| path.trim_end_matches('/').to_owned();
    declared
        .iter()
        .map(|path| trim(path))
        .filter(|path| {
            !mounts
                .iter()
                .any(|mount| trim(mount.target.as_str()) == *path)
        })
        .collect()
}

/// The network of an app before the shared network. A removed app still removes it.
fn app_network(app: ShortId) -> anyhow::Result<NetworkName> {
    Ok(app_host(app).parse()?)
}

/// The host name of the containers of an app on the shared network.
pub(crate) fn app_host(app: ShortId) -> String {
    format!("{RESOURCE_PREFIX}{app}")
}

/// The connection values as container environment variables.
fn connection_env(values: Vec<(String, String)>) -> anyhow::Result<Vec<EnvVar>> {
    let mut env = Vec::with_capacity(values.len());
    for (key, value) in values {
        env.push(EnvVar {
            key: key.parse()?,
            value,
        });
    }
    Ok(env)
}

/// Checks a published port once. With a path, the app must answer the HTTP request with 2xx or
/// 3xx. Without a path, the connection must stay open: the Docker userland proxy accepts a
/// connection before the app listens, and then closes it at once.
async fn probe(port: u16, path: Option<&str>, timing: &Timing) -> bool {
    let check = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        match path {
            Some(path) => http_status_ok(&mut stream, path, port).await,
            None => stays_open(&mut stream).await,
        }
    };
    matches!(
        tokio::time::timeout(timing.probe_timeout, check).await,
        Ok(Ok(true))
    )
}

async fn http_status_ok(stream: &mut TcpStream, path: &str, port: u16) -> std::io::Result<bool> {
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: r3v3rs3\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut line = Vec::new();
    let mut buf = [0u8; 256];
    while !line.contains(&b'\n') && line.len() < MAX_STATUS_LINE {
        let read = stream.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        line.extend_from_slice(&buf[..read]);
    }
    let status = String::from_utf8_lossy(&line)
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok());
    Ok(status.is_some_and(|code| (200..400).contains(&code)))
}

async fn stays_open(stream: &mut TcpStream) -> std::io::Result<bool> {
    let mut buf = [0u8; 1];
    match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await {
        // The app waits for a request.
        Err(_) => Ok(true),
        // The app sent a banner.
        Ok(Ok(read)) => Ok(read > 0),
        Ok(Err(err)) => Err(err),
    }
}

/// Fails while no container of the database runs.
async fn ensure_database_running(
    runtime: &dyn ContainerRuntime,
    db_id: ShortId,
    name: &AppName,
) -> anyhow::Result<()> {
    let running = runtime
        .list_containers(&app_label(db_id)?)
        .await?
        .iter()
        .any(|container| container.state == "running");
    if running {
        Ok(())
    } else {
        bail!("the database {name} is not running")
    }
}

/// The start command of a Redis container. Redis keeps its users in the ACL file of its data
/// volume, so the tenants and a new root password survive a restart of the container. A
/// server that loads an ACL file ignores `--requirepass` and opens its default user without a
/// password, so the first start writes the default user from `REDIS_PASSWORD` (its SHA-256
/// hash) into the file; later starts keep the user of the file, like the other engines keep
/// their root password in their data. A Redis without the variable starts without a password,
/// as before. The entrypoint runs the server as the `redis` user, which must own the file.
const REDIS_START: &str = "f=/data/users.acl; touch \"$f\" && \
if ! grep -q '^user default ' \"$f\"; then \
if [ -n \"$REDIS_PASSWORD\" ]; then \
echo \"user default on #$(printf %s \"$REDIS_PASSWORD\" | sha256sum | cut -d' ' -f1) ~* &* +@all\"; \
else echo 'user default on nopass ~* &* +@all'; fi >> \"$f\"; fi && \
chown redis:redis \"$f\" && exec docker-entrypoint.sh redis-server --aclfile \"$f\"";

/// The start command of a database container. Redis reads its password in the shell, so the
/// container spec never holds it. PostgreSQL archives its WAL when `archive` is set: the
/// archive volume belongs to root when Docker creates it, so the shell gives it to the
/// `postgres` user before the entrypoint drops its rights.
pub fn database_command(engine: Option<&str>, archive: bool) -> Option<Vec<String>> {
    let script = match engine {
        Some("redis") if archive => super::aof::AOF_START,
        Some("redis") => REDIS_START,
        Some("postgres") if archive => super::wal::POSTGRES_ARCHIVE_START,
        Some("mysql" | "mariadb") if archive => return Some(super::binlog::binlog_command()),
        Some("mongodb") if archive => super::mongo::MONGO_REPLICA_START,
        _ => return None,
    };
    Some(vec!["sh".to_string(), "-c".to_string(), script.to_string()])
}

/// The environment entries of a database connection: the variables of the engine,
/// DATABASE_URL, and read replica URLs, for the host name and the container port of the
/// database on its network.
fn connection_values(
    info: &r3v3rs3_api::platform::EngineInfo,
    (host, port): &(String, u16),
    credentials: &super::tenant::Credentials,
    replicas: &[(ShortId, u16)],
) -> Vec<(String, String)> {
    let mut values = vec![
        (format!("{}_HOST", info.env_prefix), host.clone()),
        (format!("{}_PORT", info.env_prefix), port.to_string()),
        (
            format!("{}_USER", info.env_prefix),
            credentials.user.clone(),
        ),
        (
            format!("{}_PASSWORD", info.env_prefix),
            credentials.password.clone(),
        ),
    ];
    if !credentials.database.is_empty() {
        values.push((
            format!("{}_DATABASE", info.env_prefix),
            credentials.database.clone(),
        ));
    }
    if let Some(prefix) = &credentials.key_prefix {
        values.push((format!("{}_PREFIX", info.env_prefix), prefix.clone()));
    }
    let url = format_url(info, host, *port, credentials);
    values.push(("DATABASE_URL".to_string(), url));
    values.extend(replica_values(info, credentials, replicas));
    values
}

/// The read replica entries of a database connection: the first replica as the read
/// address, and every replica in `DATABASE_READ_URLS`.
fn replica_values(
    info: &r3v3rs3_api::platform::EngineInfo,
    credentials: &super::tenant::Credentials,
    replicas: &[(ShortId, u16)],
) -> Vec<(String, String)> {
    let Some(&(first, read_port)) = replicas.first() else {
        return Vec::new();
    };
    let read_host = app_host(first);
    let read_url = format_url(info, &read_host, read_port, credentials);
    let all_urls = replicas
        .iter()
        .map(|&(replica, port)| format_url(info, &app_host(replica), port, credentials))
        .collect::<Vec<_>>()
        .join(",");
    vec![
        ("DATABASE_READ_URL".to_string(), read_url.clone()),
        ("DATABASE_REPLICA_URL".to_string(), read_url),
        (format!("{}_READ_HOST", info.env_prefix), read_host),
        (
            format!("{}_READ_PORT", info.env_prefix),
            read_port.to_string(),
        ),
        ("DATABASE_READ_URLS".to_string(), all_urls),
    ]
}

pub(crate) fn format_url(
    info: &r3v3rs3_api::platform::EngineInfo,
    host: &str,
    port: u16,
    credentials: &super::tenant::Credentials,
) -> String {
    let super::tenant::Credentials {
        user,
        password,
        database,
        database_in_url,
        ..
    } = credentials;
    let url = match (user.is_empty(), *database_in_url) {
        (true, _) => format!("{}://{host}:{port}", info.url_scheme),
        (false, true) => format!(
            "{}://{user}:{password}@{host}:{port}/{database}",
            info.url_scheme
        ),
        (false, false) => format!("{}://{user}:{password}@{host}:{port}", info.url_scheme),
    };
    with_direct_connection(&info.url_scheme, url, *database_in_url)
}

/// A MongoDB URL connects to the named member only. A driver that discovers the replica set
/// follows the member name, the alias on the shared network, which a client outside that
/// network cannot resolve (MongoDB connection string option `directConnection`).
fn with_direct_connection(scheme: &str, url: String, has_path: bool) -> String {
    match (scheme, has_path) {
        ("mongodb", true) => format!("{url}?directConnection=true"),
        ("mongodb", false) => format!("{url}/?directConnection=true"),
        _ => url,
    }
}

#[cfg(test)]
mod tests {
    use super::super::build::KEPT_BUILDS;
    use super::super::compose::OVERRIDE_FILE;
    use super::super::fake::{COMMIT, DIGEST, FakeCompose, FakeFetcher, FakeRuntime};
    use super::super::remote_tests::route_port;
    use super::super::tests::{TempDir, platform_with, request};
    use super::*;
    use crate::build::compose::{ComposePort, DockerCompose};
    use crate::command::ServerCommand;
    use r3v3rs3_api::platform::{
        AppDashboardSection, AppRequest, ComposeNodeKind, EnvEntry, PlatformConfig,
    };

    /// Installs the embedded engine catalog for the tests that connect apps to a database.
    fn catalog() {
        let catalog: r3v3rs3_api::platform::EnginesCatalog =
            serde_json::from_str(include_str!("../../../r3v3rs3/data/engines.json")).unwrap();
        r3v3rs3_api::platform::install_engines(catalog);
    }
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    /// An app server on 127.0.0.1 that answers every request with `status`.
    async fn app_server(status: u16) -> anyhow::Result<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Ok(port)
    }

    struct Setup {
        platform: Arc<Platform>,
        runtime: Arc<FakeRuntime>,
        fetcher: Arc<FakeFetcher>,
        compose: Arc<FakeCompose>,
        app: AppEntry,
        dir: TempDir,
    }

    /// A platform with the image app `shop`, whose container answers its health check.
    async fn setup() -> anyhow::Result<Setup> {
        setup_with(request("shop")).await
    }

    /// A platform with the app of `request`, whose container answers its health check.
    async fn setup_with(app: AppRequest) -> anyhow::Result<Setup> {
        setup_timed(app, |_| ()).await
    }

    /// `setup_with` with the test durations that `change` sets.
    async fn setup_timed(
        app: AppRequest,
        change: impl FnOnce(&mut Timing),
    ) -> anyhow::Result<Setup> {
        // Most tests read no proxy snapshots.
        let (command, _) = mpsc::channel(1);
        setup_on(command, app, change).await
    }

    /// `setup_timed` on a platform that sends its proxies and its notifications to `command`.
    async fn setup_on(
        command: mpsc::Sender<ServerCommand>,
        mut app: AppRequest,
        change: impl FnOnce(&mut Timing),
    ) -> anyhow::Result<Setup> {
        let config = PlatformConfig {
            proxy_ports: vec!["http".into()],
            ..Default::default()
        };
        let (mut platform, runtime, dir) = platform_with(&config, command).await?;
        change(&mut platform.timing);
        let fetcher = Arc::new(FakeFetcher::default());
        platform.fetcher = fetcher.clone();
        let compose = Arc::new(FakeCompose::new(runtime.clone()));
        platform.compose = compose.clone();
        let platform = Arc::new(platform);
        runtime.state().host_port = app_server(200).await?;
        app.spec.health_check_path = Some("/healthz".into());
        let app = platform.add_app(app, 1).await?;
        Ok(Setup {
            platform,
            runtime,
            fetcher,
            compose,
            app,
            dir,
        })
    }

    /// The app `stack` whose service `web` of `compose.yaml` on the branch `release` receives
    /// the requests.
    fn compose_request() -> anyhow::Result<AppRequest> {
        let mut stack = request("stack");
        stack.spec.source = compose_source()?;
        Ok(stack)
    }

    fn compose_source() -> anyhow::Result<AppSource> {
        Ok(AppSource::Compose {
            connection: None,
            repository: Some("https://git.example.com/team/stack.git".parse()?),
            branch: "release".parse()?,
            file: None,
            service: "web".parse()?,
            compose_yaml: None,
        })
    }

    fn project(setup: &Setup) -> String {
        format!("r3v3rs3-{}", setup.app.id)
    }

    fn checkout_dir(setup: &Setup, deployment: &DeploymentEntry) -> std::path::PathBuf {
        let app = setup.platform.compose_dir.join(setup.app.id.to_string());
        app.join(deployment.id.to_string())
    }

    #[tokio::test]
    async fn a_compose_deployment_recreates_the_traffic_service() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        let first = deploy_mode(&setup, "blue").await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        assert_eq!(first.commit_sha.as_deref(), Some(COMMIT));
        assert!(first.image_digest.is_none());
        let project = project(&setup);
        {
            let compose = setup.compose.state();
            let calls = [format!("config {project}"), format!("up {project}")];
            assert_eq!(compose.calls, calls);
            assert_eq!(compose.env, [("MODE".to_string(), "blue".to_string())]);
        }
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
        let written = std::fs::read(checkout_dir(&setup, &first).join(OVERRIDE_FILE))?;
        assert!(!String::from_utf8(written)?.contains("blue"));

        let second = deploy_mode(&setup, "green").await?;
        assert_eq!(second.status, DeploymentStatus::Running);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);
        let first = setup.platform.deployment(first.id).await?;
        assert_eq!(first.status, DeploymentStatus::Superseded);
        assert!(!checkout_dir(&setup, &first).exists());
        assert!(
            checkout_dir(&setup, &second)
                .join("src/compose.yaml")
                .exists()
        );
        assert!(setup.runtime.state().pruned.contains(&(project, false)));
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_compose_deployment_rolls_back_to_previous_checkout_and_container()
    -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        let first = deploy_mode(&setup, "blue").await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
        assert!(checkout_dir(&setup, &first).exists());

        setup.runtime.state().host_port = app_server(503).await?;
        let failed = deploy_mode(&setup, "green").await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);

        let first = setup.platform.deployment(first.id).await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
        assert!(checkout_dir(&setup, &first).exists());
        assert!(!checkout_dir(&setup, &failed).exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_compose_file_that_publishes_a_port_fails_before_up() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        let published = ComposePort {
            target: 5432,
            published: Some("5432".into()),
            host_ip: None,
        };
        setup.compose.state().extra_ports = vec![("db".into(), published)];
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        let message = failed.message.clone().context("message")?;
        assert!(
            message.contains("the service db publishes its port 5432"),
            "{message}"
        );
        assert_eq!(setup.compose.state().calls.len(), 1);
        assert!(!checkout_dir(&setup, &failed).exists());

        setup.compose.state().extra_ports.clear();
        setup.compose.state().up_error = Some("pull access denied".into());
        let failed = deploy(&setup).await?;
        let message = failed.message.context("message")?;
        assert!(message.contains("pull access denied"), "{message}");
        assert!(setup.runtime.names().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_compose_rollback_checks_out_the_old_commit() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        let first = deploy_mode(&setup, "blue").await?;
        deploy_mode(&setup, "green").await?;
        let rollback = setup.platform.rollback(first.id, "bob").await?;
        let rollback = finished(&setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Running);
        assert_eq!(rollback.commit_sha, first.commit_sha);
        let revisions = setup
            .fetcher
            .state()
            .fetched
            .iter()
            .map(|(_, revision, _)| revision.clone())
            .collect::<Vec<_>>();
        assert_eq!(revisions, ["release", "release", COMMIT]);
        assert_eq!(setup.compose.state().env[0].1, "blue");

        setup.fetcher.state().error = Some("repository not found".into());
        let failed = deploy(&setup).await?;
        assert!(failed.commit_sha.is_none());
        let err = setup.platform.rollback(failed.id, "bob").await.unwrap_err();
        assert!(matches!(
            err.downcast::<Error>()?,
            Error::RollbackUnavailable { .. }
        ));
        Ok(())
    }

    /// The services that the architecture graph of the app shows, in the order of their names.
    async fn graph_services(setup: &Setup) -> anyhow::Result<Vec<String>> {
        let graph = setup.platform.app_topology(setup.app.id).await?;
        let nodes = graph.nodes.into_iter();
        let services = nodes.filter(|node| node.kind == ComposeNodeKind::Service);
        let mut names = services.map(|node| node.name).collect::<Vec<_>>();
        names.sort();
        Ok(names)
    }

    /// Gives the repository a Compose file with the services `web` and `db`, and a link at `path`
    /// to a Compose file of the host.
    fn link_host_file(setup: &Setup, path: &str) -> std::io::Result<()> {
        let host = setup.dir.0.join("host.yaml");
        std::fs::write(&host, "services:\n  leaked: {}\n")?;
        let mut fetch = setup.fetcher.state();
        fetch.compose_file = Some("services:\n  web: {}\n  db: {}\n".into());
        fetch.links = vec![(path.into(), host)];
        Ok(())
    }

    /// Saves another Compose file of the repository without a deployment.
    async fn save_compose_file(setup: &Setup, path: &str) -> anyhow::Result<()> {
        let mut app = compose_request()?;
        if let AppSource::Compose { file, .. } = &mut app.spec.source {
            *file = Some(path.parse()?);
        }
        setup.platform.update_app(setup.app.id, app, 2).await?;
        Ok(())
    }

    /// Requirement: the graph shows the running services, so a Compose file of a repository comes
    /// from the checkout that runs. A saved `file` that did not deploy yet is not read, also when
    /// it is a link to a file of the host, because every account can read the graph.
    #[tokio::test]
    async fn the_graph_shows_the_compose_file_of_the_running_checkout() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        assert!(graph_services(&setup).await?.is_empty());

        link_host_file(&setup, "link.yaml").expect("a link to a file of the host");
        let running = deploy(&setup).await?;
        assert_eq!(graph_services(&setup).await?, ["db", "web"]);

        save_compose_file(&setup, "link.yaml").await?;
        assert_eq!(graph_services(&setup).await?, ["db", "web"]);

        // A restored server has the app and its deployment, but no checkout.
        std::fs::remove_dir_all(checkout_dir(&setup, &running))?;
        assert!(graph_services(&setup).await?.is_empty());
        Ok(())
    }

    /// The attack: a service can mount its checkout and replace the Compose file after the
    /// deployment with a link to a file of the host, which every account could then read in the
    /// graph.
    #[tokio::test]
    async fn the_graph_does_not_follow_a_link_out_of_the_checkout() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        let running = deploy(&setup).await?;
        let host = setup.dir.0.join("host.yaml");
        std::fs::write(&host, "services:\n  leaked: {}\n")?;
        let file = checkout_dir(&setup, &running).join("src/compose.yaml");
        std::fs::remove_file(&file)?;
        std::os::unix::fs::symlink(&host, &file)?;

        let graph = graph_services(&setup).await;
        let message = format!("{:#}", graph.expect_err("a refused Compose file"));
        assert!(!message.contains("leaked"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_compose_app_takes_its_project_down() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        deploy(&setup).await?;
        setup.platform.delete_app(setup.app.id).await?;
        let project = project(&setup);
        assert!(
            setup
                .compose
                .state()
                .calls
                .contains(&format!("down {project}"))
        );
        assert!(setup.runtime.state().pruned.contains(&(project, true)));
        assert!(setup.runtime.names().is_empty());
        let app_dir = setup.platform.compose_dir.join(setup.app.id.to_string());
        assert!(!app_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn a_new_source_kind_removes_the_containers_of_the_old_one() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        let mut app = request("shop");
        app.spec.health_check_path = Some("/healthz".into());
        app.spec.source = compose_source()?;
        setup
            .platform
            .update_app(setup.app.id, app.clone(), 2)
            .await?;
        let stack = deploy(&setup).await?;
        assert_eq!(setup.runtime.names(), [container_of(&setup, &stack)]);

        app.spec.source = request("shop").spec.source;
        setup.platform.update_app(setup.app.id, app, 3).await?;
        let image = deploy(&setup).await?;
        assert_eq!(setup.runtime.names(), [container_of(&setup, &image)]);
        let down = format!("down {}", project(&setup));
        assert!(setup.compose.state().calls.contains(&down));
        Ok(())
    }

    /// A Compose file whose traffic service publishes a port itself, which the override replaces.
    /// The image comes from the repository's GHCR mirror, which `mirror-images.yml` fills, so
    /// the CI runners stay below the unauthenticated Docker Hub pull rate limit.
    const DOCKER_COMPOSE_FILE: &str = "services:\n  web:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n    ports: [\"18080:80\"]\n  sidecar:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n";

    /// The app `stack` on the real Docker Engine, with a checkout that holds
    /// [`DOCKER_COMPOSE_FILE`].
    async fn docker_setup() -> anyhow::Result<Setup> {
        docker_setup_with(DOCKER_COMPOSE_FILE, 80).await
    }

    /// The app `stack` on the real Docker Engine, serving `port` of the service `web` of `file`.
    async fn docker_setup_with(file: &str, port: u16) -> anyhow::Result<Setup> {
        let (command, _) = mpsc::channel(1);
        let (mut platform, runtime, dir) =
            platform_with(&PlatformConfig::default(), command).await?;
        let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
        platform.local = Arc::new(super::super::docker_runtime(&host)?);
        platform.compose = Arc::new(DockerCompose::new(host));
        platform.timing.health_timeout = Duration::from_secs(60);
        let fetcher = Arc::new(FakeFetcher::default());
        fetcher.state().compose_file = Some(file.into());
        platform.fetcher = fetcher.clone();
        let compose = Arc::new(FakeCompose::new(runtime.clone()));
        let platform = Arc::new(platform);
        let mut app = compose_request()?;
        app.spec.port = port;
        app.spec.health_check_path = Some("/health".into());
        let app = platform.add_app(app, 1).await?;
        Ok(Setup {
            platform,
            runtime,
            fetcher,
            compose,
            app,
            dir,
        })
    }

    #[tokio::test]
    #[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
    async fn a_compose_app_runs_on_the_docker_engine() -> anyhow::Result<()> {
        let setup = docker_setup().await?;
        let result = compose_on_docker(&setup).await;
        let deleted = setup.platform.delete_app(setup.app.id).await;
        result?;
        deleted?;
        let app_dir = setup.platform.compose_dir.join(setup.app.id.to_string());
        assert!(!app_dir.exists());
        Ok(())
    }

    /// Saves `command` as the pre-deploy command of the app of `setup`.
    async fn set_pre_deploy(setup: &Setup, command: &str) -> anyhow::Result<()> {
        let mut spec = setup.app.spec.clone();
        spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
            pre_deploy: Some(command.into()),
            post_deploy: None,
        });
        let request = AppRequest {
            name: setup.app.name.clone(),
            target: setup.app.target,
            spec,
        };
        setup.platform.update_app(setup.app.id, request, 3).await?;
        Ok(())
    }

    /// The pre-deploy command of an app runs before its new version starts. For a Compose app
    /// that is before `up`, in a one-off container of the traffic service that has the name of
    /// the hook container of the deployment.
    #[tokio::test]
    async fn a_compose_deployment_runs_its_pre_deploy_command_before_the_services()
    -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        set_pre_deploy(&setup, "bin/migrate --force").await?;
        let entry = deploy(&setup).await?;
        assert_eq!(entry.status, DeploymentStatus::Running, "{entry:?}");
        let project = project(&setup);
        let calls = ["config", "run", "up"].map(|call| format!("{call} {project}"));
        let compose = setup.compose.state();
        assert_eq!(compose.calls, calls);
        let hook = format!("r3v3rs3-hook-{}-{}", setup.app.id, entry.id);
        assert_eq!(compose.runs, [format!("web {hook} bin/migrate --force")]);
        Ok(())
    }

    /// A pre-deploy command that fails stops the deployment: the new services never start and
    /// the services of the previous deployment keep running.
    #[tokio::test]
    async fn a_failed_pre_deploy_command_keeps_the_previous_compose_services() -> anyhow::Result<()>
    {
        let setup = setup_with(compose_request()?).await?;
        let first = deploy(&setup).await?;
        assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");

        set_pre_deploy(&setup, "bin/migrate --force").await?;
        setup.compose.state().run_error = Some("exit status 3".into());
        let second = deploy(&setup).await?;
        assert_eq!(second.status, DeploymentStatus::Failed, "{second:?}");
        let message = second.message.clone().unwrap_or_default();
        assert!(message.contains("pre-deploy hook"), "{message}");
        let names = setup.runtime.names();
        assert!(names.contains(&container_of(&setup, &first)), "{names:?}");
        assert!(!names.contains(&container_of(&setup, &second)), "{names:?}");
        Ok(())
    }

    /// A web server of busybox that answers the health check, with a shell for the command.
    const HOOK_COMPOSE_FILE: &str = "services:\n  web:\n    image: mirror.gcr.io/library/busybox:1.38.0\n    command: [\"sh\", \"-c\", \"mkdir -p /www && echo ok > /www/health && exec httpd -f -p 8080 -h /www\"]\n";

    /// `docker compose run` must give the command the variables of the deployment and report
    /// its exit code: a command that fails stops the deployment before a service starts and
    /// leaves no container, and one that passes lets the deployment serve.
    #[tokio::test]
    #[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
    async fn a_compose_pre_deploy_command_runs_on_the_docker_engine() -> anyhow::Result<()> {
        let setup = docker_setup_with(HOOK_COMPOSE_FILE, 8080).await?;
        let result = pre_deploy_on_docker(&setup).await;
        let deleted = setup.platform.delete_app(setup.app.id).await;
        result?;
        deleted?;
        Ok(())
    }

    async fn pre_deploy_on_docker(setup: &Setup) -> anyhow::Result<()> {
        set_pre_deploy(setup, "test \"$MODE\" = green").await?;
        let blue = deploy_mode(setup, "blue").await?;
        anyhow::ensure!(blue.status == DeploymentStatus::Failed, "{blue:?}");
        let message = blue.message.clone().unwrap_or_default();
        anyhow::ensure!(message.contains("pre-deploy hook"), "{message}");
        let docker = &setup.platform.local;
        let hook: ContainerName = format!("r3v3rs3-hook-{}-{}", setup.app.id, blue.id).parse()?;
        let web: ContainerName = container_of(setup, &blue).parse()?;
        anyhow::ensure!(docker.inspect_container(&hook).await?.is_none(), "hook");
        anyhow::ensure!(docker.inspect_container(&web).await?.is_none(), "web");

        let green = deploy_mode(setup, "green").await?;
        anyhow::ensure!(green.status == DeploymentStatus::Running, "{green:?}");
        Ok(())
    }

    /// A traffic service that needs the network of the host, such as a TURN server, runs with
    /// `network_mode: host`. Docker publishes none of its ports, so the deployment must check
    /// and route the app port on 127.0.0.1 itself.
    const HOST_NETWORK_COMPOSE_FILE: &str = "services:\n  web:\n    image: ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3\n    network_mode: host\n    command: [\"--port\", \"18181\"]\n";

    #[tokio::test]
    #[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
    async fn a_host_network_compose_service_passes_its_health_check_on_the_docker_engine()
    -> anyhow::Result<()> {
        let setup = docker_setup_with(HOST_NETWORK_COMPOSE_FILE, 18181).await?;
        let result = deploy(&setup).await;
        let deleted = setup.platform.delete_app(setup.app.id).await;
        let deployment = result?;
        deleted?;
        anyhow::ensure!(
            deployment.status == DeploymentStatus::Running,
            "{deployment:?}"
        );
        Ok(())
    }

    async fn compose_on_docker(setup: &Setup) -> anyhow::Result<()> {
        let blue = deploy_mode(setup, "blue").await?;
        anyhow::ensure!(blue.status == DeploymentStatus::Running, "{blue:?}");
        check_whoami(setup, &blue, "MODE=blue").await?;
        let green = deploy_mode(setup, "green").await?;
        anyhow::ensure!(green.status == DeploymentStatus::Running, "{green:?}");
        check_whoami(setup, &green, "MODE=green").await?;
        let blue = container_of(setup, &blue).parse()?;
        anyhow::ensure!(
            setup
                .platform
                .local
                .inspect_container(&blue)
                .await?
                .is_none()
        );
        Ok(())
    }

    /// Checks that the traffic container publishes only its port on 127.0.0.1, and that the
    /// variable of the app reached it.
    async fn check_whoami(
        setup: &Setup,
        deployment: &DeploymentEntry,
        expected: &str,
    ) -> anyhow::Result<()> {
        let name = container_of(setup, deployment).parse()?;
        let info = setup
            .platform
            .local
            .inspect_container(&name)
            .await?
            .context("the traffic container")?;
        anyhow::ensure!(info.published.len() == 1, "{:?}", info.published);
        let port = info.published[&80];
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"GET /?env=true HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await?;
        anyhow::ensure!(reply.contains(expected), "{reply}");
        Ok(())
    }

    /// The app `site` that builds `app/Dockerfile` of the branch `release`.
    fn git_request() -> anyhow::Result<AppRequest> {
        let mut site = request("site");
        site.spec.source = AppSource::Git {
            connection: None,
            repository: "https://git.example.com/team/site.git".parse()?,
            branch: "release".parse()?,
            context: "app".parse()?,
            dockerfile: "Dockerfile".parse()?,
        };
        Ok(site)
    }

    /// The tags of the images that the deployments of the app built.
    fn built_tags(setup: &Setup) -> Vec<String> {
        let prefix = format!("r3v3rs3/{}:", setup.app.id);
        let state = setup.runtime.state();
        state
            .images
            .keys()
            .filter(|name| name.starts_with(&prefix))
            .cloned()
            .collect()
    }

    fn tar_entries(archive: &[u8]) -> anyhow::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in tar::Archive::new(archive).entries()? {
            names.push(entry?.path()?.to_string_lossy().into_owned());
        }
        Ok(names)
    }

    /// The BuildKit settings of the app reach the runtime, and a failed BuildKit build fails the
    /// deployment instead of a silent build without BuildKit.
    #[tokio::test]
    async fn a_buildkit_app_builds_with_its_settings_and_fails_visibly() -> anyhow::Result<()> {
        let mut request = git_request()?;
        let buildkit = r3v3rs3_api::platform::BuildKitConfig {
            enabled: true,
            ..Default::default()
        };
        request.spec.buildkit = Some(buildkit.clone());
        let setup = setup_with(request).await?;
        let deployment = deploy(&setup).await?;
        assert_eq!(deployment.status, DeploymentStatus::Running);
        assert_eq!(
            setup.runtime.state().builds[0].buildkit.as_ref(),
            Some(&buildkit)
        );
        setup.runtime.state().build_error = Some("BuildKit build failed".into());
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        assert!(
            failed
                .message
                .as_deref()
                .is_some_and(|message| message.contains("BuildKit build failed")),
            "{failed:?}"
        );
        assert_eq!(setup.runtime.state().builds.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn a_git_deployment_builds_its_image_from_the_checkout() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        let deployment = deploy(&setup).await?;
        assert_eq!(deployment.status, DeploymentStatus::Running);
        assert_eq!(deployment.commit_sha.as_deref(), Some(COMMIT));
        assert_eq!(
            setup.fetcher.state().fetched,
            [(
                "https://git.example.com/team/site.git".to_string(),
                "release".to_string(),
                None
            )]
        );
        let state = setup.runtime.state();
        let [build] = state.builds.as_slice() else {
            bail!("one build expected");
        };
        assert_eq!(
            build.tag,
            format!("r3v3rs3/{}:{}", setup.app.id, deployment.id)
        );
        assert_eq!(build.dockerfile, "Dockerfile");
        let entries = tar_entries(&build.context)?;
        assert!(
            entries.iter().any(|name| name == "Dockerfile"),
            "{entries:?}"
        );
        assert!(
            !entries.iter().any(|name| name.contains(".git")),
            "{entries:?}"
        );
        assert_eq!(
            deployment.image_digest.as_deref(),
            Some(state.images[&build.tag].id.as_str())
        );
        assert!(
            !setup
                .platform
                .build_dir
                .join(deployment.id.to_string())
                .exists()
        );
        Ok(())
    }

    /// The tokens of the fetches, in their order.
    fn fetched_tokens(setup: &Setup) -> Vec<Option<String>> {
        let state = setup.fetcher.state();
        state
            .fetched
            .iter()
            .map(|(_, _, token)| token.clone())
            .collect()
    }

    const TOKEN: &str = "ghp_s3cr3tT0ken";

    /// Whether the database file holds `needle` in plain text.
    fn database_contains(setup: &Setup, needle: &str) -> anyhow::Result<bool> {
        let database = std::fs::read(setup.dir.0.join(super::super::DATABASE_FILE))?;
        let needle = needle.as_bytes();
        Ok(database.windows(needle.len()).any(|w| w == needle))
    }

    #[tokio::test]
    async fn a_git_token_is_one_word_of_printable_ascii() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        for invalid in ["", "two words", "line\nbreak", &"x".repeat(4097)] {
            let result = setup.platform.set_git_token(setup.app.id, invalid).await;
            let err = result.unwrap_err().downcast::<Error>()?;
            assert!(matches!(err, Error::InvalidContainerSpec { .. }));
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_git_token_reaches_only_the_clone() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        let app = setup.platform.set_git_token(setup.app.id, TOKEN).await?;
        assert!(app.git_token_set);
        assert!(!serde_json::to_string(&app)?.contains(TOKEN));
        // The database holds only the sealed token.
        assert!(!database_contains(&setup, TOKEN)?);
        deploy(&setup).await?;

        let app = setup.platform.delete_git_token(setup.app.id).await?;
        assert!(!app.git_token_set);
        deploy(&setup).await?;
        let credential = format!("x-access-token:{TOKEN}");
        assert_eq!(fetched_tokens(&setup), [Some(credential), None]);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_build_fails_the_deployment_without_a_container() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        setup.runtime.state().build_error = Some("RUN make exited with 2".into());
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        let message = failed.message.context("message")?;
        assert!(message.contains("RUN make exited with 2"), "{message}");
        assert_eq!(failed.commit_sha.as_deref(), Some(COMMIT));

        setup.runtime.state().build_error = None;
        setup.fetcher.state().error = Some("repository not found".into());
        let failed = deploy(&setup).await?;
        let message = failed.message.context("message")?;
        assert!(message.contains("repository not found"), "{message}");
        assert!(failed.commit_sha.is_none());
        assert!(setup.runtime.names().is_empty());
        assert!(
            !setup
                .platform
                .build_dir
                .join(failed.id.to_string())
                .exists()
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_the_newest_built_images_stay() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        let first = deploy(&setup).await?;
        let mut last = first.clone();
        for _ in 0..KEPT_BUILDS + 1 {
            last = deploy(&setup).await?;
        }
        let tags = built_tags(&setup);
        assert_eq!(tags.len(), KEPT_BUILDS, "{tags:?}");
        assert!(tags.contains(&format!("r3v3rs3/{}:{}", setup.app.id, last.id)));

        // The image of the first deployment is gone, so its rollback fails.
        let rollback = setup.platform.rollback(first.id, "bob").await?;
        let rollback = finished(&setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Failed);
        let message = rollback.message.context("message")?;
        assert!(message.contains("no longer present"), "{message}");

        setup.platform.delete_app(setup.app.id).await?;
        assert!(built_tags(&setup).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_rollback_starts_a_kept_build_without_a_new_build() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        let first = deploy(&setup).await?;
        deploy(&setup).await?;
        let rollback = setup.platform.rollback(first.id, "bob").await?;
        let rollback = finished(&setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Running);
        assert_eq!(rollback.image_digest, first.image_digest);
        assert_eq!(setup.runtime.state().builds.len(), 2);
        Ok(())
    }

    /// Waits until the pipeline of the app has ended, and returns the deployment. The deadline
    /// covers a real Docker Engine, which pulls and starts containers on a slow CI runner.
    async fn finished(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while tokio::time::Instant::now() < deadline {
            let busy = setup.platform.busy_apps().contains(&setup.app.id);
            let entry = setup
                .platform
                .store
                .deployment(id)
                .await?
                .context("entry")?;
            if !busy {
                return Ok(entry);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("the deployment {id} did not end")
    }

    async fn deploy(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
        let entry = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        assert_eq!(entry.status, DeploymentStatus::Queued);
        finished(setup, entry.id).await
    }

    fn container_of(setup: &Setup, deployment: &DeploymentEntry) -> String {
        format!("r3v3rs3-{}-{}", setup.app.id, deployment.id)
    }

    /// Waits until no app of `apps` runs a pipeline, and returns the deployment.
    async fn settled(
        platform: &Arc<Platform>,
        apps: &[ShortId],
        id: ShortId,
    ) -> anyhow::Result<DeploymentEntry> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while tokio::time::Instant::now() < deadline {
            let busy = apps.iter().any(|app| platform.busy_apps().contains(app));
            let entry = platform.store.deployment(id).await?.context("entry")?;
            if !busy {
                return Ok(entry);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("the deployment {id} did not end")
    }

    /// A platform with the fake fetcher, the fake Compose and a healthy health check port.
    async fn setup_platform() -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, TempDir)> {
        let (command, _) = mpsc::channel(1);
        let (mut platform, runtime, dir) =
            platform_with(&PlatformConfig::default(), command).await?;
        platform.fetcher = Arc::new(FakeFetcher::default());
        platform.compose = Arc::new(FakeCompose::new(runtime.clone()));
        let platform = Arc::new(platform);
        runtime.state().host_port = app_server(200).await?;
        Ok((platform, runtime, dir))
    }

    /// A platform whose database app `main-db` runs with a secret password, and the app
    /// `app-db` that uses it. With `in_project`, both belong to one project environment, so
    /// the app connects as root; without it, `main-db` is a shared server and the app
    /// connects as its tenant.
    async fn setup_with_database(
        in_project: bool,
    ) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir, u16)> {
        catalog();
        let (platform, runtime, dir) = setup_platform().await?;
        let scope = if in_project {
            test_project(&platform, "Shop").await?
        } else {
            (None, None)
        };
        let (db_app, host_port) = running_database(&platform, scope).await?;
        let mut app = request("app-db");
        (app.spec.project_id, app.spec.environment_id) = scope;
        app.spec.uses_database = Some(db_app.id);
        app.spec.health_check_path = Some("/healthz".into());
        let linked = platform.add_app(app, 2).await?;
        Ok((platform, runtime, linked, dir, host_port))
    }

    /// A project with one environment, as the project and the environment of an app.
    async fn test_project(
        platform: &Platform,
        name: &str,
    ) -> anyhow::Result<(Option<ShortId>, Option<ShortId>)> {
        let spec = r3v3rs3_api::platform::ProjectSpec {
            name: name.to_string(),
            description: None,
            default_environments: vec!["production".to_string()],
        };
        let project = platform.create_project(spec, 1).await?;
        Ok((Some(project.id), Some(project.environments[0].id)))
    }

    /// Deploys the database app `main-db` with the root password `s3cret`, and returns it
    /// with its host port.
    async fn running_database(
        platform: &Arc<Platform>,
        scope: (Option<ShortId>, Option<ShortId>),
    ) -> anyhow::Result<(AppEntry, u16)> {
        let mut db = request("main-db");
        (db.spec.project_id, db.spec.environment_id) = scope;
        db.spec.port = 5432;
        db.spec.database = Some("postgres".to_string());
        let host_port = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        db.spec.host_port = Some(host_port);
        db.spec.health_check_path = Some("/healthz".into());
        let db_app = platform.add_app(db, 1).await?;
        platform
            .set_env(
                db_app.id,
                vec![EnvEntry {
                    key: "POSTGRES_PASSWORD".parse()?,
                    value: Some("s3cret".into()),
                    secret: true,
                }],
            )
            .await?;
        let db_entry = platform
            .deploy(db_app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        settled(platform, &[db_app.id], db_entry.id).await?;
        Ok((db_app, host_port))
    }

    /// Deploys an app and fails unless the deployment runs.
    async fn deploy_running(
        platform: &Arc<Platform>,
        app: ShortId,
        db: ShortId,
    ) -> anyhow::Result<()> {
        let entry = platform
            .deploy(app, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(platform, &[db, app], entry.id).await?;
        anyhow::ensure!(entry.status == DeploymentStatus::Running, "{entry:?}");
        Ok(())
    }

    /// A platform on the Docker Engine of `DOCKER_HOST`, as the real Docker tests use it.
    async fn docker_platform() -> anyhow::Result<(Arc<Platform>, TempDir)> {
        let (command, _) = mpsc::channel(1);
        let (mut platform, _fake, dir) = platform_with(&PlatformConfig::default(), command).await?;
        let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
        platform.local = Arc::new(super::super::docker_runtime(&host)?);
        platform.timing.health_timeout = Duration::from_secs(60);
        Ok((Arc::new(platform), dir))
    }

    /// Adds an image app of the Redis image and deploys it until it runs.
    async fn running_redis(
        platform: &Arc<Platform>,
        name: &str,
        configure: impl FnOnce(&mut AppRequest),
    ) -> anyhow::Result<(AppEntry, DeploymentEntry)> {
        let mut request = request(name);
        request.spec.source = AppSource::Image {
            image: "mirror.gcr.io/library/redis:8-alpine".parse()?,
        };
        request.spec.port = 6379;
        configure(&mut request);
        let app = platform.add_app(request, 1).await?;
        if app.spec.database.is_some() {
            let password = EnvEntry {
                key: "REDIS_PASSWORD".parse()?,
                value: Some("s3cret0123".into()),
                secret: true,
            };
            platform.set_env(app.id, vec![password]).await?;
        }
        let entry = platform
            .deploy(app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(platform, &[app.id], entry.id).await?;
        anyhow::ensure!(entry.status == DeploymentStatus::Running, "{entry:?}");
        Ok((app, entry))
    }

    /// Runs a Redis ping in the container of the deployment and checks the answer.
    async fn ping_from(
        platform: &Arc<Platform>,
        app: &AppEntry,
        deployment: &DeploymentEntry,
        ping: String,
    ) -> anyhow::Result<()> {
        let command = vec!["sh".to_string(), "-c".to_string(), ping];
        let name = proxy::container_name(app.id, deployment.id)?;
        let output = platform
            .local
            .exec_capture(&name, command, Vec::new())
            .await?;
        let output = String::from_utf8_lossy(&output);
        anyhow::ensure!(output.trim() == "PONG", "{output}");
        Ok(())
    }

    /// An app that uses the database and an app that uses none both reach the server.
    async fn check_shared_network(platform: &Arc<Platform>, db: ShortId) -> anyhow::Result<()> {
        let (app, deployment) = running_redis(platform, "cache-client", |request| {
            request.spec.uses_database = Some(db);
        })
        .await?;
        // The injected host is the name of the database on the shared network, and the tenant
        // account of the app signs in over it.
        let ping = "redis-cli -h \"$REDIS_HOST\" -p \"$REDIS_PORT\" --user \"$REDIS_USER\" \
                    --pass \"$REDIS_PASSWORD\" --no-auth-warning ping";
        ping_from(platform, &app, &deployment, ping.to_string()).await?;

        // An administration app such as phpMyAdmin uses no database, yet it reaches the server
        // by its host name with the root account, as on other platforms.
        let (admin, deployment) = running_redis(platform, "cache-admin", |_| {}).await?;
        let ping = format!(
            "redis-cli -h {} -p 6379 --pass s3cret0123 --no-auth-warning ping",
            app_host(db)
        );
        ping_from(platform, &admin, &deployment, ping).await
    }

    /// Deletes the apps before the databases that they use. The shared network stays, as it
    /// does in production: other Docker tests run in parallel and keep containers on it, so
    /// Docker refuses to remove it while they run.
    async fn remove_test_apps(platform: &Arc<Platform>) -> anyhow::Result<()> {
        let mut apps = platform.store.apps().await?;
        apps.sort_by_key(|app| app.spec.database.is_some());
        for app in apps {
            platform.delete_app(app.id).await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "needs a Docker Engine; run with make test-runtime-docker"]
    async fn apps_share_a_network_on_the_docker_engine() -> anyhow::Result<()> {
        catalog();
        let (platform, _dir) = docker_platform().await?;
        let checks = match running_redis(&platform, "cache-db", |request| {
            request.spec.database = Some("redis".into());
        })
        .await
        {
            Ok((db, _)) => check_shared_network(&platform, db.id).await,
            Err(err) => Err(err),
        };
        // A failed check reports its own error; the cleanup still runs.
        let cleanup = remove_test_apps(&platform).await;
        checks.and(cleanup)
    }

    #[tokio::test]
    async fn a_deployment_injects_the_connection_of_its_database() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let entry = platform
            .deploy(linked.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(&platform, &[db_id, linked.id], entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Running);

        let created = runtime
            .state()
            .specs
            .last()
            .cloned()
            .context("the created container")?;
        // The app and the database are on the shared network, and the database answers to its
        // host name there: the published port of the host is not reachable from a container.
        let shared: NetworkName = SHARED_NETWORK.parse()?;
        assert_eq!(created.network.as_ref(), Some(&shared));
        assert!(created.extra_networks.is_empty());
        assert_eq!(created.aliases, vec![app_host(linked.id)]);
        let db_spec = runtime
            .state()
            .specs
            .iter()
            .find(|spec| spec.labels.get(APP_LABEL) == Some(&db_id.to_string()))
            .cloned()
            .context("the database container")?;
        assert_eq!(db_spec.aliases, vec![app_host(db_id)]);
        assert_eq!(db_spec.network.as_ref(), Some(&shared));
        let db_host = app_host(db_id);
        let env = |key: &str| {
            created
                .env
                .iter()
                .find(|var| var.key.as_str() == key)
                .map(|var| var.value.clone())
        };
        assert_eq!(
            env("DATABASE_URL").as_deref(),
            Some(&*format!(
                "postgres://postgres:s3cret@{db_host}:5432/postgres"
            ))
        );
        assert_eq!(env("POSTGRES_HOST").as_deref(), Some(db_host.as_str()));
        assert_eq!(env("POSTGRES_PORT").as_deref(), Some("5432"));
        assert_eq!(env("POSTGRES_USER").as_deref(), Some("postgres"));
        assert_eq!(env("POSTGRES_PASSWORD").as_deref(), Some("s3cret"));
        assert_eq!(env("POSTGRES_DATABASE").as_deref(), Some("postgres"));

        // A database that an app uses cannot be deleted.
        let err = platform.delete_app(db_id).await.unwrap_err();
        let err = err.downcast::<Error>().context("an api error")?;
        assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");
        Ok(())
    }

    /// The Compose app `stack` of `compose_request` on a platform whose database `main-db` runs
    /// with the root password `s3cret`. Both belong to one project environment, so the app
    /// connects as root. Returns the setup and the id of the database.
    async fn setup_compose_with_database() -> anyhow::Result<(Setup, ShortId)> {
        catalog();
        let setup = setup_with(compose_request()?).await?;
        let scope = test_project(&setup.platform, "Shop").await?;
        let (db, _) = running_database(&setup.platform, scope).await?;
        let mut stack = AppRequest {
            name: setup.app.name.clone(),
            target: setup.app.target,
            spec: setup.app.spec.clone(),
        };
        (stack.spec.project_id, stack.spec.environment_id) = scope;
        stack.spec.uses_database = Some(db.id);
        setup.platform.update_app(setup.app.id, stack, 3).await?;
        Ok((setup, db.id))
    }

    /// The `DATABASE_URL` of `main-db`: the database answers to its host name on the shared
    /// network, on its container port.
    fn database_url(db: ShortId) -> (String, String) {
        let url = format!("postgres://postgres:s3cret@{}:5432/postgres", app_host(db));
        ("DATABASE_URL".to_string(), url)
    }

    /// `uses_database` gives an app the connection of its database. A Compose app must get it
    /// like an image app: as variables that its Compose file can interpolate and that its
    /// traffic service receives, with that service on the shared network, where the database
    /// answers. The values stay out of the override file, which is on the disk.
    #[tokio::test]
    async fn a_compose_deployment_gets_the_connection_of_its_database() -> anyhow::Result<()> {
        let (setup, db) = setup_compose_with_database().await?;
        let entry = deploy(&setup).await?;
        assert_eq!(entry.status, DeploymentStatus::Running, "{entry:?}");
        let env = setup.compose.state().env.clone();
        assert!(env.contains(&database_url(db)));
        assert!(env.contains(&("POSTGRES_HOST".to_string(), app_host(db))));

        let written = std::fs::read(checkout_dir(&setup, &entry).join(OVERRIDE_FILE))?;
        let text = String::from_utf8(written)?;
        assert!(!text.contains("s3cret"));
        let document: serde_json::Value =
            serde_json::from_str(&text.replacen("!override ", "", 1))?;
        let web = &document["services"]["web"];
        let names = web["environment"]
            .as_array()
            .context("the variable names")?;
        assert!(names.contains(&"DATABASE_URL".into()), "{names:?}");
        assert!(web["networks"].get(SHARED_NETWORK).is_some(), "{web}");
        Ok(())
    }

    /// A failed deployment starts the services of the previous one again. They must get the
    /// connection of the database again, or the restored app runs without its database.
    #[tokio::test]
    async fn the_restored_compose_services_keep_the_connection_of_their_database()
    -> anyhow::Result<()> {
        let (setup, db) = setup_compose_with_database().await?;
        let first = deploy(&setup).await?;
        assert_eq!(first.status, DeploymentStatus::Running, "{first:?}");

        setup.runtime.state().host_port = app_server(503).await?;
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        let project = project(&setup);
        let calls = ["config", "up", "config", "up", "up"].map(|call| format!("{call} {project}"));
        {
            let compose = setup.compose.state();
            assert_eq!(compose.calls, calls);
            assert!(compose.env.contains(&database_url(db)));
        }
        let first = container_of(&setup, &first);
        assert!(setup.runtime.names().contains(&first));
        Ok(())
    }

    /// The last captured command ran the tenant script of PostgreSQL with the root password
    /// in its environment, and the script with the passwords left the container again.
    fn assert_tenant_script_ran(runtime: &FakeRuntime) -> anyhow::Result<()> {
        let state = runtime.state();
        let (_, command, env) = state.execs.last().context("the tenant script")?;
        anyhow::ensure!(command.join(" ").contains("psql"), "{command:?}");
        anyhow::ensure!(env == &["PGPASSWORD=s3cret".to_string()], "{env:?}");
        anyhow::ensure!(state.files.is_empty(), "the script stayed in the container");
        Ok(())
    }

    /// The prune policy documents its log limits as the limits of new containers, so a saved
    /// change must reach the container of the next deployment, and a policy without limits
    /// leaves the choice to the runtime.
    #[tokio::test]
    async fn a_new_container_takes_the_log_limits_of_the_prune_policy() -> anyhow::Result<()> {
        use r3v3rs3_api::platform::PrunePolicy;
        let setup = setup().await?;
        let limits = |size: Option<&str>, files: Option<&str>| PrunePolicy {
            container_log_max_size: size.map(str::to_string),
            container_log_max_file: files.map(str::to_string),
            ..PrunePolicy::default()
        };
        let created = |setup: &Setup| -> anyhow::Result<(Option<String>, Option<String>)> {
            let state = setup.runtime.state();
            let spec = state.specs.last().context("the created container")?;
            Ok((spec.log_max_size.clone(), spec.log_max_file.clone()))
        };
        setup
            .platform
            .update_prune_policy(limits(Some("10m"), Some("5")))
            .await?;
        deploy(&setup).await?;
        assert_eq!(
            created(&setup)?,
            (Some("10m".to_string()), Some("5".to_string()))
        );

        setup
            .platform
            .update_prune_policy(limits(None, None))
            .await?;
        deploy(&setup).await?;
        assert_eq!(created(&setup)?, (None, None));
        Ok(())
    }

    /// The DATABASE_URL of the newest container.
    fn last_database_url(runtime: &FakeRuntime) -> anyhow::Result<String> {
        let state = runtime.state();
        let created = state.specs.last().context("the created container")?;
        created
            .env
            .iter()
            .find(|var| var.key.as_str() == "DATABASE_URL")
            .map(|var| var.value.clone())
            .context("DATABASE_URL")
    }

    #[tokio::test]
    async fn an_app_on_a_shared_database_connects_as_its_own_tenant() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        deploy_running(&platform, linked.id, db_id).await?;

        let tenant = super::super::tenant::tenant_name(linked.id, None, None);
        let password = platform
            .tenant_password(db_id, &tenant)
            .await?
            .context("the stored tenant password")?;
        // The app gets its own user and database, never the root account of the server.
        let db_host = app_host(db_id);
        assert_eq!(
            last_database_url(&runtime)?,
            format!("postgres://{tenant}:{password}@{db_host}:5432/{tenant}")
        );
        assert_tenant_script_ran(&runtime)
    }

    #[tokio::test]
    async fn a_second_deployment_keeps_the_password_of_the_tenant() -> anyhow::Result<()> {
        let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let tenant = super::super::tenant::tenant_name(linked.id, None, None);
        deploy_running(&platform, linked.id, db_id).await?;
        let first = platform.tenant_password(db_id, &tenant).await?;
        // The running app keeps working while the next deployment starts.
        deploy_running(&platform, linked.id, db_id).await?;
        assert!(first.is_some());
        assert_eq!(platform.tenant_password(db_id, &tenant).await?, first);
        assert_eq!(platform.tenants(db_id).await?, vec![tenant]);
        Ok(())
    }

    #[tokio::test]
    async fn two_projects_on_one_shared_database_get_two_tenants() -> anyhow::Result<()> {
        let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        // An app of another project may use the shared server.
        let scope = test_project(&platform, "Blog").await?;
        let mut other = request("blog-web");
        (other.spec.project_id, other.spec.environment_id) = scope;
        other.spec.uses_database = Some(db_id);
        other.spec.health_check_path = Some("/healthz".into());
        let other = platform.add_app(other, 3).await?;

        deploy_running(&platform, linked.id, db_id).await?;
        deploy_running(&platform, other.id, db_id).await?;
        let mut expected = vec![
            super::super::tenant::tenant_name(linked.id, None, None),
            super::super::tenant::tenant_name(other.id, scope.0, scope.1),
        ];
        expected.sort();
        assert_eq!(platform.tenants(db_id).await?, expected);
        Ok(())
    }

    #[test]
    fn only_redis_reads_its_password_on_the_start_command() {
        let command = database_command(Some("redis"), true).expect("the redis command");
        let shell = command.join(" ");
        assert!(shell.contains("--aclfile \"$f\""), "{shell}");
        // A file without a default user would open the server without a password.
        assert!(shell.contains("grep -q '^user default '"), "{shell}");
        // The value stays in the environment, out of the container spec.
        assert!(
            shell.contains("printf %s \"$REDIS_PASSWORD\" | sha256sum"),
            "{shell}"
        );
        assert_eq!(database_command(None, true), None);
    }

    /// A MongoDB replica set names its member by the alias on the shared network, which a
    /// client through the published port cannot resolve; with `directConnection=true` the
    /// driver stays on the host it was given (measured with mongosh against mongo:8). The
    /// other engines keep their plain URL.
    #[test]
    fn a_mongodb_url_connects_to_the_given_host_only() {
        catalog();
        let mongo = r3v3rs3_api::platform::engine_info("mongodb").unwrap();
        let mut credentials = super::super::tenant::Credentials {
            user: "root".into(),
            password: "pw".into(),
            database: "admin".into(),
            database_in_url: true,
            key_prefix: None,
        };
        assert_eq!(
            format_url(&mongo, "127.0.0.1", 27017, &credentials),
            "mongodb://root:pw@127.0.0.1:27017/admin?directConnection=true"
        );
        credentials.database_in_url = false;
        assert_eq!(
            format_url(&mongo, "127.0.0.1", 27017, &credentials),
            "mongodb://root:pw@127.0.0.1:27017/?directConnection=true"
        );
        let postgres = r3v3rs3_api::platform::engine_info("postgres").unwrap();
        credentials.database_in_url = true;
        assert_eq!(
            format_url(&postgres, "db", 5432, &credentials),
            "postgres://root:pw@db:5432/admin"
        );
    }

    /// The archive of a PostgreSQL server lives in a volume that only the local target pulls;
    /// on an agent the command must leave archiving off, or the files fill the agent disk.
    #[test]
    fn postgres_archives_its_wal_only_on_the_local_target() {
        assert_eq!(database_command(Some("postgres"), false), None);
        let command = database_command(Some("postgres"), true).expect("the archive command");
        let shell = command.join(" ");
        // A fresh named volume belongs to root, and the server runs as postgres.
        assert!(
            shell.contains("chown postgres:postgres /wal-archive"),
            "{shell}"
        );
        // The pull loop must never read a file that is still being copied.
        assert!(shell.contains("%f.tmp && mv"), "{shell}");
    }

    /// `setup_with_database` with the app deployed once.
    async fn deployed_with_database(
        in_project: bool,
    ) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir, u16)> {
        let (platform, runtime, linked, dir, host_port) = setup_with_database(in_project).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        deploy_running(&platform, linked.id, db_id).await?;
        Ok((platform, runtime, linked, dir, host_port))
    }

    /// Waits until no app of `apps` runs a pipeline.
    async fn idle(platform: &Platform, apps: &[ShortId]) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        while tokio::time::Instant::now() < deadline {
            if !apps.iter().any(|app| platform.busy_apps().contains(app)) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("the apps {apps:?} did not settle")
    }

    #[tokio::test]
    async fn an_administrator_reads_the_root_account_and_every_tenant() -> anyhow::Result<()> {
        let (platform, _runtime, linked, _dir, host_port) = deployed_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let accounts = platform.database_accounts(db_id).await?;
        assert_eq!(
            accounts.root.url,
            format!("postgres://postgres:s3cret@127.0.0.1:{host_port}/postgres")
        );
        assert_eq!(accounts.root.tenant, None);

        let tenant = super::super::tenant::tenant_name(linked.id, None, None);
        let password = platform.tenant_password(db_id, &tenant).await?;
        let [account] = accounts.tenants.as_slice() else {
            bail!("one tenant: {:?}", accounts.tenants);
        };
        assert_eq!(account.tenant.as_deref(), Some(tenant.as_str()));
        assert_eq!(Some(account.password.clone()), password);
        assert_eq!(
            account.url,
            format!(
                "postgres://{tenant}:{}@127.0.0.1:{host_port}/{tenant}",
                account.password
            )
        );
        let expected = r3v3rs3_api::platform::DatabaseTenant {
            name: tenant,
            apps: vec![linked.id],
        };
        assert_eq!(platform.database_tenants(db_id).await?, vec![expected]);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_tenant_password_reaches_the_database_and_redeploys_its_apps()
    -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, host_port) = deployed_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let tenant = super::super::tenant::tenant_name(linked.id, None, None);
        let old = platform.tenant_password(db_id, &tenant).await?;
        let reset = platform
            .reset_database_password(db_id, Some(&tenant), "alice")
            .await?;
        let new = reset.account.password.clone();
        assert_ne!(Some(new.clone()), old);
        assert_eq!(platform.tenant_password(db_id, &tenant).await?, Some(new));
        assert_eq!(reset.redeployed, vec![linked.id]);
        assert!(reset.failed.is_empty());
        assert_tenant_script_ran(&runtime)?;

        // The new deployment of the app connects with the new password.
        idle(&platform, &[db_id, linked.id]).await?;
        // The account names the published port of the host; the app the database network.
        let url = reset.account.url.replace(
            &format!("127.0.0.1:{host_port}"),
            &format!("{}:5432", app_host(db_id)),
        );
        assert_eq!(last_database_url(&runtime)?, url);
        Ok(())
    }

    #[tokio::test]
    async fn a_new_root_password_reaches_the_apps_of_the_project() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let reset = platform
            .reset_database_password(db_id, None, "alice")
            .await?;
        let new = reset.account.password.clone();
        assert_ne!(new, "s3cret");
        // The root script signs in with the old password.
        assert_tenant_script_ran(&runtime)?;
        let info = r3v3rs3_api::platform::engine_info("postgres").context("the engine")?;
        assert_eq!(platform.open_password(db_id, &info).await?, new);
        assert_eq!(reset.redeployed, vec![linked.id]);

        idle(&platform, &[db_id, linked.id]).await?;
        assert_eq!(
            last_database_url(&runtime)?,
            format!(
                "postgres://postgres:{new}@{}:5432/postgres",
                app_host(db_id)
            )
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_root_password_that_the_database_refuses_keeps_the_old_one() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        runtime.state().hook_fail = true;
        assert!(
            platform
                .reset_database_password(db_id, None, "alice")
                .await
                .is_err()
        );
        let info = r3v3rs3_api::platform::engine_info("postgres").context("the engine")?;
        assert_eq!(platform.open_password(db_id, &info).await?, "s3cret");
        Ok(())
    }

    /// The request that keeps an app and removes its database.
    fn without_database(app: &AppEntry) -> r3v3rs3_api::platform::AppRequest {
        let mut spec = app.spec.clone();
        spec.uses_database = None;
        r3v3rs3_api::platform::AppRequest {
            name: app.name.clone(),
            target: app.target,
            spec,
        }
    }

    #[tokio::test]
    async fn only_a_tenant_without_apps_can_be_deleted() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = deployed_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let tenant = super::super::tenant::tenant_name(linked.id, None, None);
        let err = platform.delete_database_tenant(db_id, &tenant).await;
        let err = err.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");

        platform
            .update_app(linked.id, without_database(&linked), 3)
            .await?;
        platform.delete_database_tenant(db_id, &tenant).await?;
        assert!(platform.tenants(db_id).await?.is_empty());
        assert_tenant_script_ran(&runtime)?;

        let err = platform.delete_database_tenant(db_id, &tenant).await;
        let err = err.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::IdNotFound { .. }), "{err}");
        Ok(())
    }

    async fn add_and_deploy_replica(
        platform: &Arc<Platform>,
        db_id: ShortId,
    ) -> anyhow::Result<(ShortId, u16)> {
        let replica_port = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        let primary = platform.app(db_id).await?;
        let mut replica_req = request("db-replica");
        replica_req.spec.project_id = primary.spec.project_id;
        replica_req.spec.environment_id = primary.spec.environment_id;
        replica_req.spec.host_port = Some(replica_port);
        replica_req.spec.replica_of = Some(db_id);
        let replica = platform.add_app(replica_req, 3).await?;
        let rep_dep = platform
            .deploy(replica.id, "alice", DeploymentTrigger::Manual)
            .await?;
        settled(platform, &[db_id, replica.id], rep_dep.id).await?;
        Ok((replica.id, replica_port))
    }

    #[tokio::test]
    async fn a_deployment_injects_read_replicas_connection_urls() -> anyhow::Result<()> {
        let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let (rep_id, _replica_host_port) = add_and_deploy_replica(&platform, db_id).await?;
        let replica_port = platform.app(rep_id).await?.spec.port;

        let entry = platform
            .deploy(linked.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(&platform, &[db_id, rep_id, linked.id], entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Running);

        let created = runtime
            .state()
            .specs
            .last()
            .cloned()
            .context("the created container")?;

        let env = |key: &str| {
            created
                .env
                .iter()
                .find(|var| var.key.as_str() == key)
                .map(|var| var.value.clone())
        };

        let (db_host, replica_host) = (app_host(db_id), app_host(rep_id));
        assert_eq!(
            env("DATABASE_URL").as_deref(),
            Some(&*format!(
                "postgres://postgres:s3cret@{db_host}:5432/postgres"
            ))
        );
        let read_url = format!("postgres://postgres:s3cret@{replica_host}:{replica_port}/postgres");
        assert_eq!(env("DATABASE_READ_URL").as_deref(), Some(read_url.as_str()));
        assert_eq!(
            env("DATABASE_READ_URLS").as_deref(),
            Some(read_url.as_str())
        );
        assert_eq!(
            env("POSTGRES_READ_HOST").as_deref(),
            Some(replica_host.as_str())
        );
        assert_eq!(
            env("POSTGRES_READ_PORT").as_deref(),
            Some(&*replica_port.to_string())
        );
        // The replica is on the shared network too, so the app needs no other network.
        assert!(created.extra_networks.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_primary_database_with_replicas_cannot_be_deleted() -> anyhow::Result<()> {
        let (platform, _runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let (rep_id, _replica_port) = add_and_deploy_replica(&platform, db_id).await?;
        platform.delete_app(linked.id).await?;

        let err = platform.delete_app(db_id).await.unwrap_err();
        let err = err.downcast::<Error>().context("an api error")?;
        assert!(matches!(err, Error::DatabaseInUse { .. }), "{err}");

        platform.delete_app(rep_id).await?;
        platform.delete_app(db_id).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_deployment_of_a_connected_app_fails_while_the_database_is_down() -> anyhow::Result<()>
    {
        let (platform, runtime, linked, _dir, _host_port) = setup_with_database(true).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        let db_entry = platform
            .store
            .deployments(db_id, 1)
            .await?
            .into_iter()
            .next()
            .context("the database deployment")?;
        let db_container: ContainerName = format!("r3v3rs3-{db_id}-{}", db_entry.id).parse()?;
        runtime
            .stop_container(&db_container, Duration::from_secs(1))
            .await?;

        let entry = platform
            .deploy(linked.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(&platform, &[db_id, linked.id], entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Failed);
        let message = entry.message.as_deref().unwrap_or_default();
        assert!(message.contains("is not running"), "{entry:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_deployment_replaces_the_running_container() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy(&setup).await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        assert_eq!(
            first.image_digest.as_deref(),
            Some(&*format!("nginx@{DIGEST}"))
        );
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);

        let second = deploy(&setup).await?;
        assert_eq!(second.status, DeploymentStatus::Running);
        let first = setup
            .platform
            .store
            .deployment(first.id)
            .await?
            .context("first")?;
        assert_eq!(first.status, DeploymentStatus::Superseded);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);

        let state = setup.runtime.state();
        let info = &state.containers[&container_of(&setup, &second)];
        assert_eq!(info.labels[APP_LABEL], setup.app.id.to_string());
        assert_eq!(info.labels[DEPLOYMENT_LABEL], second.id.to_string());
        assert!(state.networks.contains(SHARED_NETWORK));
        Ok(())
    }

    fn mount(target: &str) -> anyhow::Result<VolumeMount> {
        Ok(VolumeMount {
            volume: "shop-data".parse()?,
            target: target.parse()?,
            read_only: false,
        })
    }

    /// Docker behavior, measured on the Docker Engine: an image `VOLUME /scratch/` gets no
    /// anonymous volume when `/scratch` is mounted, while a mount on `/var/lib/postgresql`
    /// still leaves an anonymous volume on the `VOLUME /var/lib/postgresql/data` below it.
    #[test]
    fn only_a_mount_on_the_same_path_covers_an_image_volume() -> anyhow::Result<()> {
        let declared = [
            "/scratch/".to_owned(),
            "/var/lib/postgresql/data".to_owned(),
            "/cache".to_owned(),
        ];
        let mounts = [mount("/scratch")?, mount("/var/lib/postgresql")?];
        assert_eq!(
            unmounted_volumes(&declared, &mounts),
            ["/var/lib/postgresql/data", "/cache"]
        );
        assert!(unmounted_volumes(&[], &mounts).is_empty());
        Ok(())
    }

    /// The data of an image `VOLUME` path without a mount stays in the anonymous volume of the
    /// old container, which goes with it, so the user must learn it on the deployment that
    /// starts such a container: the deployment message names the path. A mounted path and a
    /// database app, whose data directory the platform mounts, get no warning.
    #[tokio::test]
    async fn a_deployment_names_the_image_volumes_without_a_mount() -> anyhow::Result<()> {
        let setup = setup().await?;
        setup.runtime.state().image_volumes = vec!["/data".into(), "/cache/".into()];
        let warned = deploy(&setup).await?;
        assert_eq!(warned.status, DeploymentStatus::Running);
        let message = warned.message.context("message")?;
        assert!(message.contains("/data, /cache"), "{message}");

        let mut covered = request("covered");
        covered.spec.volumes = vec![mount("/data")?, mount("/cache")?];
        let covered = setup.platform.add_app(covered, 1).await?;
        let entry = setup
            .platform
            .deploy(covered.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let entry = settled(&setup.platform, &[covered.id], entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        assert_eq!(entry.message, None);
        Ok(())
    }

    /// The platform mounts the data directory of a database itself, and the anonymous volumes
    /// of a database image (the `/data/configdb` of MongoDB) hold no data of the app.
    #[tokio::test]
    async fn a_database_deployment_gets_no_volume_warning() -> anyhow::Result<()> {
        catalog();
        let (platform, runtime, _dir) = setup_platform().await?;
        runtime.state().image_volumes = vec!["/data/configdb".into()];
        let (db, _) = running_database(&platform, (None, None)).await?;
        let deployments = platform.deployments(db.id).await?;
        let entry = deployments.first().context("deployment")?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        assert_eq!(entry.message, None);
        Ok(())
    }

    #[tokio::test]
    async fn the_log_comes_from_the_running_container() -> anyhow::Result<()> {
        let setup = setup().await?;
        let log = setup.platform.app_log(setup.app.id, 10, None).await?;
        assert_eq!(log.log, "");
        assert!(!log.running);

        let deployment = deploy(&setup).await?;
        let log = setup.platform.app_log(setup.app.id, 10, None).await?;
        assert!(log.running);
        assert_eq!(
            log.log,
            format!("the log of {}\n", container_of(&setup, &deployment))
        );

        let missing = setup.platform.app_log(ShortId::new(), 10, None).await;
        assert!(missing.is_err());
        Ok(())
    }

    /// The panel asks for the dashboard every 2 to 10 seconds. One answer must read the
    /// containers of a Compose project from the Docker Engine once, and it must inspect the
    /// services at the same time, so the cost of a poll does not grow with each part and each
    /// service.
    #[tokio::test]
    async fn the_dashboard_reads_the_containers_of_a_compose_app_once() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        deploy(&setup).await?;
        {
            let mut state = setup.runtime.state();
            let web = state.containers.values().next().cloned().context("web")?;
            for service in ["cache", "queue", "worker"] {
                let mut extra = web.clone();
                extra.name = format!("{}-{service}", web.name);
                state.containers.insert(extra.name.clone(), extra);
            }
            state.project_lists = 0;
            state.inspect_delay = Some(Duration::from_millis(300));
        }
        let started = std::time::Instant::now();
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        let elapsed = started.elapsed();
        assert_eq!(summary.services.len(), 4, "{:?}", summary.services);
        assert_eq!(setup.runtime.state().project_lists, 1);
        // Four inspections of 300 ms each, one after the other, take 1200 ms.
        assert!(elapsed < Duration::from_millis(900), "{elapsed:?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_log_that_does_not_answer_leaves_the_dashboard_preview_empty() -> anyhow::Result<()> {
        let setup = setup().await?;
        let deployment = deploy(&setup).await?;
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert_eq!(
            summary.logs_preview,
            format!("the log of {}\n", container_of(&setup, &deployment))
        );
        assert_eq!(summary.logs_error, None);

        setup.runtime.state().log_delay = Some(Duration::from_secs(3600));
        let started = std::time::Instant::now();
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the dashboard waited for the log"
        );
        assert_eq!(summary.logs_preview, "");
        let error = summary.logs_error.unwrap_or_default();
        assert!(error.contains("did not answer"), "{error}");
        assert!(summary.running_deployment.is_some(), "the other parts load");
        Ok(())
    }

    /// A part that the container runtime did not answer must not read as an empty part of a
    /// healthy app: the dashboard names it, and the parts that were read stay.
    #[tokio::test]
    async fn the_dashboard_names_the_parts_it_could_not_read() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert_eq!(summary.unavailable, []);

        setup.runtime.state().stats_error = Some("the stats request timed out".into());
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert_eq!(summary.unavailable, [AppDashboardSection::Diagnostics]);
        assert_eq!(summary.diagnostics, None);
        assert!(summary.log_size_bytes.is_some(), "the log size was read");

        {
            let mut state = setup.runtime.state();
            state.stats_error = None;
            state.log_info_error = Some("the log file cannot be read".into());
        }
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert_eq!(summary.unavailable, [AppDashboardSection::LogSize]);
        assert_eq!(summary.log_size_bytes, None);
        assert!(summary.diagnostics.is_some(), "the diagnostics were read");
        Ok(())
    }

    /// The services of a Compose app come from the container list of its project. When the
    /// runtime does not answer, the services and the log size are unread, not empty, and the
    /// response names each part once.
    #[tokio::test]
    async fn the_dashboard_names_the_unread_services_of_a_compose_app() -> anyhow::Result<()> {
        let setup = setup_with(compose_request()?).await?;
        deploy(&setup).await?;
        setup.runtime.state().broken = true;
        let summary = setup.platform.app_dashboard(setup.app.id).await?;
        assert_eq!(
            summary.unavailable,
            [
                AppDashboardSection::Services,
                AppDashboardSection::LogSize,
                AppDashboardSection::Diagnostics
            ]
        );
        assert!(summary.services.is_empty());
        assert_eq!(summary.log_size_bytes, None);
        assert!(
            summary.running_deployment.is_some(),
            "the database parts load"
        );
        Ok(())
    }

    /// Runs one collector round for a container that received `rx` bytes since its start, or
    /// whose stats read fails, and returns the received bytes of every recorded sample.
    async fn metric_round(
        setup: &Setup,
        previous: &super::super::metrics::Previous,
        rx: Option<u64>,
    ) -> anyhow::Result<Vec<u64>> {
        {
            let mut state = setup.runtime.state();
            state.stats_error = rx
                .is_none()
                .then(|| "the stats request timed out".to_string());
            state.stats.net_rx_bytes = rx.unwrap_or(0);
        }
        // Each sample gets its own millisecond, so the samples read back in their order.
        tokio::time::sleep(Duration::from_millis(2)).await;
        super::super::metrics::collect_round(&setup.platform, previous).await?;
        let rows = setup.platform.store.app_metrics(setup.app.id, 0).await?;
        Ok(rows.iter().map(|row| row.rx_bytes).collect())
    }

    /// A stats read that fails must not become a sample. A zero in its place reads as a real
    /// value, and the next good round would then count every byte since the container started
    /// as new traffic.
    #[tokio::test]
    async fn a_failed_stats_read_records_no_sample_and_no_traffic_spike() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        let previous = super::super::metrics::Previous::default();
        assert_eq!(metric_round(&setup, &previous, Some(1_000)).await?, [0]);
        assert_eq!(
            metric_round(&setup, &previous, Some(1_500)).await?,
            [0, 500]
        );
        assert_eq!(metric_round(&setup, &previous, None).await?, [0, 500]);
        // 300 bytes arrived since the last round that was read, not 1800.
        assert_eq!(
            metric_round(&setup, &previous, Some(1_800)).await?,
            [0, 500, 300]
        );
        Ok(())
    }

    /// The diagnostics must not call a container healthy whose usage could not be read. A
    /// failed read must also not hide that the kernel killed the container for its memory: an
    /// exited container has no usage, and its OOM mark comes from the inspection.
    #[tokio::test]
    async fn the_diagnostics_report_a_failed_stats_read() -> anyhow::Result<()> {
        let setup = setup().await?;
        let deployment = deploy(&setup).await?;
        setup.runtime.state().stats_error = Some("the stats request timed out".into());
        let unread = setup.platform.app_resource_diagnostics(setup.app.id).await;
        assert!(unread.is_err(), "{unread:?}");

        {
            let mut state = setup.runtime.state();
            let container = state
                .containers
                .get_mut(&container_of(&setup, &deployment))
                .context("the container of the deployment")?;
            container.running = false;
            container.oom_killed = true;
            container.exit_code = 137;
        }
        let killed = setup
            .platform
            .app_resource_diagnostics(setup.app.id)
            .await?;
        assert_eq!(
            killed.status,
            r3v3rs3_api::container::ResourceHealthStatus::OomKilled
        );
        assert!(killed.oom_killed);
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_deployment_keeps_the_old_container() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy(&setup).await?;

        setup.runtime.state().crash = true;
        let crashed = deploy(&setup).await?;
        assert_eq!(crashed.status, DeploymentStatus::Failed);
        let message = crashed.message.context("message")?;
        assert!(message.contains("exit code 1"), "{message}");
        assert!(message.contains("the log of"), "{message}");

        setup.runtime.state().crash = false;
        setup.runtime.state().host_port = app_server(503).await?;
        let unhealthy = deploy(&setup).await?;
        assert_eq!(unhealthy.status, DeploymentStatus::Failed);
        let message = unhealthy.message.context("message")?;
        assert!(message.contains("health check"), "{message}");

        let first = setup
            .platform
            .store
            .deployment(first.id)
            .await?
            .context("first")?;
        assert_eq!(first.status, DeploymentStatus::Running);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
        Ok(())
    }

    /// Deploys the app with `MODE` set to `value`.
    async fn deploy_mode(setup: &Setup, value: &str) -> anyhow::Result<DeploymentEntry> {
        let env = EnvEntry {
            key: "MODE".parse()?,
            value: Some(value.into()),
            secret: true,
        };
        setup.platform.set_env(setup.app.id, vec![env]).await?;
        deploy(setup).await
    }

    #[tokio::test]
    async fn a_rollback_repeats_the_digest_and_the_environment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy_mode(&setup, "blue").await?;
        deploy_mode(&setup, "green").await?;

        // A rollback does not pull a present digest.
        setup.runtime.state().missing_image = Some("nginx".into());
        let rollback = setup.platform.rollback(first.id, "bob").await?;
        let rollback = finished(&setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Running);
        assert_eq!(rollback.trigger, DeploymentTrigger::Rollback);
        assert_eq!(rollback.image_digest, first.image_digest);
        let (_, sealed) = setup
            .platform
            .store
            .deployment_snapshot(rollback.id)
            .await?
            .context("snapshot")?;
        let opened = setup.platform.open_env(setup.app.id, &sealed)?;
        assert_eq!(opened[0].value, "blue");
        Ok(())
    }

    /// The decision of the user: a rollback restores the containers of an earlier deployment,
    /// and the domains stay as they were saved last. The domain list of the old deployment would
    /// take a domain that was added later off the air.
    #[tokio::test]
    async fn a_rollback_keeps_the_domains_that_were_saved_last() -> anyhow::Result<()> {
        let mut shop = request("shop");
        shop.spec.domains = vec!["old.example.com".parse()?];
        let setup = setup_with(shop).await?;
        let first = deploy(&setup).await?;
        store_domain(&setup, "new.example.com").await?;
        deploy(&setup).await?;

        let rollback = setup.platform.rollback(first.id, "bob").await?;
        let rollback = finished(&setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Running);
        assert_eq!(
            served_domains(&setup).await?,
            ["old.example.com", "new.example.com"]
        );
        Ok(())
    }

    /// Adds a domain to the stored spec of the app.
    async fn store_domain(setup: &Setup, domain: &str) -> anyhow::Result<()> {
        let mut app = setup.platform.app(setup.app.id).await?;
        app.spec.domains.push(domain.parse()?);
        setup.platform.store.update_app(&app).await?;
        Ok(())
    }

    /// The domains of the proxy that the platform publishes for the app.
    async fn served_domains(setup: &Setup) -> anyhow::Result<Vec<String>> {
        let (proxies, _) = setup.platform.read_proxies().await?;
        let proxy = proxies.first().context("the app has no proxy")?;
        let r3v3rs3_api::proxy::ProxyKind::Http(http) = &proxy.definition.kind else {
            bail!("not an HTTP proxy");
        };
        Ok(http.vhosts.iter().map(ToString::to_string).collect())
    }

    #[tokio::test]
    async fn a_deployment_without_an_image_cannot_be_rolled_back() -> anyhow::Result<()> {
        let setup = setup().await?;
        setup.runtime.state().missing_image = Some("nginx".into());
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        assert!(failed.image_digest.is_none());
        let err = setup.platform.rollback(failed.id, "bob").await.unwrap_err();
        let err = err.downcast::<Error>()?;
        assert!(matches!(err, Error::RollbackUnavailable { .. }));
        Ok(())
    }

    /// `finished_at` tells a client that the job of a deployment ended. The job still holds the
    /// app while the old container drains, and refuses a rollback or a deployment with
    /// `AppBusy` until then, so a deployment that serves already shows no `finished_at` yet.
    #[tokio::test]
    async fn a_deployment_ends_only_after_its_old_container_drains() -> anyhow::Result<()> {
        let setup = setup_timed(request("shop"), drain_visibly).await?;
        let serving = deploy_until_it_serves(&setup).await?;
        assert!(setup.platform.busy_apps().contains(&setup.app.id));
        assert_eq!(serving.finished_at, None);
        let done = finished(&setup, serving.id).await?;
        assert_eq!(done.status, DeploymentStatus::Running);
        assert!(done.finished_at.is_some());
        Ok(())
    }

    /// A drain period that is long enough for a test to act in it.
    fn drain_visibly(timing: &mut Timing) {
        timing.drain = Duration::from_millis(500);
    }

    /// Deploys the app and returns the deployment as soon as it serves, while its job still
    /// drains the old container.
    async fn deploy_until_it_serves(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
        let queued = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while tokio::time::Instant::now() < deadline {
            let entry = setup.platform.deployment(queued.id).await?;
            if entry.status == DeploymentStatus::Running {
                return Ok(entry);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("the deployment {} never served", queued.id)
    }

    /// The proxy sends the requests to a deployment as soon as it serves. A shutdown of the
    /// platform in the drain period of the old container, which a saved platform setting starts
    /// too, must not remove the container that answers those requests.
    #[tokio::test]
    async fn a_shutdown_keeps_the_container_that_serves() -> anyhow::Result<()> {
        let setup = setup_timed(request("shop"), drain_visibly).await?;
        deploy(&setup).await?;
        let second = deploy_until_it_serves(&setup).await?;
        setup.platform.shutdown(Duration::from_secs(10)).await;
        assert_eq!(setup.platform.active_job_count(), 0);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &second)]);
        Ok(())
    }

    /// A running database whose container command with the text `hang` never ends by itself.
    async fn hanging_database(
        hang: &str,
    ) -> anyhow::Result<(Arc<Platform>, Arc<FakeRuntime>, AppEntry, TempDir)> {
        catalog();
        let (platform, runtime, dir) = setup_platform().await?;
        let (db, _) = running_database(&platform, (None, None)).await?;
        runtime.state().exec_hang = Some(hang.into());
        Ok((platform, runtime, db, dir))
    }

    /// Shuts the platform down while the hanging command runs. The limit of the shutdown is
    /// ten seconds, so a shutdown that only waited for its limit takes longer than five.
    async fn shut_down_during(
        platform: &Arc<Platform>,
        runtime: &Arc<FakeRuntime>,
        hang: &str,
    ) -> anyhow::Result<()> {
        wait_until("the command does not run", || {
            let state = runtime.state();
            state
                .execs
                .iter()
                .any(|(_, c, _)| c.join(" ").contains(hang))
        })
        .await?;
        let start = tokio::time::Instant::now();
        platform.shutdown(Duration::from_secs(10)).await;
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the shutdown waited for the backup"
        );
        assert_eq!(platform.active_job_count(), 0);
        let kills = runtime.state().exec_kills.clone();
        assert_eq!(kills.len(), 1, "{kills:?}");
        assert!(kills[0].contains(hang), "{kills:?}");
        Ok(())
    }

    /// Every file below `dir`.
    fn files_below(dir: &std::path::Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
        let mut files = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        Ok(files)
    }

    /// The user's decision: a shutdown stops a running backup. The command in the container
    /// ends, no part of the dump stays in the container or on the server, and the manual backup
    /// answers an error.
    #[tokio::test]
    async fn a_shutdown_stops_a_running_backup() -> anyhow::Result<()> {
        let (platform, runtime, db, _dir) = hanging_database("pg_dumpall").await?;
        let (worker, id) = (platform.clone(), db.id);
        let backup = tokio::spawn(async move { worker.run_backup(id).await });
        shut_down_during(&platform, &runtime, "pg_dumpall").await?;
        let err = backup.await?.err().context("the backup succeeded")?;
        assert!(super::super::stop::is_stopped(&err), "{err:#}");
        let removed = runtime.state().removed_paths.clone();
        assert!(
            removed.iter().any(|p| p.starts_with("/tmp/r3v3rs3-dump-")),
            "{removed:?}"
        );
        let left = files_below(&platform.backup_dir.join(id.to_string()))?;
        assert!(left.is_empty(), "{left:?}");
        Ok(())
    }

    /// A shutdown is no failure of the backup: the failure would send a notification and make
    /// the next platform wait before it tries again. The scheduled backup stays due, and the next
    /// platform, which reads the backups from the disk, finds none.
    #[tokio::test]
    async fn a_scheduled_backup_that_a_shutdown_stops_stays_due() -> anyhow::Result<()> {
        let (platform, runtime, db, _dir) = hanging_database("pg_dumpall").await?;
        let slot = 1_000_000_000i64;
        let config = platform.backup_config().await?;
        let worker = platform.clone();
        let round =
            tokio::spawn(async move { worker.check_database_backups(slot, slot, &config).await });
        shut_down_during(&platform, &runtime, "pg_dumpall").await?;
        round.await??;
        assert!(
            platform.is_backup_due(db.id, slot, slot),
            "the shutdown counts as a failed backup"
        );
        let left = files_below(&platform.backup_dir.join(db.id.to_string()))?;
        assert!(left.is_empty(), "{left:?}");
        Ok(())
    }

    /// The base backup of an engine is a backup too: the same decision holds for it.
    #[tokio::test]
    async fn a_shutdown_stops_a_running_base_backup() -> anyhow::Result<()> {
        for (engine, command, remote) in [
            ("postgres", "pg_basebackup", "/tmp/r3v3rs3-pg-base.tar"),
            ("mysql", "-base.sql", "/tmp/r3v3rs3-pitr-base.sql"),
            ("mongodb", "mongodump", "/tmp/r3v3rs3-mongo-base.archive"),
        ] {
            let (platform, runtime, mut db, _dir) = hanging_database(command).await?;
            db.spec.database = Some(engine.into());
            platform.store.update_app(&db).await?;
            // MongoDB is asked for its newest oplog timestamp before the dump.
            runtime.state().exec_answer = Some(("mongosh".into(), "42".into()));
            let (worker, id) = (platform.clone(), db.id);
            let base = tokio::spawn(async move {
                let _guard = worker.track_job();
                worker.take_base_backup(id, worker.shutdown_token()).await
            });
            shut_down_during(&platform, &runtime, command)
                .await
                .context(engine)?;
            let err = base.await?.err().context("the base backup succeeded")?;
            assert!(super::super::stop::is_stopped(&err), "{engine}: {err:#}");
            let removed = runtime.state().removed_paths.clone();
            assert!(removed.iter().any(|p| p == remote), "{engine}: {removed:?}");
            let left = files_below(&platform.backup_dir.join(id.to_string()))?;
            assert!(left.is_empty(), "{engine}: {left:?}");
        }
        Ok(())
    }

    /// A failed deployment changes nothing: when one target cannot start the app, the new
    /// containers of the other targets go away too, because no request reaches them and with a
    /// host port they would keep the port of the old container.
    #[tokio::test]
    async fn a_failed_target_leaves_no_new_container_on_the_others() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy(&setup).await?;
        let mut wider = setup.app.clone();
        wider.spec.targets = vec![setup.app.target, "off-line".parse()?];
        setup.platform.store.update_app(&wider).await?;
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &first)]);
        Ok(())
    }

    /// A container that Docker creates but cannot start, for example because its host port is
    /// taken, goes away with its failed deployment.
    #[tokio::test]
    async fn a_container_that_cannot_start_goes_away() -> anyhow::Result<()> {
        let setup = setup().await?;
        setup.runtime.state().start_error = Some("port is already allocated".into());
        let failed = deploy(&setup).await?;
        let message = failed.message.context("message")?;
        assert!(message.contains("port is already allocated"), "{message}");
        assert!(setup.runtime.names().is_empty());
        Ok(())
    }

    /// One app runs one pipeline at a time. A cancelled deployment without a running job gives
    /// no right to the app while another job, such as a restore, holds it.
    #[tokio::test]
    async fn a_cancel_keeps_the_lock_of_another_job() -> anyhow::Result<()> {
        let setup = setup().await?;
        let lock = setup.platform.lock_app(&setup.app)?;
        let (app, manual) = (&setup.app, DeploymentTrigger::Manual);
        let orphan = NewDeployment::new(app, manual, "alice", &app.spec, &[])?;
        let orphan = setup.platform.insert_pending(orphan).await?;
        assert_eq!(orphan.status, DeploymentStatus::Queued);
        let cancelled = setup.platform.cancel_deployment(orphan.id, "bob").await?;
        assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
        let other = setup.platform.lock_app(&setup.app);
        assert!(matches!(other, Err(Error::AppBusy { .. })));
        drop(lock);
        assert!(setup.platform.lock_app(&setup.app).is_ok());
        Ok(())
    }

    /// A health check that lasts longer than the tests wait, so a job that ignores its
    /// cancellation fails them.
    fn check_health_long(timing: &mut Timing) {
        timing.health_timeout = Duration::from_secs(60);
    }

    /// An image app with a host port, which the old container has to free before the new one
    /// starts.
    fn host_port_request() -> anyhow::Result<AppRequest> {
        let mut shop = request("shop");
        shop.spec.host_port = Some(super::super::allocate_host_port()?);
        shop.spec.domains = vec!["shop.example.com".parse()?];
        Ok(shop)
    }

    /// An app that runs a command in its own container before the new one starts.
    fn hook_request() -> AppRequest {
        let mut shop = request("shop");
        shop.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
            pre_deploy: Some("migrate".into()),
            post_deploy: None,
        });
        shop
    }

    fn is_running(setup: &Setup, container: &str) -> bool {
        let state = setup.runtime.state();
        state
            .containers
            .get(container)
            .is_some_and(|info| info.running)
    }

    /// Publishes the port of the app on another host port, as a new start of a container can.
    fn publish_on(setup: &Setup, container: &str, host_port: u16) {
        let mut state = setup.runtime.state();
        let info = state.containers.get_mut(container).unwrap();
        info.published.insert(setup.app.spec.port, host_port);
    }

    async fn wait_until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
        for _ in 0..500 {
            if ready() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("timed out: {what}")
    }

    /// Starts a deployment and returns it while its job runs.
    async fn start(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
        let (app, manual) = (setup.app.id, DeploymentTrigger::Manual);
        setup.platform.deploy(app, "alice", manual).await
    }

    /// Starts a deployment whose container never passes its health check, and returns it as soon
    /// as that container runs.
    async fn start_unhealthy(setup: &Setup) -> anyhow::Result<DeploymentEntry> {
        setup.runtime.state().host_port = app_server(503).await?;
        let entry = start(setup).await?;
        let name = container_of(setup, &entry);
        wait_until("the new container runs", || is_running(setup, &name)).await?;
        Ok(entry)
    }

    /// Waits until the job of a cancelled deployment released the app.
    async fn released(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
        tokio::time::timeout(Duration::from_secs(10), finished(setup, id))
            .await
            .context("the cancelled job still holds the app")?
    }

    async fn cancel(setup: &Setup, id: ShortId) -> anyhow::Result<DeploymentEntry> {
        let cancelled = setup.platform.cancel_deployment(id, "bob").await?;
        assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
        let ended = released(setup, id).await?;
        assert_eq!(ended.status, DeploymentStatus::Cancelled);
        assert_eq!(ended.message.as_deref(), Some("Cancelled by bob"));
        Ok(ended)
    }

    /// Asserts that `first` serves again and is the only deployment with a container. The caller
    /// calls it as soon as the app is free, because the next deployment may start from there on.
    async fn assert_serves_again(setup: &Setup, first: &DeploymentEntry) -> anyhow::Result<()> {
        let container = container_of(setup, first);
        assert_eq!(setup.runtime.names(), std::slice::from_ref(&container));
        assert!(is_running(setup, &container));
        let first = setup.platform.deployment(first.id).await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        Ok(())
    }

    /// A cancelled deployment changes nothing: the old container, which gave its host port to the
    /// new one, runs again before the app is free, and its requests reach it on the port that
    /// Docker gave it at its new start.
    #[tokio::test]
    async fn a_cancel_brings_the_old_container_and_its_route_back() -> anyhow::Result<()> {
        let (command, mut commands) = mpsc::channel(64);
        let setup = setup_on(command, host_port_request()?, check_health_long).await?;
        let first = deploy(&setup).await?;
        assert_eq!(first.status, DeploymentStatus::Running);
        let old = container_of(&setup, &first);
        let old_port = route_port(&mut commands)?;

        let second = start_unhealthy(&setup).await?;
        assert!(!is_running(&setup, &old));
        let new_port = app_server(200).await?;
        assert_ne!(new_port, old_port);
        publish_on(&setup, &old, new_port);
        cancel(&setup, second.id).await?;
        assert_serves_again(&setup, &first).await?;
        assert_eq!(route_port(&mut commands)?, new_port);
        Ok(())
    }

    /// The cancellation can land after the last health check and before the switch. The cancelled
    /// deployment must not serve, and its end is the same as that of an earlier cancellation.
    #[tokio::test]
    async fn a_deployment_cancelled_before_its_switch_does_not_serve() -> anyhow::Result<()> {
        let setup = setup_timed(host_port_request()?, check_health_long).await?;
        let first = deploy(&setup).await?;
        let second = start_unhealthy(&setup).await?;
        let cancelled = DeploymentStatus::Cancelled;
        let store = &setup.platform.store;
        store
            .fail_deployment(second.id, cancelled, "Cancelled by bob", 9)
            .await?;
        let healthy = app_server(200).await?;
        publish_on(&setup, &container_of(&setup, &second), healthy);
        let ended = released(&setup, second.id).await?;
        assert_eq!(ended.status, cancelled);
        assert_eq!(ended.message.as_deref(), Some("Cancelled by bob"));
        assert_serves_again(&setup, &first).await
    }

    /// A stop of the platform is no decision of a user: the old container comes back, and the
    /// next start ends the deployment and reports it.
    #[tokio::test]
    async fn a_stopped_platform_leaves_the_end_to_the_next_start() -> anyhow::Result<()> {
        let setup = setup_timed(host_port_request()?, check_health_long).await?;
        let first = deploy(&setup).await?;
        let second = start_unhealthy(&setup).await?;
        setup.platform.cancel_all_running_jobs();
        let ended = released(&setup, second.id).await?;
        assert_eq!(ended.status, DeploymentStatus::Deploying);
        assert_serves_again(&setup, &first).await?;
        let unfinished = setup.platform.store.fail_unfinished(9).await?;
        let unfinished = unfinished.iter().map(|d| d.id).collect::<Vec<_>>();
        assert_eq!(unfinished, [second.id]);
        Ok(())
    }

    /// The server loop stops the platform when a platform setting changes, and it takes no
    /// command until the platform stopped. A job that sends one would hold it up for the whole
    /// timeout.
    #[tokio::test]
    async fn a_shutdown_brings_the_old_container_back_without_the_server_loop() -> anyhow::Result<()>
    {
        let (command, mut commands) = mpsc::channel(64);
        let setup = setup_on(command.clone(), host_port_request()?, check_health_long).await?;
        let first = deploy(&setup).await?;
        start_unhealthy(&setup).await?;
        while commands.try_recv().is_ok() {}
        while command.try_send(ServerCommand::CheckGeoIpUpdate).is_ok() {}
        setup.platform.shutdown(Duration::from_secs(5)).await;
        assert_eq!(setup.platform.active_job_count(), 0);
        let old = container_of(&setup, &first);
        assert_eq!(setup.runtime.names(), std::slice::from_ref(&old));
        assert!(is_running(&setup, &old));
        Ok(())
    }

    /// Compose stops the old container before the new one starts, so a cancelled deployment has
    /// to start the services of the previous one again.
    #[tokio::test]
    async fn a_cancel_starts_the_previous_compose_deployment_again() -> anyhow::Result<()> {
        let setup = setup_timed(compose_request()?, check_health_long).await?;
        let first = deploy_mode(&setup, "blue").await?;
        let second = start_unhealthy(&setup).await?;
        cancel(&setup, second.id).await?;
        assert_serves_again(&setup, &first).await?;
        assert!(checkout_dir(&setup, &first).exists());
        assert!(!checkout_dir(&setup, &second).exists());
        Ok(())
    }

    /// The same holds when the cancellation stops `docker compose up` itself, after it removed
    /// the old containers.
    #[tokio::test]
    async fn a_cancel_during_compose_up_starts_the_previous_one_again() -> anyhow::Result<()> {
        let setup = setup_timed(compose_request()?, check_health_long).await?;
        let first = deploy_mode(&setup, "blue").await?;
        setup.compose.state().up_delay = Some(Duration::from_secs(60));
        let second = start(&setup).await?;
        wait_until("the old container goes", || {
            setup.runtime.names().is_empty()
        })
        .await?;
        cancel(&setup, second.id).await?;
        assert_serves_again(&setup, &first).await?;
        assert!(!checkout_dir(&setup, &second).exists());
        Ok(())
    }

    /// Without a previous deployment nothing has to run, so a cancelled one leaves none of its
    /// services and no checkout.
    #[tokio::test]
    async fn a_cancel_takes_a_first_compose_deployment_down() -> anyhow::Result<()> {
        let setup = setup_timed(compose_request()?, check_health_long).await?;
        let first = start_unhealthy(&setup).await?;
        cancel(&setup, first.id).await?;
        assert!(setup.runtime.names().is_empty());
        let calls = setup.compose.state().calls.clone();
        assert_eq!(calls.last(), Some(&format!("down {}", project(&setup))));
        assert!(!checkout_dir(&setup, &first).exists());
        Ok(())
    }

    /// A cancelled deployment must not leave its pre-deploy hook running, which could change the
    /// data of the old container.
    #[tokio::test]
    async fn a_cancel_removes_the_container_of_a_running_hook() -> anyhow::Result<()> {
        let setup = setup_timed(hook_request(), check_health_long).await?;
        let first = deploy(&setup).await?;
        setup.runtime.state().hook_hang = true;
        let second = start(&setup).await?;
        let hook = format!("r3v3rs3-hook-{}-{}", setup.app.id, second.id);
        wait_until("the hook runs", || is_running(&setup, &hook)).await?;
        cancel(&setup, second.id).await?;
        assert_serves_again(&setup, &first).await
    }

    /// A failed deployment leaves nothing behind: a hook container that Docker creates but cannot
    /// start goes away too, because no later deployment uses its name again.
    #[tokio::test]
    async fn a_hook_that_cannot_start_leaves_no_container() -> anyhow::Result<()> {
        let setup = setup_with(hook_request()).await?;
        setup.runtime.state().start_error = Some("exec format error".into());
        let failed = deploy(&setup).await?;
        assert_eq!(failed.status, DeploymentStatus::Failed);
        let message = failed.message.context("message")?;
        assert!(message.contains("exec format error"), "{message}");
        assert!(setup.runtime.names().is_empty());
        Ok(())
    }

    /// A user stopped the app, and only a deployment that serves or a start runs it again. The
    /// containers of the previous deployment come back for that start, but they do not run.
    #[tokio::test]
    async fn a_cancel_leaves_a_stopped_compose_app_stopped() -> anyhow::Result<()> {
        let setup = setup_timed(compose_request()?, check_health_long).await?;
        let first = deploy_mode(&setup, "blue").await?;
        setup.platform.stop_app(setup.app.id).await?;
        let second = start_unhealthy(&setup).await?;
        cancel(&setup, second.id).await?;
        assert!(setup.platform.app(setup.app.id).await?.stopped);
        let old = container_of(&setup, &first);
        assert_eq!(setup.runtime.names(), std::slice::from_ref(&old));
        assert!(!is_running(&setup, &old));
        setup.platform.start_app(setup.app.id).await?;
        assert_serves_again(&setup, &first).await
    }

    /// The checkout of a build exists only during the build, also when a cancellation ends it.
    #[tokio::test]
    async fn a_cancel_during_a_build_removes_its_checkout() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        setup.runtime.state().build_hang = true;
        let entry = start(&setup).await?;
        let dir = setup.platform.build_dir.join(entry.id.to_string());
        let dockerfile = dir.join("src/app/Dockerfile");
        wait_until("the checkout exists", || dockerfile.exists()).await?;
        cancel(&setup, entry.id).await?;
        assert!(!dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn an_app_runs_one_pipeline_at_a_time() -> anyhow::Result<()> {
        let setup = setup().await?;
        let lock = setup.platform.lock_app(&setup.app)?;
        let deploy = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await;
        let delete = setup.platform.delete_app(setup.app.id).await;
        for result in [deploy.map(|_| ()), delete.map(|_| ())] {
            let err = result.unwrap_err().downcast::<Error>()?;
            assert!(matches!(err, Error::AppBusy { .. }));
        }
        assert!(setup.platform.deployments(setup.app.id).await?.is_empty());
        drop(lock);
        assert!(setup.platform.lock_app(&setup.app).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn database_backup_and_restore_respect_app_lock() -> anyhow::Result<()> {
        let setup = setup().await?;
        let lock = setup.platform.lock_app(&setup.app)?;
        let backup = setup.platform.run_backup(setup.app.id).await;
        let err = backup.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::AppBusy { .. }));

        let restore = setup.platform.restore_backup(setup.app.id, "fake").await;
        let err = restore.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::AppBusy { .. }));

        // An archive call reaches the lock only for an engine with a log archive; the app of
        // the setup has no engine, so the stored record becomes a PostgreSQL database.
        let mut database = setup.app.clone();
        database.spec.database = Some("postgres".into());
        setup.platform.store.update_app(&database).await?;
        let archive = setup.platform.archive_wal(setup.app.id).await;
        let err = archive.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");

        drop(lock);
        assert!(setup.platform.lock_app(&setup.app).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn deleting_an_app_removes_its_containers_and_its_network() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        setup.platform.delete_app(setup.app.id).await?;
        assert!(setup.runtime.names().is_empty());
        // The shared network stays for the other apps; the app had no network of its own.
        let networks = setup.runtime.state().networks.clone();
        assert_eq!(
            networks.into_iter().collect::<Vec<_>>(),
            [SHARED_NETWORK.to_string()]
        );
        Ok(())
    }

    #[tokio::test]
    async fn only_a_deployed_app_needs_docker_for_its_deletion() -> anyhow::Result<()> {
        let setup = setup().await?;
        let blog = setup.platform.add_app(request("blog"), 2).await?;
        deploy(&setup).await?;
        setup.runtime.state().broken = true;
        setup.platform.delete_app(blog.id).await?;
        assert!(setup.platform.delete_app(setup.app.id).await.is_err());
        assert_eq!(setup.platform.apps().await?, vec![setup.app.clone()]);
        Ok(())
    }

    #[tokio::test]
    async fn a_probe_without_a_path_needs_an_open_connection() -> anyhow::Result<()> {
        let timing = Timing::default();
        let port = app_server(200).await?;
        assert!(probe(port, None, &timing).await);
        // A listener that closes every connection, like the Docker userland proxy without an app.
        let closing = TcpListener::bind("127.0.0.1:0").await?;
        let closing_port = closing.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = closing.accept().await {
                drop(stream);
            }
        });
        assert!(!probe(closing_port, None, &timing).await);
        assert!(probe(port, Some("/"), &timing).await);
        Ok(())
    }

    #[tokio::test]
    async fn an_app_with_require_approval_waits_and_can_be_approved() -> anyhow::Result<()> {
        let mut req = request("shop");
        req.spec.require_approval = true;
        let setup = setup_with(req).await?;
        let entry = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        assert_eq!(entry.status, DeploymentStatus::PendingApproval);
        assert_eq!(
            entry.message.as_deref(),
            Some("Waiting for manual approval")
        );
        assert!(setup.runtime.names().is_empty());

        let approved = setup.platform.approve_deployment(entry.id, "bob").await?;
        assert_ne!(approved.status, DeploymentStatus::PendingApproval);
        let final_dep = finished(&setup, entry.id).await?;
        assert_eq!(final_dep.status, DeploymentStatus::Running);
        assert_eq!(setup.runtime.names(), [container_of(&setup, &final_dep)]);
        Ok(())
    }

    #[tokio::test]
    async fn a_pending_deployment_can_be_rejected() -> anyhow::Result<()> {
        let mut req = request("shop");
        req.spec.require_approval = true;
        let setup = setup_with(req).await?;
        let entry = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        assert_eq!(entry.status, DeploymentStatus::PendingApproval);

        let rejected = setup.platform.reject_deployment(entry.id, "lead").await?;
        assert_eq!(rejected.status, DeploymentStatus::Cancelled);
        assert_eq!(rejected.message.as_deref(), Some("Rejected by lead"));
        assert!(setup.runtime.names().is_empty());

        let err = setup.platform.approve_deployment(entry.id, "bob").await;
        assert!(err.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_pending_deployment_can_be_cancelled() -> anyhow::Result<()> {
        let mut req = request("shop");
        req.spec.require_approval = true;
        let setup = setup_with(req).await?;
        let entry = setup
            .platform
            .deploy(setup.app.id, "alice", DeploymentTrigger::Manual)
            .await?;
        assert_eq!(entry.status, DeploymentStatus::PendingApproval);

        let cancelled = setup.platform.cancel_deployment(entry.id, "lead").await?;
        assert_eq!(cancelled.status, DeploymentStatus::Cancelled);
        assert_eq!(cancelled.message.as_deref(), Some("Rejected by lead"));
        assert!(setup.runtime.names().is_empty());

        let err = setup.platform.cancel_deployment(entry.id, "lead").await;
        assert!(err.is_err());
        Ok(())
    }

    /// A deployment that serves cannot be cancelled: the refusal names the reason and the
    /// deployment keeps running.
    #[tokio::test]
    async fn cancelling_completed_deployment_returns_not_active() -> anyhow::Result<()> {
        let setup = setup().await?;
        let dep = deploy(&setup).await?;
        assert_eq!(dep.status, DeploymentStatus::Running);
        let Err(err) = setup.platform.cancel_deployment(dep.id, "admin").await else {
            anyhow::bail!("a serving deployment was cancelled");
        };
        let err = crate::platform::tests::api_error(err);
        assert!(matches!(err, Error::DeploymentNotActive { .. }));
        let stored = setup.platform.deployment(dep.id).await?;
        assert_eq!(stored.status, DeploymentStatus::Running);
        Ok(())
    }

    /// A cancellation can arrive after the deployment is stored and before its job has the
    /// token that a cancellation fires. The answer says cancelled, so the job must pull no
    /// image, stop no old container and create no new one when it starts.
    #[tokio::test]
    async fn a_deployment_cancelled_before_its_job_starts_creates_no_container()
    -> anyhow::Result<()> {
        let setup = cancelled_before_its_job(request("shop")).await?;
        let created = setup.runtime.state().specs.len();
        let pulled = setup.runtime.state().images.len();
        assert_eq!((created, pulled), (0, 0), "containers and images");
        Ok(())
    }

    /// The same cancellation for the two app kinds that work before their first container: a
    /// Git app must fetch no source and build no image, and a Compose app must run no command.
    #[tokio::test]
    async fn a_deployment_cancelled_before_its_job_starts_builds_nothing() -> anyhow::Result<()> {
        let git = cancelled_before_its_job(git_request()?).await?;
        let fetched = git.fetcher.state().fetched.len();
        let built = git.runtime.state().builds.len();
        assert_eq!(
            (fetched, built),
            (0, 0),
            "fetches and builds of the Git app"
        );

        let stack = cancelled_before_its_job(compose_request()?).await?;
        let fetched = stack.fetcher.state().fetched.len();
        let calls = stack.compose.state().calls.clone();
        assert_eq!((fetched, calls), (0, Vec::new()), "the Compose app");
        Ok(())
    }

    /// Stores a deployment of the app, cancels it while it has no job, then runs its job to
    /// the end. The stored cancellation must stay as it is.
    async fn cancelled_before_its_job(app: AppRequest) -> anyhow::Result<Setup> {
        let setup = setup_with(app).await?;
        let app = &setup.app;
        let new = NewDeployment::new(app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        setup.platform.store.insert_deployment(&new).await?;
        let cancelled = setup.platform.cancel_deployment(new.id, "lead").await?;
        assert_eq!(cancelled.status, DeploymentStatus::Cancelled);

        let entry = setup.platform.deployment(new.id).await?;
        let job = setup
            .platform
            .build_approval_job(&entry, app, app.spec.clone(), Vec::new())?;
        setup.platform.run_pipeline(&job).await;

        let stored = setup.platform.deployment(new.id).await?;
        assert_eq!(stored.status, DeploymentStatus::Cancelled);
        assert_eq!(stored.message.as_deref(), Some("Cancelled by lead"));
        Ok(setup)
    }

    #[tokio::test]
    async fn git_config_env_applied_during_deploy() -> anyhow::Result<()> {
        let setup = setup().await?;
        setup.fetcher.state().env_files.push((
            ".env".into(),
            "DB_HOST=git-host\nAPP_PORT=8080\nOVERRIDE_ME=git-val\n".into(),
        ));
        let mut app = setup.app.clone();
        app.spec.git_config = Some(r3v3rs3_api::platform::GitConfigFile {
            repository: Some("https://github.com/example/config.git".parse()?),
            branch: None,
            path: ".env".parse()?,
        });
        let req = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        setup.platform.update_app(setup.app.id, req, 1).await?;
        let override_var = r3v3rs3_api::platform::EnvEntry {
            key: "OVERRIDE_ME".parse()?,
            value: Some("panel-val".into()),
            secret: false,
        };
        setup
            .platform
            .set_env(setup.app.id, vec![override_var])
            .await?;
        deploy(&setup).await?;
        let state = setup.runtime.state();
        let last_spec = state.specs.last().context("container spec")?;
        let get_env = |k: &str| {
            last_spec
                .env
                .iter()
                .find(|v| v.key.as_str() == k)
                .map(|v| v.value.as_str())
        };
        assert_eq!(get_env("DB_HOST"), Some("git-host"));
        assert_eq!(get_env("APP_PORT"), Some("8080"));
        assert_eq!(get_env("OVERRIDE_ME"), Some("panel-val"));
        Ok(())
    }

    /// Lets the app read `path` of its configuration repository at each deployment.
    async fn set_git_config(setup: &Setup, path: &str) -> anyhow::Result<()> {
        let mut spec = setup.app.spec.clone();
        spec.git_config = Some(r3v3rs3_api::platform::GitConfigFile {
            repository: Some("https://git.example.com/team/config.git".parse()?),
            branch: None,
            path: path.parse()?,
        });
        let request = AppRequest {
            name: setup.app.name.clone(),
            target: setup.app.target,
            spec,
        };
        setup.platform.update_app(setup.app.id, request, 1).await?;
        Ok(())
    }

    /// The checkouts of configuration repositories that are still on the disk.
    fn git_config_checkouts(setup: &Setup) -> anyhow::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&setup.platform.build_dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.retain(|name| name.starts_with("git-env-"));
        Ok(names)
    }

    /// The attack: git keeps the symbolic links of a repository, so everyone who can push to it
    /// could read a file of the host into a container, or fill the memory with an endless file.
    #[tokio::test]
    async fn a_git_config_file_cannot_leave_its_repository() -> anyhow::Result<()> {
        let setup = setup().await?;
        let host = setup.dir.0.join("host");
        std::fs::create_dir_all(&host)?;
        std::fs::write(host.join("secret.env"), "HOST_SECRET=leaked\n")?;
        {
            let mut state = setup.fetcher.state();
            state.links = vec![
                ("link.env".into(), host.join("secret.env")),
                ("linked".into(), host.clone()),
            ];
            let oversized = format!("LARGE={}\n", "x".repeat(1 << 20));
            state.env_files.push(("large.env".into(), oversized));
        }
        let mut deployed = Vec::new();
        for path in ["link.env", "linked/secret.env", "large.env", "app"] {
            set_git_config(&setup, path).await?;
            let deployment = deploy(&setup).await?;
            if deployment.status != DeploymentStatus::Failed {
                deployed.push(path);
            }
            let message = deployment.message.unwrap_or_default();
            assert!(!message.contains("leaked"), "{path}: {message}");
        }
        assert_eq!(deployed, Vec::<&str>::new());
        assert!(setup.runtime.state().specs.is_empty());
        assert_eq!(git_config_checkouts(&setup)?, Vec::<String>::new());
        Ok(())
    }

    /// A link that stays inside the repository is a normal way to share one file.
    #[tokio::test]
    async fn a_git_config_file_may_be_a_link_inside_its_repository() -> anyhow::Result<()> {
        let setup = setup().await?;
        {
            let mut state = setup.fetcher.state();
            state
                .env_files
                .push(("config/shared.env".into(), "SHARED=yes\n".into()));
            state.links = vec![(".env".into(), "config/shared.env".into())];
        }
        set_git_config(&setup, ".env").await?;
        let deployment = deploy(&setup).await?;
        assert_eq!(deployment.status, DeploymentStatus::Running);
        let state = setup.runtime.state();
        let spec = state.specs.last().context("container spec")?;
        let shared = spec.env.iter().find(|var| var.key.as_str() == "SHARED");
        assert_eq!(shared.map(|var| var.value.as_str()), Some("yes"));
        Ok(())
    }

    async fn create_test_env_group(
        platform: &Platform,
        name: &str,
        shared: (&str, &str),
        chain: &str,
        now: u64,
    ) -> anyhow::Result<ShortId> {
        let group = platform
            .create_env_group(
                r3v3rs3_api::platform::EnvGroupSpec {
                    name: name.to_string(),
                    description: None,
                    variables: vec![
                        EnvEntry {
                            key: shared.0.parse()?,
                            value: Some(shared.1.to_string()),
                            secret: false,
                        },
                        EnvEntry {
                            key: "OVERRIDE_CHAIN".parse()?,
                            value: Some(chain.to_string()),
                            secret: false,
                        },
                    ],
                },
                now,
            )
            .await?;
        Ok(group.id)
    }

    #[tokio::test]
    async fn env_groups_applied_during_deploy_with_precedence() -> anyhow::Result<()> {
        let setup = setup().await?;
        let g1 = create_test_env_group(
            &setup.platform,
            "Group 1",
            ("SHARED_ONE", "val-1"),
            "group1-val",
            100,
        )
        .await?;
        let g2 = create_test_env_group(
            &setup.platform,
            "Group 2",
            ("SHARED_TWO", "val-2"),
            "group2-val",
            200,
        )
        .await?;

        let mut app = setup.app.clone();
        app.spec.env_groups = vec![g1, g2];
        let req = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        setup.platform.update_app(setup.app.id, req, 300).await?;

        let override_var = EnvEntry {
            key: "OVERRIDE_CHAIN".parse()?,
            value: Some("app-val".into()),
            secret: false,
        };
        setup
            .platform
            .set_env(setup.app.id, vec![override_var])
            .await?;

        deploy(&setup).await?;
        let state = setup.runtime.state();
        let last_spec = state.specs.last().context("container spec")?;
        assert_eq!(env_value(last_spec, "SHARED_ONE"), Some("val-1"));
        assert_eq!(env_value(last_spec, "SHARED_TWO"), Some("val-2"));
        assert_eq!(env_value(last_spec, "OVERRIDE_CHAIN"), Some("app-val"));
        Ok(())
    }

    async fn setup_project_with_env(platform: &Platform) -> anyhow::Result<(ShortId, ShortId)> {
        let project = platform
            .create_project(
                r3v3rs3_api::platform::ProjectSpec {
                    name: "E-Commerce".into(),
                    description: None,
                    default_environments: vec!["production".into()],
                },
                100,
            )
            .await?;
        let env_id = project.environments[0].id;
        platform
            .set_environment_env(
                project.id,
                env_id,
                r3v3rs3_api::platform::EnvironmentEnvSpec {
                    variables: vec![
                        EnvEntry {
                            key: "ENV_SHARED".parse()?,
                            value: Some("env-prod-val".into()),
                            secret: false,
                        },
                        EnvEntry {
                            key: "OVERRIDE_VAR".parse()?,
                            value: Some("env-val".into()),
                            secret: false,
                        },
                    ],
                },
            )
            .await?;
        Ok((project.id, env_id))
    }

    #[tokio::test]
    async fn project_environment_env_applied_during_deploy_with_precedence() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (project_id, env_id) = setup_project_with_env(&setup.platform).await?;

        let mut app = setup.app.clone();
        app.spec.project_id = Some(project_id);
        app.spec.environment_id = Some(env_id);
        let req = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        setup.platform.update_app(setup.app.id, req, 200).await?;

        setup
            .platform
            .set_env(
                setup.app.id,
                vec![EnvEntry {
                    key: "OVERRIDE_VAR".parse()?,
                    value: Some("app-override-val".into()),
                    secret: false,
                }],
            )
            .await?;

        deploy(&setup).await?;
        let state = setup.runtime.state();
        let last_spec = state.specs.last().context("container spec")?;
        assert_eq!(env_value(last_spec, "ENV_SHARED"), Some("env-prod-val"));
        assert_eq!(
            env_value(last_spec, "OVERRIDE_VAR"),
            Some("app-override-val")
        );
        Ok(())
    }

    fn env_value<'a>(spec: &'a ContainerSpec, key: &str) -> Option<&'a str> {
        spec.env
            .iter()
            .find(|v| v.key.as_str() == key)
            .map(|v| v.value.as_str())
    }

    #[tokio::test]
    async fn pre_deploy_hook_success_runs_and_deploys() -> anyhow::Result<()> {
        let setup = setup().await?;
        let mut app = setup.app.clone();
        app.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
            pre_deploy: Some("echo migrate".into()),
            post_deploy: Some("echo warmup".into()),
        });
        let req = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        setup.platform.update_app(setup.app.id, req, 200).await?;
        let dep = deploy(&setup).await?;
        assert_eq!(dep.status, DeploymentStatus::Running);
        Ok(())
    }

    #[tokio::test]
    async fn pre_deploy_hook_failure_aborts_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy(&setup).await?;
        assert_eq!(first.status, DeploymentStatus::Running);

        setup.runtime.state().hook_fail = true;
        let mut app = setup.app.clone();
        app.spec.lifecycle_hooks = Some(r3v3rs3_api::platform::DeploymentLifecycleHooks {
            pre_deploy: Some("fail migrate".into()),
            post_deploy: None,
        });
        let req = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        setup.platform.update_app(setup.app.id, req, 300).await?;
        let second = deploy(&setup).await?;
        assert_eq!(second.status, DeploymentStatus::Failed);
        assert!(
            second
                .message
                .unwrap_or_default()
                .contains("pre-deploy hook")
        );
        Ok(())
    }

    /// A platform with the app `shop`, which takes pull request previews.
    async fn setup_with_previews() -> anyhow::Result<Setup> {
        let mut shop = request("shop");
        shop.spec.preview = Some(r3v3rs3_api::platform::PreviewConfig {
            enabled: true,
            domain_template: None,
        });
        setup_with(shop).await
    }

    /// The preview of pull request `number` of the app of the setup, as its webhook stores it.
    async fn add_preview(setup: &Setup, number: u64) -> anyhow::Result<AppEntry> {
        let mut preview = request(&format!("shop-pr-{number}"));
        preview.spec.health_check_path = Some("/healthz".into());
        preview.spec.preview_of = Some(r3v3rs3_api::platform::PreviewParent {
            parent_id: setup.app.id,
            pr_number: number,
        });
        setup.platform.add_app(preview, 2).await
    }

    async fn app_ids(setup: &Setup) -> anyhow::Result<Vec<ShortId>> {
        let apps = setup.platform.apps().await?;
        Ok(apps.iter().map(|app| app.id).collect())
    }

    /// Only the webhook of an app removes its previews (the "Automated Lifecycle" of a preview),
    /// and that webhook is gone with the app. So the deletion of an app must take its previews
    /// and their containers with it, and must leave the other apps.
    #[tokio::test]
    async fn deleting_an_app_deletes_its_previews() -> anyhow::Result<()> {
        let setup = setup_with_previews().await?;
        deploy(&setup).await?;
        let preview = add_preview(&setup, 7).await?;
        let manual = DeploymentTrigger::Manual;
        let entry = setup.platform.deploy(preview.id, "alice", manual).await?;
        let entry = settled(&setup.platform, &[preview.id], entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        let blog = setup.platform.add_app(request("blog"), 3).await?;
        assert_eq!(setup.runtime.names().len(), 2);

        setup.platform.delete_app(setup.app.id).await?;
        assert_eq!(app_ids(&setup).await?, [blog.id]);
        assert!(setup.runtime.names().is_empty());
        Ok(())
    }

    /// A deletion that cannot remove every preview must change nothing: a preview that a job
    /// holds keeps its parent and the other previews.
    #[tokio::test]
    async fn a_busy_preview_keeps_its_parent() -> anyhow::Result<()> {
        let setup = setup_with_previews().await?;
        let free = add_preview(&setup, 7).await?;
        let held = add_preview(&setup, 8).await?;
        let lock = setup.platform.lock_app(&held)?;
        let refused = setup.platform.delete_app(setup.app.id).await;
        let err = crate::platform::tests::api_error(refused.unwrap_err());
        assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");
        let mut expected = vec![setup.app.id, free.id, held.id];
        expected.sort();
        let mut stored = app_ids(&setup).await?;
        stored.sort();
        assert_eq!(stored, expected);

        drop(lock);
        setup.platform.delete_app(setup.app.id).await?;
        assert!(app_ids(&setup).await?.is_empty());
        Ok(())
    }

    /// `deploy_needed` and `running_rollback` of the app. The app itself and the list of the apps
    /// must agree, because the panel, MCP and the command line client read both.
    async fn deploy_state(platform: &Platform, id: ShortId) -> anyhow::Result<(bool, bool)> {
        let app = platform.app(id).await?;
        let apps = platform.apps().await?;
        let listed = apps.iter().find(|app| app.id == id).context("the app")?;
        let state = (app.deploy_needed, app.running_rollback);
        assert_eq!((listed.deploy_needed, listed.running_rollback), state);
        Ok(state)
    }

    async fn shop_state(setup: &Setup) -> anyhow::Result<(bool, bool)> {
        deploy_state(&setup.platform, setup.app.id).await
    }

    /// Saves the app with a changed spec, the way the panel, MCP and the command line client do.
    async fn save(setup: &Setup, change: fn(&mut AppSpec)) -> anyhow::Result<()> {
        let app = setup.platform.app(setup.app.id).await?;
        let mut request = AppRequest {
            name: app.name,
            target: app.target,
            spec: app.spec,
        };
        change(&mut request.spec);
        setup.platform.update_app(setup.app.id, request, 2).await?;
        Ok(())
    }

    /// Saves the app with a changed spec and returns its state.
    async fn state_after(setup: &Setup, change: fn(&mut AppSpec)) -> anyhow::Result<(bool, bool)> {
        save(setup, change).await?;
        shop_state(setup).await
    }

    /// Runs an earlier deployment again.
    async fn roll_back(setup: &Setup, to: &DeploymentEntry) -> anyhow::Result<()> {
        let rollback = setup.platform.rollback(to.id, "bob").await?;
        let rollback = finished(setup, rollback.id).await?;
        assert_eq!(rollback.status, DeploymentStatus::Running);
        Ok(())
    }

    async fn deploy_tag(setup: &Setup, tag: &str) -> anyhow::Result<DeploymentEntry> {
        let tag = Some(tag.parse()?);
        let entry = setup
            .platform
            .deploy_with_ref(setup.app.id, "alice", DeploymentTrigger::Manual, tag)
            .await?;
        let entry = finished(setup, entry.id).await?;
        assert_eq!(entry.status, DeploymentStatus::Running);
        Ok(entry)
    }

    /// Saves the environment variables of the app and returns its state.
    async fn env_state(setup: &Setup, env: &[(&str, &str)]) -> anyhow::Result<(bool, bool)> {
        let env = env
            .iter()
            .map(|(key, value)| {
                Ok(EnvEntry {
                    key: key.parse()?,
                    value: Some((*value).into()),
                    secret: true,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        setup.platform.set_env(setup.app.id, env).await?;
        shop_state(setup).await
    }

    fn change_image(spec: &mut AppSpec) {
        spec.source = AppSource::Image {
            image: "nginx:1.28".parse().unwrap(),
        };
    }

    /// The request of the user: the panel says that a deployment is necessary after a change of
    /// the image, the container port or a volume. The containers keep the old values until then.
    #[tokio::test]
    async fn a_saved_container_setting_needs_a_deployment() -> anyhow::Result<()> {
        let changes: [fn(&mut AppSpec); 3] = [
            change_image,
            |spec| spec.port = 8080,
            |spec| spec.volumes = vec![mount("/data").unwrap()],
        ];
        let setup = setup().await?;
        // An app that never ran has no container with older settings.
        assert_eq!(shop_state(&setup).await?, (false, false));
        assert_eq!(deploy(&setup).await?.status, DeploymentStatus::Running);
        assert_eq!(shop_state(&setup).await?, (false, false));
        for change in changes {
            save(&setup, change).await?;
            assert_eq!(shop_state(&setup).await?, (true, false));
            assert_eq!(deploy(&setup).await?.status, DeploymentStatus::Running);
            assert_eq!(shop_state(&setup).await?, (false, false));
        }
        Ok(())
    }

    /// The request of the user: a setting of the proxy applies when it is saved, so it needs no
    /// deployment. The settings that start a deployment reach no container either.
    #[tokio::test]
    async fn a_proxy_or_policy_setting_needs_no_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        store_domain(&setup, "new.example.com").await?;
        assert_eq!(shop_state(&setup).await?, (false, false));
        save(&setup, |spec| {
            spec.auto_deploy = true;
            spec.require_approval = true;
        })
        .await?;
        assert_eq!(shop_state(&setup).await?, (false, false));
        Ok(())
    }

    /// The containers get the environment only when they start. The same value saved again is no
    /// change, and the answer must not show a value.
    #[tokio::test]
    async fn a_changed_environment_variable_needs_a_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let env = [("MODE", "s3cret-blue"), ("LEVEL", "s3cret-low")];
        env_state(&setup, &env).await?;
        deploy(&setup).await?;
        assert_eq!(env_state(&setup, &env).await?, (false, false));

        let changed = [("MODE", "s3cret-green"), ("LEVEL", "s3cret-low")];
        let added = [env[0], env[1], ("EXTRA", "s3cret-new")];
        let renamed = [("MODUS", "s3cret-blue"), ("LEVEL", "s3cret-low")];
        for other in [&changed[..], &added[..], &renamed[..], &env[..1]] {
            assert_eq!(env_state(&setup, other).await?, (true, false), "{other:?}");
        }
        let answer = serde_json::to_string(&setup.platform.apps().await?)?;
        assert!(!answer.contains("s3cret"));

        assert_eq!(env_state(&setup, &env).await?, (false, false));
        Ok(())
    }

    /// A deployment of a tag runs what the user asked for, so nothing saved waits for a
    /// deployment. A new branch in the settings does.
    #[tokio::test]
    async fn a_deployed_tag_needs_no_deployment_until_the_branch_changes() -> anyhow::Result<()> {
        let setup = setup_with(git_request()?).await?;
        let tagged = deploy_tag(&setup, "v1.2.0").await?;
        assert_eq!(shop_state(&setup).await?, (false, false));

        deploy(&setup).await?;
        roll_back(&setup, &tagged).await?;
        assert_eq!(shop_state(&setup).await?, (false, true));

        let moved = state_after(&setup, |spec| {
            spec.set_source_branch("next".parse().unwrap());
        });
        assert_eq!(moved.await?, (true, true));
        Ok(())
    }

    /// The decision of the user: after a rollback the notice stays, with its own text, because a
    /// deployment brings the saved settings back.
    #[tokio::test]
    async fn a_rollback_to_other_settings_needs_a_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let first = deploy(&setup).await?;
        save(&setup, change_image).await?;
        deploy(&setup).await?;

        roll_back(&setup, &first).await?;
        assert_eq!(shop_state(&setup).await?, (true, true));

        deploy(&setup).await?;
        assert_eq!(shop_state(&setup).await?, (false, false));
        Ok(())
    }

    /// Docker changes the limits of a running container in place, but it cannot remove one
    /// (`POST /containers/{id}/update` ignores a missing or zero memory limit).
    #[tokio::test]
    async fn only_a_limit_that_the_container_did_not_take_needs_a_deployment() -> anyhow::Result<()>
    {
        let setup = setup().await?;
        let deployment = deploy(&setup).await?;
        let container = container_of(&setup, &deployment);
        let limited = state_after(&setup, |spec| spec.limits.memory_bytes = Some(64 << 20));
        assert_eq!(limited.await?, (false, false));
        let taken = setup.runtime.state().limits.get(&container).copied();
        assert_eq!(
            taken.context("the limits")?.memory_bytes,
            Some(64 << 20),
            "the running container has the limit"
        );

        let removed = state_after(&setup, |spec| spec.limits.memory_bytes = None);
        assert_eq!(removed.await?, (true, false));

        deploy(&setup).await?;
        assert_eq!(shop_state(&setup).await?, (false, false));
        setup.runtime.state().containers.clear();
        let missing = state_after(&setup, |spec| spec.limits.pids_limit = Some(100));
        assert_eq!(missing.await?, (true, false));
        Ok(())
    }

    /// Docker removes the process limit of a running container (the Docker API reference of
    /// `POST /containers/{id}/update`: 0 or -1 is unlimited), so a removed process limit reaches
    /// the running container and needs no deployment.
    #[tokio::test]
    async fn a_removed_process_limit_needs_no_deployment() -> anyhow::Result<()> {
        let setup = setup().await?;
        let deployment = deploy(&setup).await?;
        let container = container_of(&setup, &deployment);
        let limited = state_after(&setup, |spec| spec.limits.pids_limit = Some(100));
        assert_eq!(limited.await?, (false, false));

        let removed = state_after(&setup, |spec| spec.limits.pids_limit = None);
        assert_eq!(removed.await?, (false, false));
        let taken = setup.runtime.state().limits.get(&container).copied();
        assert_eq!(taken.context("the limits")?.pids_limit, None);
        Ok(())
    }

    /// The swap limit is a part of the memory limit: without its own value it is twice the memory
    /// limit (the Docker documentation of `--memory-swap`), and the running container takes that
    /// value with the memory limit. So a removed swap limit needs no deployment.
    #[tokio::test]
    async fn a_removed_swap_limit_follows_the_memory_limit() -> anyhow::Result<()> {
        let setup = setup().await?;
        deploy(&setup).await?;
        let own_swap = state_after(&setup, |spec| {
            spec.limits.memory_bytes = Some(64 << 20);
            spec.limits.memory_swap_bytes = Some(256 << 20);
        });
        assert_eq!(own_swap.await?, (false, false));
        let no_swap = state_after(&setup, |spec| spec.limits.memory_swap_bytes = None);
        assert_eq!(no_swap.await?, (false, false));
        Ok(())
    }

    /// A password reset changes the password inside the running database, so the database needs
    /// no deployment.
    #[tokio::test]
    async fn a_database_needs_no_deployment_after_a_password_reset() -> anyhow::Result<()> {
        let (platform, _runtime, linked, _dir, _port) = deployed_with_database(false).await?;
        let db_id = linked.spec.uses_database.context("the database")?;
        platform
            .reset_database_password(db_id, None, "alice")
            .await?;
        idle(&platform, &[db_id, linked.id]).await?;
        assert_eq!(deploy_state(&platform, db_id).await?, (false, false));
        Ok(())
    }

    /// One damaged row must not hide the other apps, and nothing shows that the containers of the
    /// damaged one have the saved settings.
    #[tokio::test]
    async fn an_unreadable_snapshot_needs_a_deployment_and_hides_no_app() -> anyhow::Result<()> {
        let setup = setup().await?;
        let deployment = deploy(&setup).await?;
        let other = setup.platform.add_app(request("other"), 3).await?;
        sqlx::query("UPDATE deployments SET spec = '{' WHERE id = ?")
            .bind(deployment.id.to_string())
            .execute(setup.platform.store.pool())
            .await?;
        assert_eq!(shop_state(&setup).await?, (true, false));
        assert_eq!(
            deploy_state(&setup.platform, other.id).await?,
            (false, false)
        );
        Ok(())
    }

    /// A plain `pg_dumpall` dump.
    const CLUSTER_DUMP: &[u8] = b"--\n-- PostgreSQL database cluster dump\n--\n\
        CREATE TABLE users (id int);\n-- PostgreSQL database cluster dump complete\n";

    /// Stores a backup of the database, as `run_backup` does. The fake runtime gives no dump.
    async fn store_backup(platform: &Platform, db: &AppEntry) -> anyhow::Result<()> {
        let dir = platform.backup_dir.join(db.id.to_string());
        tokio::fs::create_dir_all(&dir).await?;
        let plain = dir.join("plain.sql");
        tokio::fs::write(&plain, CLUSTER_DUMP).await?;
        let gzipped = dir.join("1a2b.dump.gz");
        let (size, sha256) = super::super::transfer::gzip_file(&plain, &gzipped).await?;
        let manifest = serde_json::json!({
            "id": "1a2b", "app": db.id, "name": db.name, "engine": "postgres",
            "size": size, "sha256": sha256, "created_at": 1,
        });
        tokio::fs::write(dir.join("1a2b.json"), manifest.to_string()).await?;
        Ok(())
    }

    /// A running database with one tenant and one backup, and its new clone, which has no
    /// deployment yet.
    struct CloneSetup {
        platform: Arc<Platform>,
        runtime: Arc<FakeRuntime>,
        source: AppEntry,
        clone: AppEntry,
        _dir: TempDir,
    }

    async fn clone_setup() -> anyhow::Result<CloneSetup> {
        catalog();
        let (platform, runtime, _dir) = setup_platform().await?;
        let (source, _) = running_database(&platform, (None, None)).await?;
        platform.ensure_tenant(source.id, "a_shop").await?;
        store_backup(&platform, &source).await?;
        let mut request = request("main-db-clone");
        request.spec = source.spec.clone();
        request.spec.host_port = Some(platform.allocate_host_port().await?);
        let clone = platform.add_app(request, 2).await?;
        let password = EnvEntry {
            key: "POSTGRES_PASSWORD".parse()?,
            value: Some("cl0ne".into()),
            secret: true,
        };
        platform.set_env(clone.id, vec![password]).await?;
        Ok(CloneSetup {
            platform,
            runtime,
            source,
            clone,
            _dir,
        })
    }

    impl CloneSetup {
        async fn start(&self) -> anyhow::Result<DeploymentEntry> {
            self.platform
                .deploy_clone(self.source.id, self.clone.id, "cl0ne", "alice")
                .await
        }

        async fn end(&self, deployment: ShortId) -> anyhow::Result<DeploymentEntry> {
            settled(&self.platform, &[self.clone.id], deployment).await
        }

        /// Starts the clone and returns once its restore command runs, which then waits.
        async fn start_held(&self) -> anyhow::Result<DeploymentEntry> {
            self.runtime.state().exec_hang = Some("psql".into());
            let entry = self.start().await?;
            self.wait_for_exec(entry.id, "psql").await?;
            Ok(entry)
        }

        /// Waits until a command that contains `part` started in the container of the clone.
        async fn wait_for_exec(&self, deployment: ShortId, part: &str) -> anyhow::Result<()> {
            let container = proxy::container_name(self.clone.id, deployment)?;
            wait_until(part, || {
                let state = self.runtime.state();
                let mut execs = state.execs.iter();
                execs.any(|(name, command, _)| {
                    name == container.as_str() && command.join(" ").contains(part)
                })
            })
            .await
        }

        async fn assert_serves_nothing(&self) -> anyhow::Result<()> {
            let running = self.platform.store.running_deployment(self.clone.id);
            assert_eq!(running.await?, None);
            Ok(())
        }

        fn assert_no_container(&self, deployment: ShortId) -> anyhow::Result<()> {
            let container = proxy::container_name(self.clone.id, deployment)?;
            let names = self.runtime.names();
            assert!(!names.iter().any(|name| name == container.as_str()));
            Ok(())
        }
    }

    /// A clone is a copy of its source. One whose restore failed holds no copy, so it must not
    /// look like a good one: its deployment fails with the reason of the engine. The database
    /// stays, because its deployment holds that reason.
    #[tokio::test]
    async fn a_failed_restore_fails_the_deployment_of_a_clone() -> anyhow::Result<()> {
        let setup = clone_setup().await?;
        let refusal = "ERROR: role \"shop\" does not exist";
        setup.runtime.state().exec_error = Some(("psql".into(), refusal.into()));
        let entry = setup.start().await?;
        let ended = setup.end(entry.id).await?;
        assert_eq!(ended.status, DeploymentStatus::Failed);
        let message = ended.message.context("the reason")?;
        assert!(message.contains(refusal), "{message}");
        setup.assert_serves_nothing().await?;
        assert_eq!(setup.platform.app(setup.clone.id).await?.id, setup.clone.id);
        setup.assert_no_container(entry.id)
    }

    /// A clone serves only its complete data, and no other job may change the database before
    /// that. The tenants of the source sign in to the clone with the same passwords, so the
    /// clone sets these passwords before it serves too.
    #[tokio::test]
    async fn a_clone_serves_only_after_its_restore() -> anyhow::Result<()> {
        let setup = clone_setup().await?;
        let entry = setup.start_held().await?;
        let held = setup.platform.deployment(entry.id).await?;
        assert_ne!(held.status, DeploymentStatus::Running);
        setup.assert_serves_nothing().await?;
        let manual = DeploymentTrigger::Manual;
        let other = setup.platform.deploy(setup.clone.id, "bob", manual).await;
        let err = other.unwrap_err().downcast::<Error>()?;
        assert!(matches!(err, Error::AppBusy { .. }), "{err:?}");

        let tenant_script = "r3v3rs3-tenant";
        setup.runtime.state().exec_hang = Some(tenant_script.into());
        setup.wait_for_exec(entry.id, tenant_script).await?;
        setup.assert_serves_nothing().await?;

        setup.runtime.state().exec_hang = None;
        let ended = setup.end(entry.id).await?;
        assert_eq!(ended.status, DeploymentStatus::Running, "{ended:?}");
        Ok(())
    }

    /// A restore can run for hours, so a user must be able to cancel it.
    #[tokio::test]
    async fn a_cancel_ends_the_restore_of_a_clone() -> anyhow::Result<()> {
        let setup = clone_setup().await?;
        let entry = setup.start_held().await?;
        setup.platform.cancel_deployment(entry.id, "bob").await?;
        let end = tokio::time::timeout(Duration::from_secs(10), setup.end(entry.id));
        let ended = end
            .await
            .context("the restore still holds the database")??;
        assert_eq!(ended.status, DeploymentStatus::Cancelled);
        setup.assert_serves_nothing().await?;
        setup.assert_no_container(entry.id)
    }

    /// A refused request must change nothing: without a dump of the source there is no clone, so
    /// no empty database may stay.
    #[tokio::test]
    async fn a_clone_without_a_dump_leaves_no_database() -> anyhow::Result<()> {
        let setup = clone_setup().await?;
        let backups = setup.platform.backup_dir.join(setup.source.id.to_string());
        tokio::fs::remove_dir_all(backups).await?;
        assert!(setup.start().await.is_err());
        let apps = setup.platform.apps().await?;
        let ids: Vec<ShortId> = apps.iter().map(|app| app.id).collect();
        assert_eq!(ids, [setup.source.id]);
        Ok(())
    }

    /// The ended deployment of a new database from an S3 snapshot whose restore command fails
    /// with `output`. The new database serves nothing.
    async fn failed_s3_restore(output: String) -> anyhow::Result<DeploymentEntry> {
        catalog();
        let (platform, runtime, _dir) = setup_platform().await?;
        let mut server = mockito::Server::new_async().await;
        let _bucket = server
            .mock("GET", mockito::Matcher::Any)
            .with_body(CLUSTER_DUMP)
            .create_async()
            .await;
        super::super::tests::set_s3(&platform, &server.url(), "db").await?;
        runtime.state().exec_error = Some(("psql".into(), output));
        let request = serde_json::from_value(serde_json::json!({
            "key": "db/shop/1a2b.dump.gz", "new_database_name": "shop", "engine": "postgres",
        }))?;
        let restored = platform.restore_s3_backup(request, "alice").await?;
        let id = restored.app_id.context("the new database")?;
        let deployments = platform.deployments(id).await?;
        let [entry] = deployments.as_slice() else {
            bail!("one deployment: {deployments:?}");
        };
        let ended = settled(&platform, &[id], entry.id).await?;
        assert_eq!(platform.store.running_deployment(id).await?, None);
        Ok(ended)
    }

    /// A new database from an S3 snapshot follows the rule of a clone. The error of an engine
    /// can be as long as its whole output, and the message of a deployment goes into the
    /// database and the notifications, so it keeps only the start and the end.
    #[tokio::test]
    async fn a_failed_s3_restore_fails_the_new_database_with_a_short_reason() -> anyhow::Result<()>
    {
        let output = format!("first line{}last line", "x".repeat(1 << 20));
        let ended = failed_s3_restore(output).await?;
        assert_eq!(ended.status, DeploymentStatus::Failed);
        let message = ended.message.context("the reason")?;
        assert!(message.contains("first line") && message.contains("last line"));
        assert!(message.len() < 8 << 10, "{} bytes", message.len());
        Ok(())
    }
}
