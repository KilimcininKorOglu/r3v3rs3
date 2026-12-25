//! The start, approval, cancellation and rollback of a deployment.

use super::*;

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

    pub(super) async fn insert_pending(
        &self,
        new: NewDeployment<'_>,
    ) -> anyhow::Result<DeploymentEntry> {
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
    pub(in crate::platform) async fn deploy_restored(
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
    pub(in crate::platform) async fn approve_window_deployment(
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
    pub(in crate::platform) async fn release_skipped(
        self: &Arc<Self>,
        lock: AppLock,
        app: ShortId,
    ) {
        drop(lock);
        self.clone().run_queued_hook(app).await;
    }

    /// Starts a deployment that no person asked for, such as an image auto-update. Returns
    /// `None` when the app is stopped. The app is read under its lock, so a stop that ended
    /// after the check of the caller keeps the app stopped.
    pub(in crate::platform) async fn deploy_automatic(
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

    pub(super) fn build_approval_job(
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
