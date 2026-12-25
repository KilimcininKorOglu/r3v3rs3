//! Tells which apps run older settings than the saved ones, so that only a deployment applies
//! the change.

use super::store::{RunningSnapshot, StoredEnv};
use super::{Platform, proxy};
use r3v3rs3_api::container::ResourceLimits;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppEntry, AppSpec};
use tracing::error;

impl Platform {
    /// Sets `deploy_needed` and `running_rollback` of every app in `apps`. With `only`, the
    /// store reads the running deployment of that app alone.
    pub(super) async fn mark_deploy_needed(
        &self,
        apps: &mut [AppEntry],
        only: Option<ShortId>,
    ) -> anyhow::Result<()> {
        let running = self.store.running_snapshots(only).await?;
        if running.is_empty() {
            return Ok(());
        }
        let saved_env = self.store.saved_env(only).await?;
        for app in apps {
            let Some(running) = running.get(&app.id) else {
                continue;
            };
            let env = saved_env.get(&app.id).map(Vec::as_slice);
            app.deploy_needed = self.differs(app, running, env.unwrap_or_default());
            app.running_rollback = running.rollback;
        }
        Ok(())
    }

    /// A snapshot that cannot be read counts as different: nothing shows that its containers
    /// have the saved settings, and one bad row must not hide the other apps.
    fn differs(&self, app: &AppEntry, running: &RunningSnapshot, saved: &[StoredEnv]) -> bool {
        let Some((spec, env)) = running.content() else {
            return true;
        };
        // A password reset changes the variable of a database after the database took the new
        // password, so the environment of a database app needs no deployment.
        app.spec.needs_deployment(&spec)
            || (app.spec.database.is_none() && self.env_differs(app.id, saved, &env))
    }

    fn env_differs(&self, app: ShortId, saved: &[StoredEnv], running: &[StoredEnv]) -> bool {
        let unchanged = |var: &StoredEnv| {
            let old = running.iter().find(|old| old.key == var.key);
            old.is_some_and(|old| self.same_value(app, var, old))
        };
        saved.len() != running.len() || !saved.iter().all(unchanged)
    }

    /// Compares two sealed values. Each seal of the same value has other bytes, so different
    /// bytes are opened. A value that cannot be opened counts as changed, and the deployment
    /// that the user then starts reports the error.
    fn same_value(&self, app: ShortId, saved: &StoredEnv, running: &StoredEnv) -> bool {
        if saved.sealed == running.sealed {
            return true;
        }
        match (self.open_value(app, saved), self.open_value(app, running)) {
            (Ok(saved), Ok(running)) => saved == running,
            _ => false,
        }
    }

    /// Gives the running containers of an app its saved limits. The app is saved already, so a
    /// failure does not fail the save: `deploy_needed` stays set until a deployment sets the
    /// limits.
    pub(super) async fn sync_running_limits(&self, app: &AppEntry) {
        if let Err(err) = self.update_running_limits(app).await {
            error!(app = %app.id, "failed to change the limits of the running container: {err:#}");
        }
    }

    /// Changes the limits on every target and records them in the snapshot of the running
    /// deployment, so that they need no deployment. Docker cannot remove a memory or CPU limit
    /// from a running container, so the snapshot keeps one that the saved app no longer has.
    async fn update_running_limits(&self, app: &AppEntry) -> anyhow::Result<()> {
        let Some(deployment) = self.store.running_deployment(app.id).await? else {
            return Ok(());
        };
        let Some((running, _)) = self.store.deployment_snapshot(deployment).await? else {
            return Ok(());
        };
        let none = ResourceLimits::default();
        if app.spec.limits == none && running.limits == none {
            return Ok(());
        }
        let limits = app.spec.limits.taken_over(running.limits);
        if self
            .set_limits_on_targets(app, deployment, &running)
            .await?
        {
            self.store
                .set_deployment_limits(deployment, &limits)
                .await?;
        }
        Ok(())
    }

    /// Returns whether the container of every target took the limits.
    async fn set_limits_on_targets(
        &self,
        app: &AppEntry,
        deployment: ShortId,
        running: &AppSpec,
    ) -> anyhow::Result<bool> {
        let container = proxy::container_name(app.id, deployment)?;
        let mut applied = true;
        for target in running.targets_or_default(app.target) {
            applied &= self
                .runtime(target)
                .update_container_limits(&container, &app.spec.limits)
                .await?;
        }
        Ok(applied)
    }
}
