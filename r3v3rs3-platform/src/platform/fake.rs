//! A container runtime, a source fetcher and a Compose runner in memory for the unit tests of the
//! platform.

use crate::build::compose::{ComposeModel, ComposePort, ComposeProject, ComposeRun, ComposeRunner};
use crate::build::{GitCredential, Revision, SourceFetcher};
use crate::runtime::ContainerRuntime;
use anyhow::{Context as _, bail};
use r3v3rs3_api::container::{
    APP_LABEL, AppName, COMPOSE_PROJECT_LABEL, ContainerInfo, ContainerName, ContainerSpec,
    ContainerStats, ContainerSummary, ImageInfo, ImageRef, NetworkName, ProjectName,
    ResourceLimits,
};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::git::{RelPath, RepoUrl};
use r3v3rs3_api::platform::BuildKitConfig;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// The image digest of every pulled image.
pub const DIGEST: &str = "sha256:0123456789abcdef";

#[derive(Default)]
pub struct FakeState {
    pub containers: BTreeMap<String, ContainerInfo>,
    pub images: BTreeMap<String, ImageInfo>,
    /// The `VOLUME` paths of every pulled or built image.
    pub image_volumes: Vec<String>,
    pub networks: BTreeSet<String>,
    /// Every call fails.
    pub broken: bool,
    /// The stats of every container.
    pub stats: ContainerStats,
    /// Every stats read fails with this error.
    pub stats_error: Option<String>,
    /// Every read of the log files of a container fails with this error.
    pub log_info_error: Option<String>,
    /// A pull of an image whose reference contains this text fails.
    pub missing_image: Option<String>,
    /// A started container exits at once with code 1.
    pub crash: bool,
    /// Every start of a container fails with this error.
    pub start_error: Option<String>,
    /// When true, hook containers fail or exit with code 1.
    pub hook_fail: bool,
    /// When true, hook containers keep running after their start.
    pub hook_hang: bool,
    /// When true, a build never ends.
    pub build_hang: bool,
    /// The port of 127.0.0.1 that a started container publishes.
    pub host_port: u16,
    /// Every build fails with this error.
    pub build_error: Option<String>,
    /// The builds in their order.
    pub builds: Vec<Build>,
    /// The Compose projects whose images were pruned, and whether every unused image went.
    pub pruned: Vec<(String, bool)>,
    /// The spec of every created container.
    pub specs: Vec<ContainerSpec>,
    /// The last limits that each running container took, keyed by its name.
    pub limits: BTreeMap<String, ResourceLimits>,
    /// The container, the command and the environment of every captured command.
    pub execs: Vec<(String, Vec<String>, Vec<String>)>,
    /// A captured command that contains the first text fails with the second one.
    pub exec_error: Option<(String, String)>,
    /// A captured command that contains the first text prints the second one.
    pub exec_answer: Option<(String, String)>,
    /// A captured command that contains this text waits until the field changes.
    pub exec_hang: Option<String>,
    /// The captured commands that ran past their limit or into a shutdown and were killed.
    pub exec_kills: Vec<String>,
    /// The paths that were removed inside the containers.
    pub removed_paths: Vec<String>,
    /// The files inside the containers, keyed by the container and the path.
    pub files: BTreeMap<(String, String), Vec<u8>>,
    /// A log read waits this long before it answers.
    pub log_delay: Option<std::time::Duration>,
    /// The size of the log files of each container, keyed by its name.
    pub log_sizes: BTreeMap<String, u64>,
    /// The prunes of the host in their order: `true` for a full prune, `false` for the prune of
    /// an agent host.
    pub host_prunes: Vec<bool>,
    /// The containers that each prune had to keep, in the order of `host_prunes`.
    pub prune_keeps: Vec<crate::runtime::PruneKeep>,
    /// The used share of the disk of the host, in percent.
    pub disk_used_percent: u8,
    /// How many times the containers of a Compose project were listed.
    pub project_lists: usize,
    /// An inspection of a container waits this long before it answers.
    pub inspect_delay: Option<std::time::Duration>,
    /// A full prune of the host waits this long before it starts.
    pub prune_delay: Option<std::time::Duration>,
    /// How many times a directory of a container was read. Every read fails.
    pub dir_reads: usize,
}

impl FakeState {
    /// What the captured command `text` prints.
    fn exec_result(&self, text: &str) -> anyhow::Result<Vec<u8>> {
        match (&self.exec_error, &self.exec_answer) {
            (Some((part, error)), _) if text.contains(part) => bail!("{error}"),
            (_, Some((part, answer))) if text.contains(part) => Ok(answer.clone().into_bytes()),
            _ => Ok(b"hook output".to_vec()),
        }
    }
}

/// One build of the fake runtime.
pub struct Build {
    pub tag: String,
    pub dockerfile: String,
    pub context: Vec<u8>,
    /// The BuildKit settings that the build received.
    pub buildkit: Option<BuildKitConfig>,
}

#[derive(Default)]
pub struct FakeRuntime(Mutex<FakeState>);

/// The commit of every fake checkout.
pub const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

#[derive(Default)]
pub struct FetchState {
    /// Every fetch fails with this error.
    pub error: Option<String>,
    /// The repository, the branch and the token of every fetch.
    pub fetched: Vec<(String, String, Option<String>)>,
    /// The `compose.yaml` of the checkout. Without it the file has no services.
    pub compose_file: Option<String>,
    /// Additional files to write into the checkout (e.g. `.env`).
    pub env_files: Vec<(String, String)>,
    /// Symbolic links of the checkout, as the path in the checkout and the target.
    pub links: Vec<(String, PathBuf)>,
}

/// A source fetcher that writes a checkout with `.git` and `app/Dockerfile`.
#[derive(Default)]
pub struct FakeFetcher(Mutex<FetchState>);

impl FakeFetcher {
    pub fn state(&self) -> MutexGuard<'_, FetchState> {
        match self.0.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[async_trait::async_trait]
impl SourceFetcher for FakeFetcher {
    async fn fetch(
        &self,
        repository: &RepoUrl,
        revision: Revision<'_>,
        credential: Option<&GitCredential>,
        dest: &Path,
    ) -> anyhow::Result<String> {
        let (compose, env_files, links) = {
            let mut state = self.state();
            if let Some(error) = &state.error {
                bail!("git failed: {error}");
            }
            let fetch = (
                repository.to_string(),
                revision.as_str().to_string(),
                credential.map(|c| format!("{}:{}", c.user, c.password)),
            );
            state.fetched.push(fetch);
            (
                state.compose_file.clone(),
                state.env_files.clone(),
                state.links.clone(),
            )
        };
        write_checkout_files(dest, compose.as_deref(), &env_files)?;
        for (rel, target) in links {
            std::os::unix::fs::symlink(target, dest.join(rel))?;
        }
        Ok(match revision {
            Revision::Branch(_) => COMMIT.into(),
            Revision::Commit(commit) => commit.to_string(),
        })
    }
}

fn write_checkout_files(
    dest: &Path,
    compose: Option<&str>,
    env_files: &[(String, String)],
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest.join(".git"))?;
    std::fs::create_dir_all(dest.join("app"))?;
    std::fs::write(dest.join(".git/config"), "[core]\n")?;
    std::fs::write(dest.join("app/Dockerfile"), "FROM scratch\n")?;
    let compose = compose.unwrap_or("services: {}\n");
    std::fs::write(dest.join("compose.yaml"), compose)?;
    for (rel, content) in env_files {
        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(target, content)?;
    }
    Ok(())
}

#[derive(Default)]
pub struct ComposeState {
    /// Ports that the resolved model has besides the ports of the override file, as
    /// `(service, port)`.
    pub extra_ports: Vec<(String, ComposePort)>,
    /// Every `up` fails with this error.
    pub up_error: Option<String>,
    /// The next `up` waits this long between the removal of the old containers and the start of
    /// the new one.
    pub up_delay: Option<Duration>,
    /// Every `run` fails with this error.
    pub run_error: Option<String>,
    /// The next `run` takes this long.
    pub run_delay: Option<Duration>,
    /// The one-off commands in their order, as `<service> <container> <command>`.
    pub runs: Vec<String>,
    /// The commands in their order, as `<command> <project>`.
    pub calls: Vec<String>,
    /// The variables of the last command.
    pub env: Vec<(String, String)>,
}

/// A Compose runner that reads the override file of the platform and starts the traffic service
/// as a container of the fake runtime.
pub struct FakeCompose {
    state: Mutex<ComposeState>,
    runtime: Arc<FakeRuntime>,
}

impl FakeCompose {
    pub fn new(runtime: Arc<FakeRuntime>) -> Self {
        Self {
            state: Mutex::new(ComposeState::default()),
            runtime,
        }
    }

    pub fn state(&self) -> MutexGuard<'_, ComposeState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn record(&self, command: &str, project: &ComposeProject<'_>) {
        let mut state = self.state();
        state.calls.push(format!("{command} {}", project.name));
        state.env = project
            .env
            .iter()
            .map(|var| (var.key.as_str().to_string(), var.value.clone()))
            .collect();
    }
}

/// The traffic service of the override file: its name and its settings.
fn override_service(project: &ComposeProject<'_>) -> anyhow::Result<(String, Value)> {
    let path = project.files.last().context("no override file")?;
    // The tag is YAML, and the rest of the file is JSON.
    let text = std::fs::read_to_string(path)?.replacen("!override ", "", 1);
    let document: Value = serde_json::from_str(&text)?;
    let services = document["services"].as_object().context("no services")?;
    let (name, service) = services.iter().next().context("no service")?;
    Ok((name.clone(), service.clone()))
}

/// The container port of a `127.0.0.1::<port>` entry.
fn override_port(service: &Value) -> anyhow::Result<u16> {
    let entry = service["ports"][0].as_str().context("no port")?;
    Ok(entry.trim_start_matches("127.0.0.1::").parse()?)
}

#[async_trait::async_trait]
impl ComposeRunner for FakeCompose {
    async fn config(&self, project: &ComposeProject<'_>) -> anyhow::Result<ComposeModel> {
        self.record("config", project);
        if !project.files[0].is_file() {
            bail!("no such Compose file");
        }
        let (name, service) = override_service(project)?;
        let own = ComposePort {
            target: override_port(&service)?,
            published: None,
            host_ip: Some("127.0.0.1".into()),
        };
        let mut model = ComposeModel::default();
        model.services.entry(name).or_default().ports.push(own);
        for (name, port) in &self.state().extra_ports {
            model
                .services
                .entry(name.clone())
                .or_default()
                .ports
                .push(port.clone());
        }
        Ok(model)
    }

    /// Recreates the traffic service: the container of the earlier deployment goes, and the
    /// container of the override file starts.
    async fn up(&self, project: &ComposeProject<'_>) -> anyhow::Result<()> {
        self.record("up", project);
        if let Some(error) = &self.state().up_error {
            bail!("docker failed with exit status: 1: {error}");
        }
        let (_, service) = override_service(project)?;
        let name: ContainerName = service["container_name"]
            .as_str()
            .context("name")?
            .parse()?;
        let mut labels: BTreeMap<String, String> =
            serde_json::from_value(service["labels"].clone())?;
        labels.insert(COMPOSE_PROJECT_LABEL.into(), project.name.to_string());
        remove_project(&mut *self.runtime.check()?, project.name);
        let delay = self.state().up_delay.take();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.runtime.check()?;
        let published = [(override_port(&service)?, state.host_port)];
        let mut info = container(&name, labels, !state.crash, &published);
        info.exit_code = i64::from(state.crash);
        state.containers.insert(name.to_string(), info);
        Ok(())
    }

    /// Records the command. It starts no container, like a one-off container that is gone.
    async fn run(
        &self,
        project: &ComposeProject<'_>,
        one_off: &ComposeRun<'_>,
    ) -> anyhow::Result<()> {
        self.record("run", project);
        let (delay, error) = {
            let mut state = self.state();
            let (service, container) = (one_off.service, one_off.container);
            state
                .runs
                .push(format!("{service} {container} {}", one_off.command));
            (state.run_delay.take(), state.run_error.clone())
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(error) = error {
            bail!("docker failed with exit status: 1: {error}");
        }
        Ok(())
    }

    async fn down(&self, name: &ProjectName) -> anyhow::Result<()> {
        self.state().calls.push(format!("down {name}"));
        let mut state = self.runtime.check()?;
        remove_project(&mut state, name);
        Ok(())
    }

    async fn stop(&self, name: &ProjectName) -> anyhow::Result<()> {
        self.state().calls.push(format!("stop {name}"));
        let mut state = self.runtime.check()?;
        set_project_running(&mut state, name, false);
        Ok(())
    }

    async fn start(&self, name: &ProjectName) -> anyhow::Result<()> {
        self.state().calls.push(format!("start {name}"));
        let mut state = self.runtime.check()?;
        set_project_running(&mut state, name, true);
        Ok(())
    }
}

fn set_project_running(state: &mut FakeState, project: &ProjectName, running: bool) {
    state
        .containers
        .values_mut()
        .filter(|info| {
            info.labels.get(COMPOSE_PROJECT_LABEL).map(String::as_str) == Some(project.as_str())
        })
        .for_each(|info| info.running = running);
}

fn remove_project(state: &mut FakeState, project: &ProjectName) {
    state.containers.retain(|_, info| {
        info.labels.get(COMPOSE_PROJECT_LABEL).map(String::as_str) != Some(project.as_str())
    });
}

impl FakeRuntime {
    pub fn state(&self) -> MutexGuard<'_, FakeState> {
        match self.0.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Adds a container in the state that a deployment leaves.
    pub fn set(&self, name: &ContainerName, running: bool, published: &[(u16, u16)]) {
        let info = container(name, BTreeMap::new(), running, published);
        self.state().containers.insert(name.to_string(), info);
    }

    /// The names of the containers.
    pub fn names(&self) -> Vec<String> {
        self.state().containers.keys().cloned().collect()
    }

    fn check(&self) -> anyhow::Result<MutexGuard<'_, FakeState>> {
        let state = self.state();
        if state.broken {
            bail!("the Docker Engine does not answer");
        }
        Ok(state)
    }
}

fn container(
    name: &ContainerName,
    labels: BTreeMap<String, String>,
    running: bool,
    published: &[(u16, u16)],
) -> ContainerInfo {
    ContainerInfo {
        id: format!("id-{name}"),
        name: name.to_string(),
        image_id: DIGEST.into(),
        running,
        exit_code: 0,
        oom_killed: false,
        health: None,
        addresses: BTreeMap::new(),
        labels,
        published: published.iter().copied().collect(),
        host_network: false,
    }
}

#[async_trait::async_trait]
impl ContainerRuntime for FakeRuntime {
    async fn version(&self) -> anyhow::Result<String> {
        let _state = self.check()?;
        Ok("fake".into())
    }

    /// The fake runtime has no container to open a shell in.
    async fn exec(
        &self,
        _name: &ContainerName,
        _cols: u16,
        _rows: u16,
        _cmd: &[&str],
    ) -> anyhow::Result<crate::runtime::docker::ExecHandle> {
        Err(r3v3rs3_api::error::Error::TerminalUnsupported.into())
    }

    async fn pull_image(&self, image: &ImageRef) -> anyhow::Result<()> {
        let mut state = self.check()?;
        if let Some(missing) = &state.missing_image
            && image.as_str().contains(missing.as_str())
        {
            bail!("manifest unknown: {image}");
        }
        let digest = format!("{}@{DIGEST}", image.repository());
        let info = ImageInfo {
            id: DIGEST.into(),
            repo_digests: vec![digest.clone()],
            volumes: state.image_volumes.clone(),
        };
        state.images.insert(image.to_string(), info.clone());
        state.images.insert(digest, info);
        Ok(())
    }

    async fn inspect_image(&self, image: &ImageRef) -> anyhow::Result<Option<ImageInfo>> {
        Ok(self.check()?.images.get(image.as_str()).cloned())
    }

    async fn build_image(
        &self,
        context: Vec<u8>,
        dockerfile: &RelPath,
        tag: &ImageRef,
        buildkit: Option<&BuildKitConfig>,
    ) -> anyhow::Result<String> {
        let hang = self.check()?.build_hang;
        if hang {
            std::future::pending::<()>().await;
        }
        let mut state = self.check()?;
        if let Some(error) = &state.build_error {
            bail!("failed to build {tag}: {error}");
        }
        state.builds.push(Build {
            tag: tag.to_string(),
            dockerfile: dockerfile.to_string(),
            context,
            buildkit: buildkit.cloned(),
        });
        let id = format!("sha256:{:064x}", state.builds.len());
        let info = ImageInfo {
            id: id.clone(),
            repo_digests: Vec::new(),
            volumes: state.image_volumes.clone(),
        };
        state.images.insert(tag.to_string(), info.clone());
        state.images.insert(id.clone(), info);
        Ok(id)
    }

    /// Removes the reference, and like Docker also the image when no other tag names it.
    async fn remove_image(&self, image: &ImageRef) -> anyhow::Result<()> {
        let mut state = self.check()?;
        let Some(info) = state.images.remove(image.as_str()) else {
            return Ok(());
        };
        let tagged = state
            .images
            .iter()
            .any(|(name, other)| *name != info.id && other.id == info.id);
        if !tagged {
            state.images.remove(&info.id);
        }
        Ok(())
    }

    async fn prune_project_images(&self, project: &ProjectName, all: bool) -> anyhow::Result<()> {
        self.check()?.pruned.push((project.to_string(), all));
        Ok(())
    }

    async fn ensure_network(&self, network: &NetworkName, _: &AppName) -> anyhow::Result<()> {
        self.check()?.networks.insert(network.to_string());
        Ok(())
    }

    async fn remove_network(&self, network: &NetworkName) -> anyhow::Result<()> {
        self.check()?.networks.remove(network.as_str());
        Ok(())
    }

    async fn create_container(&self, spec: &ContainerSpec) -> anyhow::Result<String> {
        spec.validate()?;
        let mut state = self.check()?;
        if !state.images.contains_key(spec.image.as_str()) {
            bail!("no such image: {}", spec.image);
        }
        state.specs.push(spec.clone());
        let published = spec
            .publish
            .map(|port| vec![(port, state.host_port)])
            .unwrap_or_default();
        let info = container(&spec.name, spec.labels.clone(), false, &published);
        let id = info.id.clone();
        state.containers.insert(spec.name.to_string(), info);
        Ok(id)
    }

    async fn start_container(&self, name: &ContainerName) -> anyhow::Result<()> {
        let mut state = self.check()?;
        if let Some(error) = &state.start_error {
            bail!("failed to start {name}: {error}");
        }
        let crash = state.crash;
        let hook_fail = state.hook_fail;
        let hook_hang = state.hook_hang;
        let Some(info) = state.containers.get_mut(name.as_str()) else {
            bail!("no container is named {name}");
        };
        if name.as_str().contains("-hook-") {
            info.running = hook_hang;
            info.exit_code = if hook_fail { 1 } else { 0 };
        } else {
            info.running = !crash;
            info.exit_code = i64::from(crash);
        }
        Ok(())
    }

    async fn stop_container(&self, name: &ContainerName, _: Duration) -> anyhow::Result<()> {
        let mut state = self.check()?;
        if let Some(info) = state.containers.get_mut(name.as_str()) {
            info.running = false;
        }
        Ok(())
    }

    async fn remove_container(&self, name: &ContainerName) -> anyhow::Result<()> {
        self.check()?.containers.remove(name.as_str());
        Ok(())
    }

    async fn inspect_container(
        &self,
        name: &ContainerName,
    ) -> anyhow::Result<Option<ContainerInfo>> {
        let delay = self.check()?.inspect_delay;
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self.check()?.containers.get(name.as_str()).cloned())
    }

    async fn update_container_limits(
        &self,
        name: &ContainerName,
        limits: &ResourceLimits,
    ) -> anyhow::Result<bool> {
        let mut state = self.check()?;
        if !state.containers.contains_key(name.as_str()) {
            return Ok(false);
        }
        state.limits.insert(name.to_string(), *limits);
        Ok(true)
    }

    async fn list_containers(&self, app: &AppName) -> anyhow::Result<Vec<ContainerSummary>> {
        let state = self.check()?;
        let summaries = state
            .containers
            .values()
            .filter(|info| info.labels.get(APP_LABEL).map(String::as_str) == Some(app.as_str()))
            .map(|info| ContainerSummary {
                id: info.id.clone(),
                name: info.name.clone(),
                state: if info.running { "running" } else { "exited" }.into(),
                labels: info.labels.clone(),
            })
            .collect();
        Ok(summaries)
    }

    async fn list_project_containers(
        &self,
        project: &ProjectName,
    ) -> anyhow::Result<Vec<ContainerSummary>> {
        let mut state = self.check()?;
        state.project_lists += 1;
        let summaries = state
            .containers
            .values()
            .filter(|info| {
                info.labels.get(COMPOSE_PROJECT_LABEL).map(String::as_str) == Some(project.as_str())
            })
            .map(|info| ContainerSummary {
                id: info.id.clone(),
                name: info.name.clone(),
                state: if info.running { "running" } else { "exited" }.into(),
                labels: info.labels.clone(),
            })
            .collect();
        Ok(summaries)
    }

    async fn stats(&self, _name: &ContainerName) -> anyhow::Result<ContainerStats> {
        let state = self.check()?;
        match &state.stats_error {
            Some(error) => bail!("{error}"),
            None => Ok(state.stats),
        }
    }

    async fn container_log_info(
        &self,
        name: &ContainerName,
    ) -> anyhow::Result<Option<r3v3rs3_api::container::ContainerLogInfo>> {
        let state = self.check()?;
        if let Some(error) = &state.log_info_error {
            bail!("{error}");
        }
        let Some(container) = state.containers.get(name.as_str()) else {
            return Ok(None);
        };
        Ok(Some(r3v3rs3_api::container::ContainerLogInfo {
            container_id: container.id.clone(),
            container_name: name.to_string(),
            log_path: None,
            size_bytes: state.log_sizes.get(name.as_str()).copied().unwrap_or(0),
            rotated_files_count: 0,
        }))
    }

    async fn vacuum_container_logs(
        &self,
        name: &ContainerName,
    ) -> anyhow::Result<r3v3rs3_api::container::LogVacuumResult> {
        let mut state = self.check()?;
        let freed_bytes = state.log_sizes.insert(name.to_string(), 0).unwrap_or(0);
        Ok(r3v3rs3_api::container::LogVacuumResult {
            app_id: None,
            truncated_files: 1,
            freed_bytes,
        })
    }

    async fn run_prune(
        &self,
        _: &r3v3rs3_api::platform::PrunePolicy,
        keep: &crate::runtime::PruneKeep,
    ) -> anyhow::Result<r3v3rs3_api::platform::PruneResult> {
        let delay = self.check()?.prune_delay;
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.check()?;
        state.host_prunes.push(true);
        state.prune_keeps.push(keep.clone());
        Ok(r3v3rs3_api::platform::PruneResult {
            space_reclaimed_bytes: 100,
            ..Default::default()
        })
    }

    async fn prune_platform(
        &self,
        _: &r3v3rs3_api::platform::PrunePolicy,
        keep: &crate::runtime::PruneKeep,
    ) -> anyhow::Result<r3v3rs3_api::platform::PruneResult> {
        let mut state = self.check()?;
        state.host_prunes.push(false);
        state.prune_keeps.push(keep.clone());
        Ok(r3v3rs3_api::platform::PruneResult {
            space_reclaimed_bytes: 10,
            ..Default::default()
        })
    }

    async fn disk_space(&self) -> anyhow::Result<Option<r3v3rs3_api::dashboard::DiskSpace>> {
        let used_percent = self.check()?.disk_used_percent;
        Ok(Some(r3v3rs3_api::dashboard::DiskSpace {
            total_bytes: 100,
            available_bytes: 100 - u64::from(used_percent),
            used_bytes: u64::from(used_percent),
            used_percent,
        }))
    }

    async fn logs(&self, name: &ContainerName, _: u32) -> anyhow::Result<String> {
        let delay = self.check()?.log_delay;
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(format!("the log of {name}\n"))
    }

    async fn list_dir(
        &self,
        name: &ContainerName,
        path: &str,
    ) -> anyhow::Result<Vec<r3v3rs3_api::platform::FileEntry>> {
        self.check()?.dir_reads += 1;
        bail!("the directory {path} of {name} cannot be read")
    }

    async fn exec_capture(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
    ) -> anyhow::Result<Vec<u8>> {
        let text = command.join(" ");
        {
            let mut state = self.check()?;
            if !state.containers.contains_key(name.as_str()) {
                bail!("no container is named {name}");
            }
            if state.hook_fail {
                bail!("post-deploy hook failed with non-zero exit code");
            }
            state.execs.push((name.to_string(), command, env));
        }
        while matches!(&self.check()?.exec_hang, Some(part) if text.contains(part)) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        self.check()?.exec_result(&text)
    }

    async fn exec_capture_within(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
        limit: std::time::Duration,
    ) -> anyhow::Result<Vec<u8>> {
        let text = command.join(" ");
        let run = self.exec_capture(name, command, env);
        match tokio::time::timeout(limit, run).await {
            Ok(result) => result,
            Err(_) => {
                self.check()?.exec_kills.push(text);
                bail!("the command still ran after {limit:?} and was killed")
            }
        }
    }

    async fn exec_capture_until(
        &self,
        name: &ContainerName,
        command: Vec<String>,
        env: Vec<String>,
        stop: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Vec<u8>> {
        if stop.is_cancelled() {
            return Err(Error::PlatformDisabled.into());
        }
        let text = command.join(" ");
        let run = self.exec_capture(name, command, env);
        match stop.run_until_cancelled(run).await {
            Some(result) => result,
            None => {
                self.check()?.exec_kills.push(text);
                Err(Error::PlatformDisabled.into())
            }
        }
    }

    async fn upload_file(
        &self,
        name: &ContainerName,
        path: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        let mut state = self.check()?;
        if !state.containers.contains_key(name.as_str()) {
            bail!("no container is named {name}");
        }
        state
            .files
            .insert((name.to_string(), path.to_string()), bytes);
        Ok(())
    }

    async fn remove_path(&self, name: &ContainerName, path: &str) -> anyhow::Result<()> {
        let mut state = self.check()?;
        state.files.remove(&(name.to_string(), path.to_string()));
        state.removed_paths.push(path.to_string());
        Ok(())
    }
}
