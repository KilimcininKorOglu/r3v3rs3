//! The pre-deploy and post-deploy commands.

use super::container::{app_label, ensure_shared_network, log_tail};
use super::*;

/// The pre-deploy command of an app, when it has one.
pub(super) fn pre_deploy_command(spec: &AppSpec) -> Option<&str> {
    let command = spec.lifecycle_hooks.as_ref()?.pre_deploy.as_deref()?;
    Some(command).filter(|command| !command.trim().is_empty())
}

/// The name of the container that runs the pre-deploy command of a deployment.
pub(super) fn hook_container(job: &Job) -> anyhow::Result<ContainerName> {
    Ok(format!("{HOOK_PREFIX}{}-{}", job.app, job.deployment).parse()?)
}

impl Platform {
    pub(super) async fn run_pre_deploy_hook(&self, job: &Job, digest: &str) -> anyhow::Result<()> {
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

    pub(super) async fn run_post_deploy_hook(&self, job: &Job) {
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
}
