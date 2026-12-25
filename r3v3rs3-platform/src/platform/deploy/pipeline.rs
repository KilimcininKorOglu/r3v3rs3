//! The steps of a deployment job and the way back after a failure.

use super::*;

impl Platform {
    pub(super) async fn run_job(&self, job: &Job) {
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

    pub(super) async fn run_pipeline(&self, job: &Job) {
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

    /// Starts the services of the previous deployment on one target again.
    pub(super) async fn restore_previous(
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

    /// Loads the data of a new database before its first container serves. No old container uses
    /// the data, so a cancellation can stop the restore at any point.
    pub(super) async fn restore_first(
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
    pub(super) async fn prepare_database(
        &self,
        backend: &Backend,
        job: &Job,
        name: &ContainerName,
    ) -> anyhow::Result<()> {
        let engine = job.spec.database.as_deref();
        if super::super::mongo::replica_set(engine, job.app_target) {
            return self
                .ensure_replica_set(job.app, &*backend.runtime, name, job.spec.port)
                .await;
        }
        if engine == Some("redis") && super::super::wal::archives(engine, job.app_target) {
            return self.ensure_aof(job.app, &backend.runtime, name).await;
        }
        Ok(())
    }
}
