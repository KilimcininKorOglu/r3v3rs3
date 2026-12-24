//! The agent side of the requests: runs them on the Docker Engine of the agent host. The agent
//! checks every request itself, so a master reaches only the containers, the networks and the
//! images of the platform.

use super::compose::AgentCompose;
use super::frame::{read_frame, read_payload, write_frame};
use super::link::LinkStream;
use super::protocol::{AgentOutput, AgentReply, AgentRequest};
use crate::build::MAX_CONTEXT_BYTES;
use crate::build::compose::ComposeRun;
use crate::runtime::ContainerRuntime;
use anyhow::{Context as _, bail};
use r3v3rs3_api::container::{APP_LABEL, ContainerInfo, ContainerName, ContainerSpec, ImageRef};
use r3v3rs3_api::git::RelPath;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tracing::debug;

/// The prefix of the networks and the Compose projects of the platform.
pub const RESOURCE_PREFIX: &str = "r3v3rs3-";

/// The prefix of the containers that run the pre-deploy command of a deployment.
pub const HOOK_PREFIX: &str = "r3v3rs3-hook-";

/// The prefix of the repositories of the images that the platform builds.
pub const BUILD_REPOSITORY_PREFIX: &str = "r3v3rs3/";

/// The largest build context payload: the context limit and room for the tar headers.
const MAX_PAYLOAD: u64 = MAX_CONTEXT_BYTES + (64 << 20);

pub struct Executor {
    runtime: Arc<dyn ContainerRuntime>,
    compose: AgentCompose,
    target_exe: Option<std::path::PathBuf>,
    restart_on_upgrade: bool,
}

impl Executor {
    pub fn new(runtime: Arc<dyn ContainerRuntime>, compose: AgentCompose) -> Self {
        Self {
            runtime,
            compose,
            target_exe: None,
            restart_on_upgrade: true,
        }
    }

    pub fn with_target_exe(mut self, path: std::path::PathBuf) -> Self {
        self.target_exe = Some(path);
        self
    }

    pub fn with_restart(mut self, restart: bool) -> Self {
        self.restart_on_upgrade = restart;
        self
    }

    /// Reads one request from a stream of the master and answers it. A tunnel keeps the stream
    /// until one side closes the connection.
    pub async fn answer(&self, mut stream: LinkStream) -> anyhow::Result<()> {
        let request: AgentRequest = read_frame(&mut stream).await?;
        let result = match request {
            AgentRequest::Tunnel { container, port } => {
                return self.tunnel(stream, &container, port).await;
            }
            AgentRequest::BuildImage { dockerfile, tag } => {
                let context = read_payload(&mut stream, MAX_PAYLOAD).await?;
                self.build_image(context, &dockerfile, &tag, None).await
            }
            AgentRequest::BuildImageWithBuildKit {
                dockerfile,
                tag,
                buildkit,
            } => {
                let context = read_payload(&mut stream, MAX_PAYLOAD).await?;
                self.build_image(context, &dockerfile, &tag, Some(&buildkit))
                    .await
            }
            AgentRequest::ComposeConfig(request) => {
                let checkout = read_payload(&mut stream, MAX_PAYLOAD).await?;
                self.compose.config(&request, checkout).await
            }
            AgentRequest::Upgrade { version } => {
                let binary = read_payload(&mut stream, MAX_PAYLOAD).await?;
                self.upgrade_binary(binary, &version).await
            }
            request => self.execute(request).await,
        };
        write_frame(&mut stream, &reply(result)).await
    }

    async fn execute(&self, request: AgentRequest) -> anyhow::Result<AgentOutput> {
        let runtime = &*self.runtime;
        match request {
            AgentRequest::Ping => Ok(AgentOutput::Pong {
                version: crate::release::version()?.to_string(),
            }),
            AgentRequest::Version => runtime
                .version()
                .await
                .map(|version| AgentOutput::Version { version }),
            AgentRequest::PullImage { image, auth } => runtime
                .pull_image_with_auth(&image, auth.as_ref())
                .await
                .map(done),
            AgentRequest::InspectImage { image } => runtime
                .inspect_image(&image)
                .await
                .map(|image| AgentOutput::Image { image }),
            AgentRequest::RemoveImage { image } => self.remove_image(&image).await,
            AgentRequest::SetFirewall { enabled, ports } => {
                set_firewall(enabled, ports).await.map(done)
            }
            AgentRequest::PruneProjectImages { project, all } => {
                check_prefix(project.as_str(), RESOURCE_PREFIX)
                    .map(|()| runtime.prune_project_images(&project, all))?
                    .await
                    .map(done)
            }
            AgentRequest::EnsureNetwork { network, app } => {
                check_prefix(network.as_str(), RESOURCE_PREFIX)
                    .map(|()| runtime.ensure_network(&network, &app))?
                    .await
                    .map(done)
            }
            AgentRequest::RemoveNetwork { network } => {
                check_prefix(network.as_str(), RESOURCE_PREFIX)
                    .map(|()| runtime.remove_network(&network))?
                    .await
                    .map(done)
            }
            AgentRequest::ComposeUp(request) => self.compose.up(&request).await,
            AgentRequest::ComposeRun {
                request,
                service,
                container,
                command,
            } => {
                let one_off = ComposeRun {
                    service: &service,
                    container: &container,
                    command: &command,
                };
                self.compose.run(&request, &one_off).await
            }
            AgentRequest::ComposeDown { project } => self.compose.down(&project).await,
            AgentRequest::ComposeStop { project } => self.compose.stop(&project).await,
            AgentRequest::ComposeStart { project } => self.compose.start(&project).await,
            AgentRequest::ComposeRetain { app, keep } => self.compose.retain(app, keep).await,
            AgentRequest::ComposeRemove { app } => self.compose.remove(app).await,
            request => self.container_request(request).await,
        }
    }

    /// The requests about one container, which must carry the app label of the platform.
    async fn container_request(&self, request: AgentRequest) -> anyhow::Result<AgentOutput> {
        let runtime = &*self.runtime;
        match request {
            AgentRequest::CreateContainer { spec } => self.create_container(&spec).await,
            AgentRequest::StartContainer { name } => {
                self.owned(&name).await?;
                runtime.start_container(&name).await.map(done)
            }
            AgentRequest::StopContainer { name, timeout_secs } => {
                let timeout = Duration::from_secs(timeout_secs);
                self.if_owned(&name, runtime.stop_container(&name, timeout))
                    .await
            }
            AgentRequest::RemoveContainer { name } => {
                self.if_owned(&name, runtime.remove_container(&name)).await
            }
            AgentRequest::InspectContainer { name } => self
                .platform_container(&name)
                .await
                .map(|container| AgentOutput::Container { container }),
            AgentRequest::ListContainers { app } => runtime
                .list_containers(&app)
                .await
                .map(|containers| AgentOutput::Containers { containers }),
            AgentRequest::ListProjectContainers { project } => runtime
                .list_project_containers(&project)
                .await
                .map(|containers| AgentOutput::Containers { containers }),
            AgentRequest::Logs { name, tail } => {
                self.owned(&name).await?;
                runtime
                    .logs(&name, tail)
                    .await
                    .map(|log| AgentOutput::Log { log })
            }
            request => self.log_file_request(request).await,
        }
    }

    /// The requests about the log files of a container of the platform and the prune of the
    /// agent host.
    async fn log_file_request(&self, request: AgentRequest) -> anyhow::Result<AgentOutput> {
        match request {
            AgentRequest::ContainerLogInfo { name } => {
                self.owned(&name).await?;
                let info = self.runtime.container_log_info(&name).await?;
                Ok(AgentOutput::LogInfo { info })
            }
            AgentRequest::VacuumContainerLogs { name } => {
                self.owned(&name).await?;
                let result = self.runtime.vacuum_container_logs(&name).await?;
                Ok(AgentOutput::LogVacuum { result })
            }
            AgentRequest::RunPrune { policy, keep } => {
                let result = self.runtime.prune_platform(&policy, &keep).await?;
                Ok(AgentOutput::Prune { result })
            }
            AgentRequest::DiskSpace => {
                let disk = self.runtime.disk_space().await?;
                Ok(AgentOutput::DiskSpace { disk })
            }
            // The request can hold the values of variables, so the message does not show it.
            _ => bail!("the agent cannot answer this request here"),
        }
    }

    async fn build_image(
        &self,
        context: Vec<u8>,
        dockerfile: &RelPath,
        tag: &ImageRef,
        buildkit: Option<&r3v3rs3_api::platform::BuildKitConfig>,
    ) -> anyhow::Result<AgentOutput> {
        check_prefix(tag.repository(), BUILD_REPOSITORY_PREFIX)?;
        let id = self
            .runtime
            .build_image(context, dockerfile, tag, buildkit)
            .await?;
        Ok(AgentOutput::Id { id })
    }

    /// Removes a built image. The agent keeps every other image, because a container outside the
    /// platform can use it.
    async fn remove_image(&self, image: &ImageRef) -> anyhow::Result<AgentOutput> {
        check_prefix(image.repository(), BUILD_REPOSITORY_PREFIX)?;
        self.runtime.remove_image(image).await.map(done)
    }

    async fn create_container(&self, spec: &ContainerSpec) -> anyhow::Result<AgentOutput> {
        spec.validate()?;
        if !spec.labels.contains_key(APP_LABEL) {
            bail!("the container {} has no {APP_LABEL} label", spec.name);
        }
        let id = self.runtime.create_container(spec).await?;
        Ok(AgentOutput::Id { id })
    }

    /// The state of a container of the platform. A container without the app label is not one,
    /// so the master does not see it.
    async fn platform_container(
        &self,
        name: &ContainerName,
    ) -> anyhow::Result<Option<ContainerInfo>> {
        let info = self.runtime.inspect_container(name).await?;
        Ok(info.filter(|info| info.labels.contains_key(APP_LABEL)))
    }

    async fn owned(&self, name: &ContainerName) -> anyhow::Result<ContainerInfo> {
        self.platform_container(name)
            .await?
            .with_context(|| format!("the platform has no container named {name}"))
    }

    /// Runs `action` when the platform owns the container. A missing container needs no action.
    async fn if_owned(
        &self,
        name: &ContainerName,
        action: impl Future<Output = anyhow::Result<()>>,
    ) -> anyhow::Result<AgentOutput> {
        if self.platform_container(name).await?.is_some() {
            action.await?;
        }
        Ok(AgentOutput::Done)
    }

    /// Connects the stream to the published `port` of a running container of the platform.
    async fn tunnel(
        &self,
        mut stream: LinkStream,
        container: &ContainerName,
        port: u16,
    ) -> anyhow::Result<()> {
        let mut tcp = match self.connect(container, port).await {
            Ok(tcp) => tcp,
            Err(err) => return write_frame(&mut stream, &reply(Err(err))).await,
        };
        write_frame(&mut stream, &AgentReply::Ok(AgentOutput::Tunnel)).await?;
        // A client that resets its connection ends the copy with an error, which is normal.
        if let Err(err) = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await {
            debug!(%container, port, %err, "a tunnel ended with an error");
        }
        Ok(())
    }

    async fn connect(&self, container: &ContainerName, port: u16) -> anyhow::Result<TcpStream> {
        let info = self.owned(container).await?;
        let host_port = info
            .port_on_host(port)
            .filter(|_| info.running)
            .with_context(|| format!("the container {container} does not serve port {port}"))?;
        Ok(TcpStream::connect(("127.0.0.1", host_port)).await?)
    }

    async fn upgrade_binary(&self, binary: Vec<u8>, version: &str) -> anyhow::Result<AgentOutput> {
        if binary.len() < 1024 {
            bail!("upgrade binary is too small ({} bytes)", binary.len());
        }
        let current_exe = match &self.target_exe {
            Some(path) => path.clone(),
            None => std::env::current_exe().context("failed to determine executable path")?,
        };
        let parent = current_exe
            .parent()
            .context("current executable has no parent directory")?;
        let temp_path = parent.join(format!(".r3v3rs3-upgrade-{}", std::process::id()));

        if let Err(err) = write_executable(&temp_path, &current_exe, &binary).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            bail!("failed to install upgrade binary: {err:#}");
        }

        tracing::info!(%version, "agent binary updated, will restart");
        if self.restart_on_upgrade {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                std::process::exit(0);
            });
        }
        Ok(AgentOutput::Done)
    }
}

async fn write_executable(
    temp_path: &std::path::Path,
    current_exe: &std::path::Path,
    binary: &[u8],
) -> anyhow::Result<()> {
    tokio::fs::write(temp_path, binary).await?;
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(temp_path, std::fs::Permissions::from_mode(0o755)).await?;
    tokio::fs::rename(temp_path, current_exe).await?;
    Ok(())
}

fn done(_: ()) -> AgentOutput {
    AgentOutput::Done
}

/// Replaces the firewall table of the agent host, or removes it.
async fn set_firewall(
    enabled: bool,
    ports: Vec<r3v3rs3_api::firewall::HostPort>,
) -> anyhow::Result<()> {
    use crate::firewall::{FirewallRules, render, render_removal, run_nft, ssh_ports};
    let script = match enabled {
        true => render(&FirewallRules::new(
            ports,
            &ssh_ports(std::path::Path::new("/etc/ssh")),
        )),
        false => render_removal(),
    };
    run_nft(&script).await
}

fn reply(result: anyhow::Result<AgentOutput>) -> AgentReply {
    match result {
        Ok(output) => AgentReply::Ok(output),
        Err(err) => AgentReply::Error {
            message: format!("{err:#}"),
        },
    }
}

fn check_prefix(name: &str, prefix: &str) -> anyhow::Result<()> {
    if !name.starts_with(prefix) {
        bail!("{name} is not a resource of the platform");
    }
    Ok(())
}
