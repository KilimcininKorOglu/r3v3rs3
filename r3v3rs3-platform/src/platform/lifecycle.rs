//! Stops, starts and restarts the containers of the running deployment of an app, without a new
//! deployment: no build, no pull and no new container.
//!
//! A stopped app keeps its proxy, which answers with the 503 page of the error page theme. The
//! mark is set before the containers stop and cleared after they start, so a partial failure
//! leaves a stopped app, and the refresh loop stops the containers that still run.

use super::compose::project_name;
use super::deploy::AppLock;
use super::store::RunningDeployment;
use super::wal::db_helper_name;
use super::{Platform, not_found, proxy};
use crate::audit::AuditRecord;
use crate::runtime::PruneKeep;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppEntry, AppSource};
use std::sync::Arc;
use std::time::Duration;

/// The time the processes of a container get to exit before Docker kills them.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

impl Platform {
    /// Stops the containers of an app and answers its domains with 503.
    pub async fn stop_app(self: &Arc<Self>, id: ShortId) -> anyhow::Result<AppEntry> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let result = self.stop_locked(&app).await;
        self.release(lock, id).await;
        result?;
        self.app(id).await
    }

    /// Starts the stopped containers of an app again and routes its domains to them.
    pub async fn start_app(self: &Arc<Self>, id: ShortId) -> anyhow::Result<AppEntry> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let result = self.start_locked(&app).await;
        self.release(lock, id).await;
        result?;
        self.app(id).await
    }

    /// Stops and starts the containers of an app; a stopped app only starts.
    pub async fn restart_app(self: &Arc<Self>, id: ShortId) -> anyhow::Result<AppEntry> {
        let app = self.app(id).await?;
        let lock = self.lock_app(&app)?;
        let result = self.restart_locked(&app).await;
        self.release(lock, id).await;
        result?;
        self.app(id).await
    }

    async fn restart_locked(&self, app: &AppEntry) -> anyhow::Result<()> {
        if !app.stopped {
            self.stop_locked(app).await?;
        }
        self.start_locked(app).await
    }

    /// Whether an automatic job of `app` must not run because the app is stopped. The first
    /// skip of each `job` during a stop goes to the audit log; a job that its schedule keeps
    /// due is not audited again in every round.
    pub(super) fn skips_stopped(&self, app: &AppEntry, job: &str) -> bool {
        if !app.stopped {
            return false;
        }
        let first = self
            .stopped_skips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((app.id, job.to_string()));
        if first && let Some(audit) = &self.audit {
            let record = AuditRecord::new(AuditAction::SkipStoppedApp)
                .id(app.id)
                .summary(format!("{}: skipped {job}: app stopped", app.name));
            audit.record("system", None, record);
        }
        tracing::info!(app = %app.name, job, "skipped: app stopped");
        true
    }

    async fn stop_locked(&self, app: &AppEntry) -> anyhow::Result<()> {
        let deployment = self.serving(app).await?;
        self.stopped_skips
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(id, _)| *id != app.id);
        self.store.set_app_stopped(app.id, true).await?;
        self.set_running(&deployment, false).await
    }

    async fn start_locked(&self, app: &AppEntry) -> anyhow::Result<()> {
        let deployment = self.serving(app).await?;
        self.set_running(&deployment, true).await?;
        self.store.set_app_stopped(app.id, false).await?;
        Ok(())
    }

    /// Sends the new proxies and runs a webhook that arrived while the app was locked.
    async fn release(self: &Arc<Self>, lock: AppLock, id: ShortId) {
        drop(lock);
        self.publish().await;
        self.clone().run_queued_hook(id).await;
    }

    /// The running deployment of an app, with the spec that started its containers.
    async fn serving(&self, app: &AppEntry) -> anyhow::Result<RunningDeployment> {
        let deployment = self
            .store
            .running_deployments()
            .await?
            .into_iter()
            .find(|deployment| deployment.app == app.id);
        deployment.ok_or_else(|| {
            Error::AppNotDeployed {
                name: app.name.to_string(),
            }
            .into()
        })
    }

    /// Stops or starts the containers of a deployment on every target that runs them.
    async fn set_running(&self, deployment: &RunningDeployment, run: bool) -> anyhow::Result<()> {
        for target in deployment.spec.targets_or_default(deployment.target) {
            self.set_running_on(deployment, target, run).await?;
        }
        Ok(())
    }

    async fn set_running_on(
        &self,
        deployment: &RunningDeployment,
        target: ShortId,
        run: bool,
    ) -> anyhow::Result<()> {
        let backend = self.backend(target);
        if matches!(deployment.spec.source, AppSource::Compose { .. }) {
            let project = project_name(deployment.app)?;
            return match run {
                true => backend.compose.start(&project).await,
                false => backend.compose.stop(&project).await,
            };
        }
        let name = proxy::container_name(deployment.app, deployment.id)?;
        match run {
            true => backend.runtime.start_container(&name).await,
            false => backend.runtime.stop_container(&name, STOP_TIMEOUT).await,
        }
    }

    /// Stops the containers of stopped apps that run again: a container with the restart
    /// policy `always` starts with the Docker Engine. An app that another job holds is left to
    /// the next round, and the failure of one app, such as an offline agent, does not hold up
    /// the others.
    pub(super) async fn keep_stopped_apps_down(&self) -> anyhow::Result<()> {
        for deployment in self.store.running_deployments().await? {
            if !deployment.stopped {
                continue;
            }
            if let Err(err) = self.keep_down(&deployment).await {
                tracing::warn!(app = %deployment.app_name, error = %format!("{err:#}"), "cannot keep a stopped app down");
            }
        }
        Ok(())
    }

    async fn keep_down(&self, deployment: &RunningDeployment) -> anyhow::Result<()> {
        let app = self.store.app(deployment.app).await?;
        let app = app.ok_or_else(|| not_found(deployment.app))?;
        let Ok(_lock) = self.lock_app(&app) else {
            return Ok(());
        };
        // A start that ended before the lock was taken cleared the mark: its container stays.
        let stopped = self.store.app(deployment.app).await?;
        if !stopped.is_some_and(|app| app.stopped) {
            return Ok(());
        }
        self.stop_running_containers(deployment).await
    }

    /// The containers on `target` that a prune keeps: those of the stopped apps, so that a
    /// start finds them again, and those of every app that a job holds, because a deployment
    /// creates its container before it starts it and a database recovery stops the database and
    /// starts it again.
    pub(super) async fn prune_keep(&self, target: ShortId) -> anyhow::Result<PruneKeep> {
        let mut keep = PruneKeep::default();
        for deployment in self.store.running_deployments().await? {
            let targets = deployment.spec.targets_or_default(deployment.target);
            if !deployment.stopped || !targets.contains(&target) {
                continue;
            }
            if matches!(deployment.spec.source, AppSource::Compose { .. }) {
                keep.projects.push(project_name(deployment.app)?);
            } else {
                let name = proxy::container_name(deployment.app, deployment.id)?;
                keep.containers.push(name);
            }
        }
        // Read last, so that a job which starts during the query above is seen.
        self.keep_held_apps(&mut keep)?;
        Ok(keep)
    }

    /// Adds every container of the apps that a job holds, and the helpers of the volume backups,
    /// whose jobs hold no app.
    fn keep_held_apps(&self, keep: &mut PruneKeep) -> anyhow::Result<()> {
        keep.containers.extend(self.volume_helpers.in_use());
        keep.apps = self.busy_apps().iter().copied().collect();
        for app in &keep.apps {
            keep.projects.push(project_name(*app)?);
            keep.containers.push(db_helper_name(*app)?);
        }
        Ok(())
    }

    async fn stop_running_containers(&self, deployment: &RunningDeployment) -> anyhow::Result<()> {
        let name = proxy::container_name(deployment.app, deployment.id)?;
        for target in deployment.spec.targets_or_default(deployment.target) {
            let info = self.runtime(target).inspect_container(&name).await?;
            if info.is_some_and(|info| info.running) {
                tracing::warn!(app = %deployment.app_name, %target, "a stopped app runs again; stopping it");
                self.set_running_on(deployment, target, false).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{FakeCompose, FakeRuntime};
    use super::super::store::NewDeployment;
    use super::super::tests::{TempDir, platform_with, request};
    use super::*;
    use crate::discovery::DiscoveredProxy;
    use anyhow::Context as _;
    use r3v3rs3_api::container::{APP_LABEL, COMPOSE_PROJECT_LABEL, ContainerName, VolumeMount};
    use r3v3rs3_api::platform::{DeploymentTrigger, PlatformConfig};
    use r3v3rs3_api::proxy::ProxyKind;
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;

    struct Setup {
        platform: Arc<Platform>,
        runtime: Arc<FakeRuntime>,
        compose: Arc<FakeCompose>,
        audit: Arc<crate::audit::MemoryAuditStore>,
        _dir: TempDir,
    }

    async fn setup() -> anyhow::Result<Setup> {
        let (command, mut commands) = mpsc::channel(1);
        // The proxies go to a server that reads every command.
        tokio::spawn(async move { while commands.recv().await.is_some() {} });
        let (mut platform, runtime, dir) =
            platform_with(&PlatformConfig::default(), command).await?;
        let compose = Arc::new(FakeCompose::new(runtime.clone()));
        platform.compose = compose.clone();
        let audit = Arc::new(crate::audit::MemoryAuditStore::new());
        platform.audit = Some(Arc::new(crate::audit::AuditLog::new(
            audit.clone(),
            String::new(),
        )));
        Ok(Setup {
            platform: Arc::new(platform),
            runtime,
            compose,
            audit,
            _dir: dir,
        })
    }

    /// The summaries of the skip records, once the background writes landed.
    async fn skip_records(
        audit: &crate::audit::MemoryAuditStore,
        count: usize,
    ) -> anyhow::Result<Vec<String>> {
        use crate::audit::{AuditFilter, AuditStore};
        let filter = AuditFilter {
            since: 0,
            until: u64::MAX,
            username: None,
            resource_id: None,
            action: Some(AuditAction::SkipStoppedApp),
            search: None,
            limit: 100,
        };
        for _ in 0..200 {
            let entries = audit.query(&filter).await?;
            if entries.len() >= count {
                return Ok(entries.into_iter().map(|e| e.summary).collect());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("fewer than {count} skip records")
    }

    /// An app with a domain whose deployment runs in the container that this returns.
    async fn deployed(
        platform: &Platform,
        source: Option<AppSource>,
    ) -> anyhow::Result<(ShortId, ContainerName)> {
        let mut request = request("shop");
        request.spec.domains = vec!["shop.example.com".parse()?];
        let mut app = platform.add_app(request, 1).await?;
        if let Some(source) = source {
            app.spec.source = source;
            platform.store.update_app(&app).await?;
        }
        let deployment =
            NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        platform.store.insert_deployment(&deployment).await?;
        platform
            .store
            .finish_deployment(app.id, deployment.id, 3)
            .await?;
        Ok((app.id, proxy::container_name(app.id, deployment.id)?))
    }

    fn running(runtime: &FakeRuntime, name: &ContainerName) -> bool {
        runtime.state().containers[name.as_str()].running
    }

    async fn shop_proxy(platform: &Platform) -> anyhow::Result<DiscoveredProxy> {
        let (proxies, _) = platform.read_proxies().await?;
        proxies.into_iter().next().context("the app has no proxy")
    }

    fn http(proxy: &DiscoveredProxy) -> &r3v3rs3_api::proxy::HttpProxy {
        match &proxy.definition.kind {
            ProxyKind::Http(http) => http,
            _ => panic!("not an HTTP proxy"),
        }
    }

    /// Stop keeps the container and the proxy: the domain answers the 503 page of the theme
    /// instead of a connection error. Start runs the same container again, with no new
    /// container, build or pull, and the proxy routes to it as before.
    #[tokio::test]
    async fn a_stopped_app_keeps_its_container_and_answers_503() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        let before = shop_proxy(&setup.platform).await?;

        assert!(setup.platform.stop_app(id).await?.stopped);
        assert!(!running(&setup.runtime, &name));
        check_stopped_proxy(&before, &shop_proxy(&setup.platform).await?);

        assert!(!setup.platform.start_app(id).await?.stopped);
        assert!(running(&setup.runtime, &name));
        check_nothing_created(&setup.runtime, &name);
        assert_eq!(shop_proxy(&setup.platform).await?, before);
        Ok(())
    }

    fn check_stopped_proxy(before: &DiscoveredProxy, stopped: &DiscoveredProxy) {
        assert_eq!(stopped.key, before.key, "the proxy id changed");
        assert_eq!(stopped.definition.acme, before.definition.acme);
        let maintenance = &http(stopped).maintenance;
        assert!(maintenance.enabled && maintenance.error_page && maintenance.status == 503);
    }

    /// The same container runs, and nothing was built, pulled or created.
    fn check_nothing_created(runtime: &FakeRuntime, name: &ContainerName) {
        assert_eq!(runtime.names(), [name.to_string()]);
        let state = runtime.state();
        assert!(state.builds.is_empty() && state.specs.is_empty() && state.images.is_empty());
    }

    /// Restart of a running app stops and starts the same container; of a stopped app it
    /// only starts it.
    #[tokio::test]
    async fn a_restart_runs_the_same_container_again() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        assert!(!setup.platform.restart_app(id).await?.stopped);
        assert!(running(&setup.runtime, &name));
        setup.platform.stop_app(id).await?;
        assert!(!setup.platform.restart_app(id).await?.stopped);
        assert!(running(&setup.runtime, &name));
        assert_eq!(setup.runtime.names(), [name.to_string()]);
        Ok(())
    }

    /// A Compose app stops and starts its whole project, never `up` or `down`.
    #[tokio::test]
    async fn a_compose_app_stops_and_starts_its_project() -> anyhow::Result<()> {
        let setup = setup().await?;
        let source = AppSource::Compose {
            repository: None,
            branch: "main".parse()?,
            file: None,
            service: "web".parse()?,
            connection: None,
            compose_yaml: None,
        };
        let (id, _) = deployed(&setup.platform, Some(source)).await?;
        setup.platform.stop_app(id).await?;
        setup.platform.start_app(id).await?;
        let project = project_name(id)?;
        assert_eq!(
            setup.compose.state().calls,
            [format!("stop {project}"), format!("start {project}")]
        );
        Ok(())
    }

    /// Without a running deployment there is nothing to stop or start: a clear 400 error.
    #[tokio::test]
    async fn an_app_without_a_deployment_cannot_stop_or_start() -> anyhow::Result<()> {
        let setup = setup().await?;
        let app = setup.platform.add_app(request("shop"), 1).await?;
        for result in [
            setup.platform.stop_app(app.id).await,
            setup.platform.start_app(app.id).await,
        ] {
            let err = result
                .err()
                .context("a stop or start without a deployment worked")?;
            assert!(
                matches!(err.downcast_ref(), Some(Error::AppNotDeployed { .. })),
                "{err:#}"
            );
        }
        assert!(!setup.platform.app(app.id).await?.stopped);
        Ok(())
    }

    /// A container with the restart policy `always` comes back when the Docker Engine starts;
    /// the refresh stops it again, and a deployment that serves clears the mark.
    #[tokio::test]
    async fn a_stopped_app_stays_down_until_a_deployment_serves() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        setup.platform.stop_app(id).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        setup.platform.keep_stopped_apps_down().await?;
        assert!(!running(&setup.runtime, &name));

        let app = setup.platform.app(id).await?;
        let next = NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?;
        setup.platform.store.insert_deployment(&next).await?;
        setup
            .platform
            .store
            .finish_deployment(id, next.id, 4)
            .await?;
        assert!(!setup.platform.app(id).await?.stopped);
        Ok(())
    }

    /// Source: a start that answered with success must hold. The refresh reads the stopped apps
    /// first and stops them later, so a start between the two must not lose its container.
    #[tokio::test]
    async fn a_start_after_the_read_of_the_stopped_apps_keeps_its_container() -> anyhow::Result<()>
    {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        setup.platform.stop_app(id).await?;
        let read = setup.platform.store.running_deployments().await?;
        assert!(read[0].stopped);

        setup.platform.start_app(id).await?;
        assert!(running(&setup.runtime, &name));
        setup.platform.keep_down(&read[0]).await?;

        assert!(
            running(&setup.runtime, &name),
            "the started app was stopped"
        );
        assert!(!setup.platform.app(id).await?.stopped);
        Ok(())
    }

    /// A prune keeps the stopped container of a stopped app, so a start finds it; once the app
    /// runs, nothing is kept.
    #[tokio::test]
    async fn a_prune_keeps_the_container_of_a_stopped_app() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        setup.platform.stop_app(id).await?;
        setup.platform.run_prune().await?;
        setup.platform.start_app(id).await?;
        setup.platform.run_prune().await?;
        let keeps = setup.runtime.state().prune_keeps.clone();
        let expected = PruneKeep {
            containers: vec![name],
            ..Default::default()
        };
        assert_eq!(keeps, [expected, PruneKeep::default()]);
        Ok(())
    }

    /// Source: a deployment creates its container before it starts it, and a database recovery
    /// stops the database, runs a helper on its data and starts the database again. A prune that
    /// deletes one of these containers in between breaks the job. Once the job ends, a stopped
    /// container is garbage again.
    #[tokio::test]
    async fn a_prune_keeps_the_containers_of_an_app_that_a_job_holds() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, _) = deployed(&setup.platform, None).await?;
        let app = setup.platform.app(id).await?;
        let lock = setup.platform.lock_app(&app)?;
        setup.platform.run_prune().await?;
        drop(lock);
        setup.platform.run_prune().await?;
        let keeps = setup.runtime.state().prune_keeps.clone();
        let [held, free] = keeps.as_slice() else {
            anyhow::bail!("expected two prunes: {keeps:?}");
        };

        let label = |key: &str, value: &str| BTreeMap::from([(key.to_string(), value.to_string())]);
        let helper = format!("r3v3rs3-pitr-{id}");
        for (name, labels) in [
            ("deployment", label(APP_LABEL, &id.to_string())),
            (
                "compose",
                label(COMPOSE_PROJECT_LABEL, &format!("r3v3rs3-{id}")),
            ),
            (helper.as_str(), BTreeMap::new()),
        ] {
            assert!(held.keeps(name, &labels), "{name} is not kept: {held:?}");
            assert!(!free.keeps(name, &labels), "{name} stays kept: {free:?}");
        }
        assert!(!held.keeps("other", &label(APP_LABEL, "zzz-zzz")));
        Ok(())
    }

    /// Source: a volume backup creates its helper container before it starts it, without the app
    /// lock. A prune that deletes the helper in between breaks the backup or the restore. A
    /// helper that no job uses any more is garbage.
    #[tokio::test]
    async fn a_prune_keeps_the_helper_of_a_volume_backup() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, _) = deployed(&setup.platform, None).await?;
        let app = setup.platform.app(id).await?;
        let mount = VolumeMount {
            volume: "shop-data".parse()?,
            target: "/data".parse()?,
            read_only: false,
        };
        let runtime = setup.platform.runtime(app.target);
        let helper = setup
            .platform
            .start_volume_helper(&runtime, &app, &mount, true)
            .await?;
        let name = helper.name.to_string();
        setup.platform.run_prune().await?;
        drop(helper);
        setup.platform.run_prune().await?;

        let keeps = setup.runtime.state().prune_keeps.clone();
        let kept: Vec<bool> = keeps
            .iter()
            .map(|keep| keep.keeps(&name, &BTreeMap::new()))
            .collect();
        assert_eq!(kept, [true, false], "{name}: {keeps:?}");
        Ok(())
    }

    /// A new image of a stopped app with auto-deploy deploys nothing; the skip is audited once
    /// while the schedule stays due, and once more after the next stop.
    #[tokio::test]
    async fn a_stopped_app_skips_an_image_auto_update() -> anyhow::Result<()> {
        let setup = setup().await?;
        let id = stopped_auto_deploy_app(&setup).await?;
        auto_update(&setup.platform, id).await?;
        auto_update(&setup.platform, id).await?;
        assert_eq!(setup.platform.store.deployments(id, 10).await?.len(), 1);

        start_and_stop_again(&setup.platform, id).await?;
        auto_update(&setup.platform, id).await?;
        skip_records(&setup.audit, 2).await?;
        // The writes run in the background; a repeated record would land in this time.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let records = skip_records(&setup.audit, 2).await?;
        let expected = "shop: skipped image auto-update: app stopped";
        assert_eq!(records, [expected, expected]);
        Ok(())
    }

    /// A running app with auto-deploy, stopped.
    async fn stopped_auto_deploy_app(setup: &Setup) -> anyhow::Result<ShortId> {
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        let mut app = setup.platform.app(id).await?;
        app.spec.auto_deploy = true;
        setup.platform.store.update_app(&app).await?;
        setup.platform.stop_app(id).await?;
        Ok(id)
    }

    /// Starts a stopped app and stops it again: a new stop.
    async fn start_and_stop_again(platform: &Arc<Platform>, id: ShortId) -> anyhow::Result<()> {
        platform.start_app(id).await?;
        platform.stop_app(id).await?;
        Ok(())
    }

    /// A running app with auto-deploy, as the image check read it before it asked the registry.
    async fn checked_auto_deploy_app(setup: &Setup) -> anyhow::Result<AppEntry> {
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        let mut app = setup.platform.app(id).await?;
        app.spec.auto_deploy = true;
        setup.platform.store.update_app(&app).await?;
        setup.platform.app(id).await
    }

    /// The registry holds the tag `1.28` of the image of `checked`.
    async fn find_newer_tag(platform: &Arc<Platform>, checked: &AppEntry) -> anyhow::Result<()> {
        let status: r3v3rs3_api::platform::ImageUpdateStatus = serde_json::from_value(
            serde_json::json!({ "update_available": true, "latest_tag": "1.28", "checked_at": 1 }),
        )?;
        super::super::image_check::auto_deploy_if_needed(platform, checked, &status).await
    }

    /// The image check reads an app, asks the registry and then saves the newer tag. An edit
    /// of the administrator that lands while the registry answers must stay: the automatic
    /// update changes the image and nothing else.
    #[tokio::test]
    async fn an_image_auto_update_keeps_an_edit_made_during_the_check() -> anyhow::Result<()> {
        let setup = setup().await?;
        let checked = checked_auto_deploy_app(&setup).await?;
        let mut edited = checked.clone();
        edited.spec.port = 8080;
        edited.updated_at += 1;
        setup.platform.store.update_app(&edited).await?;

        find_newer_tag(&setup.platform, &checked).await?;
        let stored = setup.platform.app(checked.id).await?;
        assert_eq!(stored.spec.port, 8080, "the edit was lost");
        let image = "nginx:1.28".parse()?;
        assert_eq!(stored.spec.source, AppSource::Image { image });
        Ok(())
    }

    /// The administrator moves the app to another image while the registry answers. The tag
    /// that the check found belongs to the old image, so it must not be saved or deployed.
    #[tokio::test]
    async fn an_image_auto_update_leaves_an_app_that_changed_its_image() -> anyhow::Result<()> {
        let setup = setup().await?;
        let checked = checked_auto_deploy_app(&setup).await?;
        let mut edited = checked.clone();
        let image: r3v3rs3_api::container::ImageRef = "caddy:2".parse()?;
        edited.spec.source = AppSource::Image { image };
        edited.updated_at += 1;
        setup.platform.store.update_app(&edited).await?;

        find_newer_tag(&setup.platform, &checked).await?;
        let stored = setup.platform.app(checked.id).await?;
        assert_eq!(stored.spec.source, edited.spec.source);
        let deployments = setup.platform.store.deployments(checked.id, 10).await?;
        assert_eq!(deployments.len(), 1, "the old image was deployed");
        Ok(())
    }

    /// The image check found a newer image of the app.
    async fn auto_update(platform: &Arc<Platform>, id: ShortId) -> anyhow::Result<()> {
        let status: r3v3rs3_api::platform::ImageUpdateStatus = serde_json::from_value(
            serde_json::json!({ "update_available": true, "checked_at": 1 }),
        )?;
        let app = platform.app(id).await?;
        super::super::image_check::auto_deploy_if_needed(platform, &app, &status).await
    }

    /// A due scheduled command of a stopped app waits: it is audited as skipped and does not
    /// run, so its last run stays empty.
    #[tokio::test]
    async fn a_stopped_app_skips_its_scheduled_commands() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        let request = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: "cleanup".into(),
            schedule: "@every 5m".into(),
            command: "true".into(),
            enabled: true,
        };
        let cmd = setup.platform.add_scheduled_command(id, request).await?;
        setup.platform.stop_app(id).await?;
        setup.platform.run_due_commands().await;
        let records = skip_records(&setup.audit, 1).await?;
        assert_eq!(
            records,
            [format!(
                "shop: skipped scheduled command {}: app stopped",
                cmd.id
            )]
        );
        let stored = setup.platform.store.scheduled_command(cmd.id).await?;
        assert!(stored.context("the command is gone")?.last_run_at.is_none());
        assert!(setup.runtime.state().execs.is_empty());
        Ok(())
    }

    /// A running app with a scheduled command that never ends, and a time limit of 300 ms.
    async fn app_with_endless_command(setup: &mut Setup) -> anyhow::Result<(ShortId, ShortId)> {
        let platform = Arc::get_mut(&mut setup.platform).context("the platform is shared")?;
        platform.timing.command_timeout = Duration::from_millis(300);
        let (id, name) = deployed(&setup.platform, None).await?;
        setup.runtime.set(&name, true, &[(80, 40001)]);
        let request = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: "report".into(),
            schedule: "@every 5m".into(),
            command: "sleep 600".into(),
            enabled: true,
        };
        let cmd = setup.platform.add_scheduled_command(id, request).await?;
        setup.runtime.state().exec_hang = Some("sleep 600".into());
        Ok((id, cmd.id))
    }

    /// Waits until the runtime killed a command that ran past its limit.
    async fn killed_commands(runtime: &FakeRuntime) -> anyhow::Result<Vec<String>> {
        for _ in 0..300 {
            let kills = runtime.state().exec_kills.clone();
            if !kills.is_empty() {
                return Ok(kills);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("no command was killed")
    }

    /// The lock of a scheduled command exists so that one copy runs at a time. A command that
    /// runs past its time limit must therefore be killed in the container before its failure is
    /// recorded: a run that only stops waiting leaves the process alive under the next run.
    #[tokio::test]
    async fn a_command_past_its_limit_is_killed_before_it_fails() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let (id, cmd) = app_with_endless_command(&mut setup).await?;
        let result = setup.platform.execute_scheduled_command(id, cmd).await?;
        assert!(!result.success, "{}", result.status);
        assert_eq!(setup.runtime.state().exec_kills, ["sh -c sleep 600"]);

        setup.runtime.state().exec_hang = None;
        let next = setup.platform.execute_scheduled_command(id, cmd).await?;
        assert!(next.success, "{}", next.status);
        Ok(())
    }

    /// The attack on the lock: the caller of **Run now** goes away while the command runs. The
    /// command must stay locked until the runtime ended it, or a second copy starts beside it.
    #[tokio::test]
    async fn a_caller_that_goes_away_keeps_the_command_locked() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let (id, cmd) = app_with_endless_command(&mut setup).await?;
        let run = setup.platform.execute_scheduled_command(id, cmd);
        let gone = tokio::time::timeout(Duration::from_millis(50), run).await;
        assert!(gone.is_err(), "the command ended before the caller left");

        let second = setup.platform.execute_scheduled_command(id, cmd).await;
        let refused = second.err().context("a second copy started")?;
        assert!(refused.to_string().contains("already running"), "{refused}");
        assert_eq!(killed_commands(&setup.runtime).await?, ["sh -c sleep 600"]);
        Ok(())
    }

    /// The HTTP status of the API error that a refused call carries; `None` is the answer 500.
    fn api_status(refused: &anyhow::Error) -> Option<u16> {
        refused.downcast_ref::<Error>().map(Error::status_code)
    }

    /// A run that cannot start is a mistake of the caller, not a failure of the server (RFC 9110
    /// section 15.6.1), so the API must name it: a command that still runs conflicts with its
    /// state (409, section 15.5.10), and an app without a running deployment has no container
    /// to run in (404, as every other call that needs one).
    #[tokio::test]
    async fn a_run_that_cannot_start_names_its_reason() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let (id, cmd) = app_with_endless_command(&mut setup).await?;
        let run = setup.platform.execute_scheduled_command(id, cmd);
        let gone = tokio::time::timeout(Duration::from_millis(50), run).await;
        assert!(gone.is_err(), "the command ended before the caller left");
        let second = setup.platform.execute_scheduled_command(id, cmd).await;
        let busy = second.err().context("a second copy started")?;
        assert_eq!(api_status(&busy), Some(409), "{busy}");

        let idle = setup.platform.add_app(request("idle"), 1).await?;
        let command = r3v3rs3_api::platform::ScheduledCommandRequest {
            name: "report".into(),
            schedule: "@every 5m".into(),
            command: "true".into(),
            enabled: true,
        };
        let cmd = setup
            .platform
            .add_scheduled_command(idle.id, command)
            .await?;
        let run = setup.platform.execute_scheduled_command(idle.id, cmd.id);
        let stopped = run
            .await
            .err()
            .context("a command ran without a container")?;
        assert_eq!(api_status(&stopped), Some(404), "{stopped}");
        Ok(())
    }

    /// The registry can name a newer image only for an app that is deployed from an image. A
    /// check of a database server or of a Compose app is an invalid request of the caller (400,
    /// RFC 9110 section 15.5.1), and the answer names the reason.
    #[tokio::test]
    async fn an_update_check_without_an_image_names_its_reason() -> anyhow::Result<()> {
        let setup = setup().await?;
        let source = AppSource::Compose {
            repository: None,
            branch: "main".parse()?,
            file: None,
            service: "web".parse()?,
            connection: None,
            compose_yaml: None,
        };
        let (compose, _) = deployed(&setup.platform, Some(source)).await?;
        let mut db = setup.platform.add_app(request("db"), 1).await?;
        db.spec.database = Some("postgres".into());
        setup.platform.store.update_app(&db).await?;

        for id in [compose, db.id] {
            let check = crate::platform::image_check::check_app(&setup.platform, id).await;
            let refused = check.err().context("an app without an image was checked")?;
            assert_eq!(api_status(&refused), Some(400), "{refused}");
            let named = matches!(
                refused.downcast_ref::<Error>(),
                Some(Error::ImageUpdateUnsupported { reason }) if !reason.is_empty()
            );
            assert!(named, "{refused}");
        }
        Ok(())
    }

    /// A stopped app whose deploy window is open, with a pending deployment; returns its id.
    async fn stopped_app_with_pending_deployment(setup: &Setup) -> anyhow::Result<ShortId> {
        let (id, _) = deployed(&setup.platform, None).await?;
        let mut app = setup.platform.app(id).await?;
        // A window without a range is always open.
        app.spec.deploy_window = Some("always".into());
        setup.platform.store.update_app(&app).await?;
        setup.platform.store.set_app_stopped(id, true).await?;
        let pending = NewDeployment::new(&app, DeploymentTrigger::Manual, "alice", &app.spec, &[])?
            .pending("window");
        setup.platform.store.insert_deployment(&pending).await?;
        Ok(pending.id)
    }

    /// A pending deployment of a stopped app is not approved when its window opens.
    #[tokio::test]
    async fn a_stopped_app_keeps_its_window_deployment_pending() -> anyhow::Result<()> {
        let setup = setup().await?;
        let pending = stopped_app_with_pending_deployment(&setup).await?;
        setup.platform.check_window_deployments().await;
        let records = skip_records(&setup.audit, 1).await?;
        let expected = format!("shop: skipped window deployment {pending}: app stopped");
        assert_eq!(records, [expected]);
        let entry = setup.platform.store.deployment(pending).await?;
        let status = entry.context("the deployment is gone")?.status;
        assert_eq!(
            status,
            r3v3rs3_api::platform::DeploymentStatus::PendingApproval
        );
        Ok(())
    }

    /// The required behavior: a stop is final until a person starts or deploys the app. The
    /// scheduler reads the app before it takes the lock, so a stop can end in between. The
    /// approval step itself then finds the app stopped: the deployment stays pending, the app
    /// stays stopped and its lock is free.
    #[tokio::test]
    async fn a_window_approval_keeps_an_app_stopped_that_was_stopped_meanwhile()
    -> anyhow::Result<()> {
        let setup = setup().await?;
        let pending = stopped_app_with_pending_deployment(&setup).await?;
        let approved = setup.platform.approve_window_deployment(pending).await?;
        assert!(
            approved.is_none(),
            "the deployment of a stopped app started"
        );

        let entry = setup.platform.store.deployment(pending).await?;
        let entry = entry.context("the deployment is gone")?;
        assert_eq!(
            entry.status,
            r3v3rs3_api::platform::DeploymentStatus::PendingApproval
        );
        let app = setup.platform.app(entry.app).await?;
        assert!(app.stopped, "the approval cleared the stop mark");
        setup.platform.lock_app(&app)?;
        Ok(())
    }

    /// The same for a deployment that an image auto-update starts after its own check of the
    /// stop mark: no deployment is added, the app stays stopped and its lock is free.
    #[tokio::test]
    async fn an_automatic_deployment_keeps_an_app_stopped_that_was_stopped_meanwhile()
    -> anyhow::Result<()> {
        let setup = setup().await?;
        let id = stopped_auto_deploy_app(&setup).await?;
        let before = setup.platform.store.deployments(id, 10).await?.len();
        let trigger = DeploymentTrigger::Auto;
        let started = setup
            .platform
            .deploy_automatic(id, "auto_update", trigger, "image auto-update")
            .await?;
        assert!(started.is_none(), "a deployment of a stopped app started");

        assert_eq!(
            setup.platform.store.deployments(id, 10).await?.len(),
            before
        );
        let app = setup.platform.app(id).await?;
        assert!(app.stopped, "the deployment cleared the stop mark");
        setup.platform.lock_app(&app)?;
        Ok(())
    }

    /// Waits until a background loop holds `platform`, which it does only during a round.
    async fn round_started(platform: &Arc<Platform>) -> anyhow::Result<()> {
        for _ in 0..500 {
            if Arc::strong_count(platform) > 1 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::bail!("the background loop started no round")
    }

    /// Whether every task let go of `platform` within a second after its shutdown. That is less
    /// than the limit of any call that a round waits for, so only the shutdown can end it.
    async fn released_by_shutdown(platform: Arc<Platform>) -> bool {
        platform.shutdown_token().cancel();
        let weak = Arc::downgrade(&platform);
        drop(platform);
        for _ in 0..100 {
            if weak.strong_count() == 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// The settings page closes one platform and opens the next one. A metrics round that waits
    /// for a container must end with its platform, or two platforms work on the same apps.
    #[tokio::test]
    async fn a_shutdown_ends_a_metrics_round_that_waits_for_docker() -> anyhow::Result<()> {
        let Setup {
            platform,
            runtime,
            _dir,
            ..
        } = setup().await?;
        let (_, name) = deployed(&platform, None).await?;
        runtime.set(&name, true, &[(80, 40001)]);
        runtime.state().inspect_delay = Some(Duration::from_secs(600));
        super::super::metrics::spawn_collector(&platform);
        round_started(&platform).await?;
        assert!(released_by_shutdown(platform).await, "the round still runs");
        Ok(())
    }

    /// The same for a round that sends the proxies while the server takes no command.
    #[tokio::test]
    async fn a_shutdown_ends_a_proxy_round_that_waits_for_the_server() -> anyhow::Result<()> {
        let (command, _commands) = mpsc::channel(1);
        let name = "taken.example.com".to_string();
        command.try_send(crate::command::ServerCommand::SrvUpdated { name })?;
        let (platform, _, _dir) = platform_with(&PlatformConfig::default(), command).await?;
        let platform = Arc::new(platform);
        tokio::spawn(super::super::publish::refresh(Arc::downgrade(&platform)));
        round_started(&platform).await?;
        assert!(released_by_shutdown(platform).await, "the round still runs");
        Ok(())
    }

    /// The same for an automatic prune that waits for the Docker Engine.
    #[tokio::test]
    async fn a_shutdown_ends_an_automatic_prune_that_waits_for_docker() -> anyhow::Result<()> {
        let Setup {
            platform,
            runtime,
            _dir,
            ..
        } = setup().await?;
        let policy = r3v3rs3_api::platform::PrunePolicy {
            enabled: true,
            ..Default::default()
        };
        platform.update_prune_policy(policy).await?;
        runtime.state().prune_delay = Some(Duration::from_secs(600));
        super::super::prune::spawn_prune_scheduler(&platform);
        round_started(&platform).await?;
        assert!(released_by_shutdown(platform).await, "the prune still runs");
        Ok(())
    }

    /// The same for an image check whose registry takes the connection and never answers.
    #[tokio::test]
    async fn a_shutdown_ends_an_image_check_that_waits_for_the_registry() -> anyhow::Result<()> {
        let registry = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let image = format!("{}/shop:1", registry.local_addr()?).parse()?;
        let Setup { platform, _dir, .. } = setup().await?;
        deployed(&platform, Some(AppSource::Image { image })).await?;
        super::super::image_check::spawn_checker(&platform);
        // The registry got the connection, so the check waits for its answer.
        let _connection = tokio::time::timeout(Duration::from_secs(5), registry.accept()).await??;
        assert!(released_by_shutdown(platform).await, "the check still runs");
        Ok(())
    }

    fn refused_by_shutdown<T>(started: anyhow::Result<T>) -> bool {
        let Err(err) = started else { return false };
        matches!(err.downcast_ref::<Error>(), Some(Error::PlatformDisabled))
    }

    /// The app has `count` deployments, no container was created and its lock is free.
    async fn assert_nothing_started(
        setup: &Setup,
        id: ShortId,
        count: usize,
    ) -> anyhow::Result<()> {
        let deployments = setup.platform.store.deployments(id, 10).await?;
        assert_eq!(deployments.len(), count, "a deployment was added");
        assert!(setup.runtime.state().specs.is_empty());
        let app = setup.platform.app(id).await?;
        setup.platform.lock_app(&app)?;
        Ok(())
    }

    /// A shutdown waits for the running jobs and then stops. A deployment that starts after it
    /// began would be cut in the middle, so it is refused before anything of it is stored.
    #[tokio::test]
    async fn no_manual_deployment_starts_after_the_shutdown_began() -> anyhow::Result<()> {
        let setup = setup().await?;
        let (id, _) = deployed(&setup.platform, None).await?;
        setup.platform.shutdown_token().cancel();
        let trigger = DeploymentTrigger::Manual;
        let started = setup.platform.deploy(id, "alice", trigger).await;
        assert!(refused_by_shutdown(started), "the deployment started");
        assert_nothing_started(&setup, id, 1).await
    }

    /// The same for a deployment that waits for its window: it keeps waiting, and the next
    /// platform starts it.
    #[tokio::test]
    async fn no_window_deployment_starts_after_the_shutdown_began() -> anyhow::Result<()> {
        let setup = setup().await?;
        let pending = stopped_app_with_pending_deployment(&setup).await?;
        let waiting = setup.platform.deployment(pending).await?;
        setup
            .platform
            .store
            .set_app_stopped(waiting.app, false)
            .await?;
        setup.platform.shutdown_token().cancel();
        let started = setup.platform.approve_window_deployment(pending).await;
        assert!(refused_by_shutdown(started), "the deployment started");
        let kept = setup.platform.deployment(pending).await?;
        assert_eq!(kept.status, waiting.status);
        assert_nothing_started(&setup, waiting.app, 2).await
    }

    /// An automatic update that the shutdown refused must leave the old image: the settings of
    /// the app would otherwise name an image that no deployment ever ran.
    #[tokio::test]
    async fn an_image_auto_update_that_cannot_deploy_keeps_the_old_image() -> anyhow::Result<()> {
        let setup = setup().await?;
        let checked = checked_auto_deploy_app(&setup).await?;
        setup.platform.shutdown_token().cancel();
        let update = find_newer_tag(&setup.platform, &checked).await;
        assert!(refused_by_shutdown(update), "the update was deployed");

        let stored = setup.platform.app(checked.id).await?;
        assert_eq!(stored.spec.source, checked.spec.source);
        assert_nothing_started(&setup, checked.id, 1).await
    }

    /// A due command that starts after the shutdown began would run without anyone to record
    /// its result. It does not start, and stays due for the next platform.
    #[tokio::test]
    async fn no_due_command_starts_after_the_shutdown_began() -> anyhow::Result<()> {
        let mut setup = setup().await?;
        let (_, cmd) = app_with_endless_command(&mut setup).await?;
        setup.platform.shutdown_token().cancel();
        setup.platform.run_due_commands().await;
        // A started command is its own task, which reaches the runtime in a moment.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(setup.runtime.state().execs.is_empty(), "the command ran");
        let stored = setup.platform.store.scheduled_command(cmd).await?;
        assert!(stored.context("the command is gone")?.last_run_at.is_none());
        Ok(())
    }
}
