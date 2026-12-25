//! The containers of an app: start, health check and removal.

use super::*;

impl Platform {
    /// Starts the new container on the targets in turn and waits for its health checks.
    pub(super) async fn start_container(
        &self,
        job: &Job,
        changes: &mut Changes,
    ) -> anyhow::Result<()> {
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

    pub(super) async fn remove_new_container(&self, job: &Job, targets: &[ShortId]) {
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

    pub(super) async fn restart_stopped(&self, stopped: &[(ShortId, Vec<ContainerName>)]) {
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

    pub(super) async fn build_container_spec(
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
        let archive = super::super::wal::archives(job.spec.database.as_deref(), job.app_target);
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
            volumes: super::super::wal::container_volumes(job.app, &job.spec, archive)?,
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

    /// Waits until the container passes its health check. A stopped container fails at once.
    pub(super) async fn wait_healthy(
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
    pub(super) async fn remove_replaced(&self, job: &Job) -> anyhow::Result<()> {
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
    pub(super) async fn leave_targets(&self, job: &Job, left: &[ShortId]) {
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
    pub(in crate::platform) async fn remove_containers(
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
    pub(in crate::platform) async fn remove_app_resources(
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

/// The last lines of the container log, for a failure message.
pub(super) async fn log_tail(runtime: &dyn ContainerRuntime, name: &ContainerName) -> String {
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
pub(super) fn app_label(app: ShortId) -> anyhow::Result<AppName> {
    Ok(app.to_string().parse()?)
}

/// The network of every app and database container of the platform, like the shared network
/// of other deployment platforms. Each container answers on it to its host name, so an app
/// reaches a database, and an administration app such as phpMyAdmin reaches a server, by name.
pub(crate) const SHARED_NETWORK: &str = "r3v3rs3-shared";

/// Creates the shared network on the target when it is missing.
pub(super) async fn ensure_shared_network(
    runtime: &dyn ContainerRuntime,
) -> anyhow::Result<NetworkName> {
    let network: NetworkName = SHARED_NETWORK.parse()?;
    runtime
        .ensure_network(&network, &SHARED_NETWORK.parse()?)
        .await?;
    Ok(network)
}

/// The `VOLUME` paths of an image that no mount of the app covers, in the image's order. Docker
/// treats `/data/` and `/data` as one path, but a mount on a parent path does not cover a
/// `VOLUME` on a child path: Docker still gives the child an anonymous volume.
pub(super) fn unmounted_volumes(declared: &[String], mounts: &[VolumeMount]) -> Vec<String> {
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

/// Checks a published port once. With a path, the app must answer the HTTP request with 2xx or
/// 3xx. Without a path, the connection must stay open: the Docker userland proxy accepts a
/// connection before the app listens, and then closes it at once.
pub(super) async fn probe(port: u16, path: Option<&str>, timing: &Timing) -> bool {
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
pub(super) async fn ensure_database_running(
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
