//! The deployment of a Compose app.

use super::environment::merge_env_vars;
use super::hooks::{hook_container, pre_deploy_command};
use super::*;

impl Platform {
    /// Starts the services of a Compose deployment on its targets in turn, and waits for the
    /// health check of the container that receives the requests.
    pub(super) async fn start_compose(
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
    pub(super) async fn restore_services(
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
    pub(super) async fn compose_env(
        &self,
        app_env: &[EnvVar],
        user: &DatabaseUser<'_>,
        runtime: &dyn ContainerRuntime,
    ) -> anyhow::Result<Vec<EnvVar>> {
        let mut env = app_env.to_vec();
        merge_env_vars(&mut env, self.database_env(user, runtime).await?);
        Ok(env)
    }

    pub(super) async fn rollback_previous_compose(&self, app: ShortId, prev: &PreviousCompose) {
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
}
