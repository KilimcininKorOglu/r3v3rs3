//! The deployment of a Compose app: check out the source, add a file that publishes the traffic
//! service on 127.0.0.1, and start the services with `docker compose up`. Compose recreates the
//! changed services, so a Compose app deploys by recreate, not blue-green.

use super::build::remove_dir;
use super::deploy::{DEPLOYMENT_LABEL, SHARED_NETWORK, until_cancelled};
use super::{Backend, Platform};
use crate::agent::executor::RESOURCE_PREFIX;
use crate::build::compose::{ComposeModel, ComposePort, ComposeProject, ComposeRun, ComposeRunner};
use crate::build::{Revision, read_text};
use crate::config::file::write_atomic;
use crate::runtime::ContainerRuntime;
use anyhow::bail;
use r3v3rs3_api::container::{APP_LABEL, ContainerName, EnvVar, ProjectName, ServiceName};
use r3v3rs3_api::git::{CommitSha, GitRef, RelPath, RepoUrl};
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppSource, DeploymentStatus};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::error;

/// The directory of the Compose checkouts in the config directory. The checkout of the running
/// deployment stays, because the services can mount its files.
pub const COMPOSE_DIR: &str = "compose";

/// The file next to the checkout that publishes the traffic service.
pub const OVERRIDE_FILE: &str = "r3v3rs3.override.yaml";

/// The files that `docker compose` looks for, in its order.
const DEFAULT_FILES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// The version of the repository that a deployment checks out.
#[derive(Debug, Clone)]
pub(super) enum SourceRevision {
    Branch(GitRef),
    /// The commit of an earlier deployment, which a rollback repeats.
    Commit(CommitSha),
}

impl SourceRevision {
    fn as_revision(&self) -> Revision<'_> {
        match self {
            Self::Branch(branch) => Revision::Branch(branch),
            Self::Commit(commit) => Revision::Commit(commit),
        }
    }
}

/// The Compose source of one deployment.
#[derive(Debug, Clone)]
pub(super) struct ComposeBuild {
    pub repository: Option<RepoUrl>,
    pub revision: SourceRevision,
    pub file: Option<RelPath>,
    pub service: ServiceName,
    /// The Git provider connection that clones the repository.
    pub connection: Option<ShortId>,
    pub compose_yaml: Option<String>,
}

/// One deployment of a Compose app.
pub(super) struct ComposeJob<'a> {
    /// The runner of the target of the app.
    pub runner: &'a dyn ComposeRunner,
    pub app: ShortId,
    pub deployment: ShortId,
    /// The port of the traffic service.
    pub port: u16,
    pub source: &'a ComposeBuild,
    pub env: &'a [EnvVar],
    /// Whether the traffic service joins the shared network, where the database of the app
    /// answers to its host name.
    pub shared_network: bool,
    /// The name of the container of the traffic service.
    pub container: &'a ContainerName,
}

impl Platform {
    /// Checks out the source of a new deployment and returns the files of its project. A failure
    /// and a cancellation remove the checkout.
    pub(super) async fn check_out_compose(
        &self,
        job: &ComposeJob<'_>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let dir = self.compose_checkout(job.app, job.deployment);
        let files = until_cancelled(cancel, self.prepare_compose(job, &dir)).await;
        if files.is_err() {
            self.remove_compose_checkout(job.app, job.deployment).await;
        }
        files
    }

    /// Starts the services from the checkout of the deployment. The checkouts of the older
    /// deployments of the app are removed once the services use the new one.
    pub(super) async fn compose_up(
        &self,
        job: &ComposeJob<'_>,
        files: &[PathBuf],
    ) -> anyhow::Result<()> {
        let dir = self.compose_checkout(job.app, job.deployment);
        let name = project_name(job.app)?;
        job.runner.up(&project(&name, &dir, files, job.env)).await
    }

    /// Runs a command in a new container of the traffic service, from the checkout of the
    /// deployment. The container gets the variables of the deployment.
    pub(super) async fn compose_run(
        &self,
        job: &ComposeJob<'_>,
        files: &[PathBuf],
        container: &ContainerName,
        command: &str,
    ) -> anyhow::Result<()> {
        let dir = self.compose_checkout(job.app, job.deployment);
        let name = project_name(job.app)?;
        let one_off = ComposeRun {
            service: &job.source.service,
            container,
            command,
        };
        let project = project(&name, &dir, files, job.env);
        job.runner.run(&project, &one_off).await
    }

    fn compose_checkout(&self, app: ShortId, deployment: ShortId) -> PathBuf {
        let app_dir = self.compose_dir.join(app.to_string());
        app_dir.join(deployment.to_string())
    }

    pub(super) async fn remove_compose_checkout(&self, app: ShortId, deployment: ShortId) {
        let dir = self.compose_checkout(app, deployment);
        if let Err(err) = remove_dir(&dir).await {
            error!(dir = %dir.display(), "failed to remove a checkout: {err:#}");
        }
    }

    /// The Compose file and the traffic service of the running deployment of an app. Both are
    /// empty when no Compose deployment runs. The file is also empty when the server has no
    /// checkout of the deployment, for example after a restore on a new host.
    pub(super) async fn running_compose(
        &self,
        app: ShortId,
    ) -> anyhow::Result<(String, Option<String>)> {
        let Some(deployment) = self.store.running_deployment(app).await? else {
            return Ok(Default::default());
        };
        let Some((spec, _)) = self.store.deployment_snapshot(deployment).await? else {
            return Ok(Default::default());
        };
        let AppSource::Compose {
            compose_yaml,
            file,
            service,
            ..
        } = spec.source
        else {
            return Ok(Default::default());
        };
        let yaml = match compose_yaml {
            Some(yaml) => yaml,
            None => {
                let checkout = self.compose_checkout(app, deployment).join("src");
                read_compose_file(&checkout, file.as_ref()).await?
            }
        };
        Ok((yaml, Some(service.to_string())))
    }

    /// Re-starts the previous Compose checkout without re-fetching or rebuilding.
    pub(super) async fn rollback_compose(&self, job: &ComposeJob<'_>) -> anyhow::Result<()> {
        let dir = self.compose_checkout(job.app, job.deployment);
        let files = if tokio::fs::try_exists(&dir).await.unwrap_or(false) {
            let checkout = dir.join("src");
            let file = Self::resolve_compose_file(&checkout, job).await?;
            let override_file = dir.join(OVERRIDE_FILE);
            vec![file, override_file]
        } else {
            self.prepare_compose(job, &dir).await?
        };
        self.compose_up(job, &files).await
    }

    /// Checks out the source, writes the override file and validates the files. Returns the files
    /// of the project.
    async fn prepare_compose(
        &self,
        job: &ComposeJob<'_>,
        dir: &Path,
    ) -> anyhow::Result<Vec<PathBuf>> {
        self.store
            .set_status(job.deployment, DeploymentStatus::Building)
            .await?;
        tokio::fs::create_dir_all(dir).await?;
        let checkout = dir.join("src");
        self.prepare_checkout(job, &checkout).await?;
        let file = Self::resolve_compose_file(&checkout, job).await?;
        let override_file = dir.join(OVERRIDE_FILE);
        tokio::fs::write(&override_file, override_text(job)?).await?;
        let files = vec![file, override_file];
        let name = project_name(job.app)?;
        let model = job
            .runner
            .config(&project(&name, dir, &files, job.env))
            .await
            .map_err(|err| network_mode_error(job, err))?;
        check_ports(&model, &job.source.service, job.port)?;
        Ok(files)
    }

    async fn prepare_checkout(&self, job: &ComposeJob<'_>, checkout: &Path) -> anyhow::Result<()> {
        if let Some(repo) = &job.source.repository {
            self.check_out(job, repo, checkout).await
        } else {
            tokio::fs::create_dir_all(checkout).await?;
            self.store.set_commit_sha(job.deployment, "inline").await
        }
    }

    /// The Compose file of a deployment. The inline file replaces the `compose.yaml` of the
    /// repository, also when that is a symbolic link.
    async fn resolve_compose_file(
        checkout: &Path,
        job: &ComposeJob<'_>,
    ) -> anyhow::Result<PathBuf> {
        if let Some(yaml) = &job.source.compose_yaml {
            let path = checkout.join("compose.yaml");
            write_atomic(&path, yaml).await?;
            Ok(path)
        } else {
            compose_file(checkout, job.source.file.as_ref())
        }
    }

    /// Checks out the revision of the deployment and records its commit.
    async fn check_out(
        &self,
        job: &ComposeJob<'_>,
        repo: &RepoUrl,
        checkout: &Path,
    ) -> anyhow::Result<()> {
        let credential = self.git_credential(job.app, job.source.connection).await?;
        let sha = self
            .fetcher
            .fetch(
                repo,
                job.source.revision.as_revision(),
                credential.as_ref(),
                checkout,
            )
            .await?;
        self.store.set_commit_sha(job.deployment, &sha).await
    }

    /// Removes the unused built images of the Compose project of an app, after a new build left
    /// the old ones without a tag.
    pub(super) async fn prune_compose_images(
        &self,
        runtime: &dyn ContainerRuntime,
        app: ShortId,
    ) -> anyhow::Result<()> {
        runtime
            .prune_project_images(&project_name(app)?, false)
            .await
    }

    /// Stops the Compose project of an app and removes its containers, its networks, its built
    /// images and its checkouts. An app that never ran as a Compose app has none.
    pub(super) async fn remove_compose_project(
        &self,
        backend: &Backend,
        app: ShortId,
    ) -> anyhow::Result<()> {
        let app_dir = self.compose_dir.join(app.to_string());
        if self.down_compose_project(backend, &app_dir, app).await? {
            backend.compose.remove(&app_dir).await?;
        }
        Ok(())
    }

    /// Removes the Compose project of an app from a target that left the target list of the
    /// app. The checkouts of the server stay, because the other targets run from them.
    pub(super) async fn leave_compose_project(
        &self,
        backend: &Backend,
        app: ShortId,
    ) -> anyhow::Result<()> {
        let app_dir = self.compose_dir.join(app.to_string());
        if self.down_compose_project(backend, &app_dir, app).await? {
            backend.compose.leave(&app_dir).await?;
        }
        Ok(())
    }

    /// Stops the Compose project of an app and removes its containers, its networks and its
    /// built images. `false` for an app that never ran as a Compose app.
    async fn down_compose_project(
        &self,
        backend: &Backend,
        app_dir: &Path,
        app: ShortId,
    ) -> anyhow::Result<bool> {
        if !tokio::fs::try_exists(app_dir).await? {
            return Ok(false);
        }
        let name = project_name(app)?;
        backend.compose.down(&name).await?;
        backend.runtime.prune_project_images(&name, true).await?;
        Ok(true)
    }
}

/// The Compose project of an app.
pub(super) fn project_name(app: ShortId) -> anyhow::Result<ProjectName> {
    Ok(format!("{RESOURCE_PREFIX}{app}").parse()?)
}

fn project<'a>(
    name: &'a ProjectName,
    dir: &'a Path,
    files: &'a [PathBuf],
    env: &'a [EnvVar],
) -> ComposeProject<'a> {
    ComposeProject {
        name,
        dir,
        files,
        env,
    }
}

/// The text of the Compose file of a checkout. A missing checkout gives an empty text.
async fn read_compose_file(checkout: &Path, file: Option<&RelPath>) -> anyhow::Result<String> {
    if !tokio::fs::try_exists(checkout).await? {
        return Ok(String::new());
    }
    read_text(&compose_file(checkout, file)?).await
}

/// The Compose file of the checkout, which must stay inside the checkout after every link is
/// resolved.
fn compose_file(checkout: &Path, file: Option<&RelPath>) -> anyhow::Result<PathBuf> {
    let root = checkout.canonicalize()?;
    let candidates = match file {
        Some(file) => vec![file.as_str()],
        None => DEFAULT_FILES.to_vec(),
    };
    for candidate in &candidates {
        let Ok(path) = root.join(candidate).canonicalize() else {
            continue;
        };
        if !path.starts_with(&root) || !path.is_file() {
            bail!("the Compose file {candidate} is not a file of the repository");
        }
        return Ok(path);
    }
    bail!(
        "the repository has no Compose file: {}",
        candidates.join(", ")
    )
}

/// The file that gives the traffic service its container name, its labels, its port on
/// 127.0.0.1 and the variables of the app. It names the variables only, so their values stay in
/// the environment of the `docker` process and never reach the disk. An app with a database
/// also gets the shared network for its traffic service.
fn override_document(job: &ComposeJob<'_>) -> Value {
    let env = job
        .env
        .iter()
        .map(|var| Value::from(var.key.as_str()))
        .collect::<Vec<_>>();
    let mut service = json!({
        "container_name": job.container.as_str(),
        "labels": {
            APP_LABEL: job.app.to_string(),
            DEPLOYMENT_LABEL: job.deployment.to_string(),
        },
        "ports": [format!("127.0.0.1::{}", job.port)],
        "environment": env,
    });
    let mut document = Map::new();
    if job.shared_network {
        // A service with a `networks` key leaves the default network of its project, so the
        // file names that network too: the other services reach the traffic service on it.
        service["networks"] = json!({ "default": {}, SHARED_NETWORK: {} });
        let shared = json!({ "external": true, "name": SHARED_NETWORK });
        document.insert("networks".into(), json!({ SHARED_NETWORK: shared }));
    }
    let mut services = Map::new();
    services.insert(job.source.service.to_string(), service);
    document.insert("services".into(), Value::Object(services));
    Value::Object(document)
}

/// Docker refuses a service that sets `network_mode` and gets the networks of the override
/// file. Its message names neither the database nor that file, so this one names the cause.
fn network_mode_error(job: &ComposeJob<'_>, err: anyhow::Error) -> anyhow::Error {
    if !job.shared_network || !format!("{err:#}").contains("network_mode") {
        return err;
    }
    err.context(format!(
        "the service {} sets network_mode, so it cannot join the network of the database of \
         the app; remove network_mode from the Compose file or the database from the app",
        job.source.service
    ))
}

/// The override document as YAML in the flow style. The `!override` tag replaces the ports of the
/// traffic service instead of adding to them, which JSON cannot express. The other values are
/// validated names, so the only `"ports":[` of the text is the key of that list.
fn override_text(job: &ComposeJob<'_>) -> anyhow::Result<String> {
    let json = serde_json::to_string(&override_document(job))?;
    Ok(json.replacen("\"ports\":[", "\"ports\":!override [", 1))
}

/// Only the port that the override file sets may reach the host, because r3v3rs3 routes the
/// requests to the app and a published port of another service would bypass it.
fn check_ports(model: &ComposeModel, service: &ServiceName, port: u16) -> anyhow::Result<()> {
    if !model.services.contains_key(service.as_str()) {
        bail!("the Compose file has no service {service}");
    }
    let expected = ComposePort {
        target: port,
        published: None,
        host_ip: Some("127.0.0.1".into()),
    };
    for (name, entry) in &model.services {
        let own = name == service.as_str();
        if let Some(published) = entry.ports.iter().find(|p| !own || **p != expected) {
            bail!(
                "the service {name} publishes its port {}; remove the ports of the Compose file, \
                 because r3v3rs3 publishes the port {port} of the service {service} itself",
                published.target
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn model(services: &[(&str, Vec<ComposePort>)]) -> ComposeModel {
        let services = services
            .iter()
            .map(|(name, ports)| {
                let service = crate::build::compose::ComposeService {
                    ports: ports.clone(),
                };
                (name.to_string(), service)
            })
            .collect::<BTreeMap<_, _>>();
        ComposeModel { services }
    }

    fn port(target: u16, published: Option<&str>, host_ip: Option<&str>) -> ComposePort {
        ComposePort {
            target,
            published: published.map(str::to_string),
            host_ip: host_ip.map(str::to_string),
        }
    }

    #[test]
    fn only_the_port_of_the_override_reaches_the_host() -> anyhow::Result<()> {
        let web: ServiceName = "web".parse()?;
        let own = port(80, None, Some("127.0.0.1"));
        let valid = model(&[("web", vec![own.clone()]), ("db", Vec::new())]);
        check_ports(&valid, &web, 80)?;

        let cases = [
            model(&[("web", vec![own.clone(), port(80, Some("8080"), None)])]),
            model(&[
                ("web", vec![own.clone()]),
                ("db", vec![port(5432, None, None)]),
            ]),
            model(&[("web", vec![port(80, None, None)])]),
            model(&[("api", vec![own])]),
        ];
        for case in cases {
            assert!(check_ports(&case, &web, 80).is_err(), "{case:?}");
        }
        Ok(())
    }

    /// The service `web` of a repository, with `compose_yaml` as its inline Compose file.
    fn source(compose_yaml: Option<String>) -> anyhow::Result<ComposeBuild> {
        Ok(ComposeBuild {
            connection: None,
            repository: Some("https://git.example.com/team/shop.git".parse()?),
            revision: SourceRevision::Branch(GitRef::main()),
            file: None,
            service: "web".parse()?,
            compose_yaml,
        })
    }

    /// The deployment `jkl-mnp` of the app `bcd-fgh`.
    fn job<'a>(
        runner: &'a dyn ComposeRunner,
        source: &'a ComposeBuild,
        env: &'a [EnvVar],
        container: &'a ContainerName,
    ) -> anyhow::Result<ComposeJob<'a>> {
        Ok(ComposeJob {
            runner,
            app: "bcd-fgh".parse()?,
            deployment: "jkl-mnp".parse()?,
            port: 8080,
            source,
            env,
            shared_network: false,
            container,
        })
    }

    /// The decision for a Compose app with a database: its traffic service joins the shared
    /// network of the platform and keeps the default network of its project. Measured with
    /// `docker compose config`: a `networks` key that names only the shared network takes the
    /// service off the default network. An app without a database gets no `networks` key, so
    /// its Compose file keeps its own networks.
    #[test]
    fn the_override_joins_the_shared_network_only_for_an_app_with_a_database() -> anyhow::Result<()>
    {
        let source = source(None)?;
        let container = "r3v3rs3-bcd-fgh-jkl-mnp".parse()?;
        let runner = crate::build::compose::DockerCompose::new("unix:///var/run/docker.sock");
        let mut job = job(&runner, &source, &[], &container)?;
        let document = override_document(&job);
        assert!(document.get("networks").is_none(), "{document}");
        assert!(document["services"]["web"].get("networks").is_none());

        job.shared_network = true;
        let document = override_document(&job);
        let joined = json!({ "default": {}, "r3v3rs3-shared": {} });
        assert_eq!(document["services"]["web"]["networks"], joined);
        let external = json!({ "external": true, "name": "r3v3rs3-shared" });
        assert_eq!(document["networks"], json!({ "r3v3rs3-shared": external }));
        assert!(override_text(&job)?.contains("\"ports\":!override ["));
        Ok(())
    }

    /// The message of `docker compose config` for a traffic service with `network_mode: host`
    /// and the networks of the override file, as Docker Compose v5.5.0 printed it. The
    /// deployment must name the database as the cause; another failure and an app without a
    /// database keep their message.
    #[test]
    fn a_service_with_network_mode_names_the_database_of_the_app() -> anyhow::Result<()> {
        const DOCKER: &str = "docker failed with exit status: 1: service web declares mutually \
                              exclusive `network_mode` and `networks`: invalid compose project";
        let source = source(None)?;
        let container = "r3v3rs3-bcd-fgh-jkl-mnp".parse()?;
        let runner = crate::build::compose::DockerCompose::new("unix:///var/run/docker.sock");
        let mut job = job(&runner, &source, &[], &container)?;
        let plain = format!("{:#}", network_mode_error(&job, anyhow::anyhow!(DOCKER)));
        assert_eq!(plain, DOCKER);

        job.shared_network = true;
        let named = format!("{:#}", network_mode_error(&job, anyhow::anyhow!(DOCKER)));
        assert!(
            named.contains("the service web sets network_mode"),
            "{named}"
        );
        assert!(named.contains("the database of the app"), "{named}");
        assert!(named.ends_with(DOCKER), "{named}");
        let other = "docker failed with exit status: 1: yaml: line 3: mapping values";
        let kept = format!("{:#}", network_mode_error(&job, anyhow::anyhow!(other)));
        assert_eq!(kept, other);
        Ok(())
    }

    /// Writes the file `host` and a checkout whose `compose.yaml` is a link to it.
    fn link_compose_file(checkout: &Path, host: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(checkout)?;
        std::fs::write(host, "host data")?;
        std::os::unix::fs::symlink(host, checkout.join("compose.yaml"))
    }

    /// The attack: git keeps the symbolic links of a repository, so a link named `compose.yaml`
    /// could lead the inline Compose file onto a file of the host, such as the database.
    #[tokio::test]
    async fn an_inline_compose_file_replaces_a_link_of_the_repository() -> anyhow::Result<()> {
        let root = super::super::tests::TempDir(std::env::temp_dir().join(format!(
            "r3v3rs3-compose-link-{}",
            hex::encode(rand::random::<[u8; 8]>())
        )));
        let checkout = root.0.join("src");
        let host = root.0.join("host.db");
        link_compose_file(&checkout, &host)?;

        let yaml = "services: {}\n";
        let source = source(Some(yaml.into()))?;
        let container = "r3v3rs3-bcd-fgh-jkl-mnp".parse()?;
        let runner = crate::build::compose::DockerCompose::new("unix:///var/run/docker.sock");
        let job = job(&runner, &source, &[], &container)?;
        let file = Platform::resolve_compose_file(&checkout, &job).await?;
        assert_eq!(std::fs::read_to_string(&host)?, "host data");
        assert_eq!(std::fs::read_to_string(&file)?, yaml);
        assert!(file.symlink_metadata()?.is_file());
        Ok(())
    }

    #[test]
    fn the_override_names_the_variables_without_their_values() -> anyhow::Result<()> {
        let source = source(None)?;
        let env = [EnvVar {
            key: "DATABASE_URL".parse()?,
            value: "postgres://secret".into(),
        }];
        let container = "r3v3rs3-bcd-fgh-jkl-mnp".parse()?;
        let runner = crate::build::compose::DockerCompose::new("unix:///var/run/docker.sock");
        let job = job(&runner, &source, &env, &container)?;
        let document = override_document(&job);
        let web = &document["services"]["web"];
        assert_eq!(web["container_name"], "r3v3rs3-bcd-fgh-jkl-mnp");
        assert_eq!(web["ports"], json!(["127.0.0.1::8080"]));
        assert_eq!(web["environment"], json!(["DATABASE_URL"]));
        assert_eq!(web["labels"][APP_LABEL], "bcd-fgh");
        let text = override_text(&job)?;
        assert!(
            text.contains(r#""ports":!override ["127.0.0.1::8080"]"#),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
        Ok(())
    }

    #[test]
    fn the_compose_file_is_the_named_one_or_the_first_default() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "r3v3rs3-compose-file-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir_all(dir.join("deploy"))?;
        let result = check_compose_files(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn check_compose_files(dir: &Path) -> anyhow::Result<()> {
        assert!(compose_file(dir, None).is_err());
        std::fs::write(dir.join("docker-compose.yml"), "services: {}\n")?;
        std::fs::write(dir.join("deploy/prod.yaml"), "services: {}\n")?;
        std::os::unix::fs::symlink("/etc/hosts", dir.join("outside.yaml"))?;
        let found = compose_file(dir, None)?;
        assert!(found.ends_with("docker-compose.yml"), "{found:?}");
        let named = compose_file(dir, Some(&"deploy/prod.yaml".parse()?))?;
        assert!(named.ends_with("deploy/prod.yaml"), "{named:?}");
        assert!(compose_file(dir, Some(&"outside.yaml".parse()?)).is_err());
        assert!(compose_file(dir, Some(&"deploy".parse()?)).is_err());
        Ok(())
    }
}
