//! The worker subcommand: serves the listeners that a master process hands over.
//!
//! The master opens the IPC socket, sends the [`Handshake`], the descriptors of the listeners
//! and the [`WorkerConfig`], and then keeps the channel open for commands. The worker reads
//! nothing from a storage: its storage is a memory storage that the master replaces through
//! [`WorkerCommand::Config`].

use super::fdpass::recv_fds;
use crate::command::ServerCommand;
use crate::config::memory::MemoryStorage;
use crate::fdmanifest::ListenerFd;
use crate::ipc::{
    Handshake, PROTOCOL_VERSION, QuarantineChange, WorkerCommand, WorkerConfig, WorkerEvent,
    WorkerStatus, read_frame, write_frame,
};
use crate::server::Server;
use anyhow::{Context, anyhow, bail};
use r3v3rs3_api::app::AppInfo;
use r3v3rs3_api::quarantine::QuarantinedIpEntry;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

/// A worker exits when no frame arrives from the master in this time.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(45);

/// Runs the worker until the master hangs up or orders it down.
pub async fn run(ipc_fd: i32, config_dir: &Path, log_dir: &Path) -> anyhow::Result<()> {
    let app_info = app_info(config_dir, log_dir)?;
    // SAFETY: the master put the socket on this descriptor for this function alone, so nothing
    // else in this process owns it.
    let mut ipc = UnixStream::from(unsafe { OwnedFd::from_raw_fd(ipc_fd) });
    // The frames of the handshake and of the commands are read on blocking threads.
    ipc.set_nonblocking(false)
        .context("failed to configure the IPC socket")?;

    let (config, listeners, quarantined) = receive_handover(&mut ipc)?;
    info!(
        listeners = listeners.len(),
        ports = config.ports.len(),
        "worker received its configuration"
    );

    crate::proxy::panel::announce(config.panels.clone());
    let certs = certs_of(&config.certs)?;
    let storage = Arc::new(MemoryStorage::new(
        config.app.clone(),
        config.ports.clone(),
        config.proxies.clone(),
        config.access_lists.clone(),
        certs.clone(),
        config.challenges.clone(),
    ));
    let (server, channels) =
        Server::new_worker(app_info, storage.clone(), listeners, &quarantined).await;
    let started_at = std::time::Instant::now();
    // The master publishes the status of this worker to its own event stream, so the admin
    // API and the WebUI see the runtime state that the worker serves.
    let _ = channels
        .command
        .send(crate::command::ServerCommand::SetBroadcastEvents { enabled: true })
        .await;
    let server_task = tokio::spawn(server.start());
    let writer = Writer::new(&ipc)?;
    report_quarantines(&channels, writer.clone()).await?;

    let result = serve_master(&ipc, &writer, &storage, &channels, &config, started_at).await;
    channels.shutdown();
    let _ = server_task.await;
    result
}

/// Reads the configuration, the listening sockets and the quarantined addresses that the master
/// hands over.
fn receive_handover(
    ipc: &mut UnixStream,
) -> anyhow::Result<(WorkerConfig, Vec<ListenerFd>, Vec<QuarantinedIpEntry>)> {
    let handshake: Handshake = read_frame(ipc)?;
    if handshake.protocol != PROTOCOL_VERSION {
        bail!(
            "the master speaks protocol {} but this worker speaks {PROTOCOL_VERSION}",
            handshake.protocol
        );
    }
    let config: WorkerConfig = read_frame(ipc)?;
    let fds = recv_fds(ipc)?;
    let listeners = super::upgrade::pair_listeners(&handshake.listeners, fds)?;
    Ok((config, listeners, handshake.quarantined))
}

/// The writing half of the IPC socket. The command loop and the quarantine reports share it, so
/// a lock keeps their frames whole.
#[derive(Clone)]
struct Writer(Arc<std::sync::Mutex<UnixStream>>);

impl Writer {
    fn new(ipc: &UnixStream) -> anyhow::Result<Self> {
        let stream = ipc.try_clone().context("failed to clone the IPC socket")?;
        Ok(Self(Arc::new(std::sync::Mutex::new(stream))))
    }

    fn send(&self, event: &WorkerEvent) -> std::io::Result<()> {
        let mut stream = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_frame(&mut *stream, event)
    }
}

/// Sends every quarantine of this worker to the master, which lists it and sends its webhook.
async fn report_quarantines(
    channels: &crate::server::ServerChannels,
    writer: Writer,
) -> anyhow::Result<()> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    channels
        .command
        .send(ServerCommand::SetQuarantineNotifier { sender })
        .await
        .context("the server of the worker is gone")?;
    tokio::spawn(async move {
        while let Some(entry) = receiver.recv().await {
            if let Err(err) = writer.send(&WorkerEvent::Quarantined(Box::new(entry))) {
                error!(%err, "failed to report a quarantine to the master");
            }
        }
    });
    Ok(())
}

/// Answers the commands of the master until it hangs up.
async fn serve_master(
    ipc: &UnixStream,
    writer: &Writer,
    storage: &Arc<MemoryStorage>,
    channels: &crate::server::ServerChannels,
    config: &WorkerConfig,
    started_at: std::time::Instant,
) -> anyhow::Result<()> {
    // The master reads this side of the channel since the handover, so this announcement
    // reaches it even though nobody listened when the worker loaded its state.
    let ready = WorkerEvent::Event(r3v3rs3_api::event::ServerEvent::AppConfigUpdated {
        config: Box::new(config.app.clone().masked()),
    });
    writer
        .send(&ready)
        .context("failed to announce the readiness of the worker")?;
    // The sockets for the next configuration.
    let mut new_listeners = Vec::new();
    loop {
        let order = tokio::time::timeout(HEARTBEAT_TIMEOUT, read_order(ipc)).await;
        let Ok(Some(order)) = order else {
            error!("the master stopped answering, the worker exits");
            return Ok(());
        };
        let command = match order {
            Order::Listeners(listeners) => {
                new_listeners.extend(listeners);
                continue;
            }
            Order::Command(command) => command,
        };
        if !handle_command(
            command,
            &mut new_listeners,
            writer,
            storage,
            channels,
            started_at,
        )
        .await?
        {
            return Ok(());
        }
    }
}

/// Runs one command of the master. `false` ends the worker. A configuration takes the
/// `new_listeners`.
async fn handle_command(
    command: WorkerCommand,
    new_listeners: &mut Vec<ListenerFd>,
    writer: &Writer,
    storage: &Arc<MemoryStorage>,
    channels: &crate::server::ServerChannels,
    started_at: std::time::Instant,
) -> anyhow::Result<bool> {
    match command {
        WorkerCommand::Config(new_config) => {
            let listeners = std::mem::take(new_listeners);
            apply_config(*new_config, listeners, storage, &channels.command).await?;
        }
        // `read_order` took the sockets of this command.
        WorkerCommand::Listeners(_) => {}
        WorkerCommand::Drain | WorkerCommand::Shutdown => {
            info!("the master ordered the worker down");
            return Ok(false);
        }
        WorkerCommand::Ping => writer
            .send(&WorkerEvent::Pong)
            .context("failed to answer the heartbeat")?,
        WorkerCommand::Status => writer
            .send(&WorkerEvent::Status(Box::new(status(started_at))))
            .context("failed to answer the status request")?,
        WorkerCommand::Quarantine(entry) => {
            apply_quarantine(channels, QuarantineChange::Add(entry)).await?;
        }
        WorkerCommand::Unquarantine(ip) => {
            apply_quarantine(channels, QuarantineChange::Remove(ip)).await?;
        }
        WorkerCommand::ReloadGeoIp => channels
            .command
            .send(ServerCommand::GeoIpUpdated)
            .await
            .context("the server of the worker is gone")?,
    }
    Ok(true)
}

fn status(started_at: std::time::Instant) -> WorkerStatus {
    WorkerStatus {
        pid: std::process::id(),
        uptime_secs: started_at.elapsed().as_secs(),
        open_connections: crate::stats::open_connections() as u64,
        counters: crate::stats::process_counters(),
    }
}

/// Applies a quarantine change of the master without reporting it back.
async fn apply_quarantine(
    channels: &crate::server::ServerChannels,
    change: QuarantineChange,
) -> anyhow::Result<()> {
    channels
        .command
        .send(ServerCommand::ApplyQuarantine {
            change,
            notify: false,
        })
        .await
        .context("the server of the worker is gone")
}

/// Writes the configuration of the master into the storage and waits until the server uses it, so
/// the answer to a later ping proves it. The server gets the new sockets together with the ports
/// that they belong to, so no connection reaches another port.
async fn apply_config(
    new_config: WorkerConfig,
    listeners: Vec<ListenerFd>,
    storage: &Arc<MemoryStorage>,
    command: &tokio::sync::mpsc::Sender<ServerCommand>,
) -> anyhow::Result<()> {
    crate::proxy::panel::announce(new_config.panels);
    let certs = certs_of(&new_config.certs)?;
    storage
        .replace(
            new_config.app,
            new_config.ports,
            new_config.proxies,
            new_config.access_lists,
            certs,
            new_config.challenges,
        )
        .await;
    let (applied, done) = tokio::sync::oneshot::channel();
    command
        .send(ServerCommand::WorkerApply {
            listeners,
            applied: Some(applied),
        })
        .await
        .context("the server of the worker is gone")?;
    done.await.context("the server of the worker is gone")?;
    info!("applied the new configuration of the master");
    Ok(())
}

/// One message of the master.
enum Order {
    Command(WorkerCommand),
    /// More sockets to serve.
    Listeners(Vec<ListenerFd>),
}

/// Adds the sockets that follow their command. The next read must not start before that, because
/// it would drop them.
fn with_listeners(ipc: &UnixStream, command: WorkerCommand) -> anyhow::Result<Order> {
    let WorkerCommand::Listeners(listeners) = command else {
        return Ok(Order::Command(command));
    };
    let fds = recv_fds(ipc)?;
    super::upgrade::pair_listeners(&listeners, fds).map(Order::Listeners)
}

/// Reads one message on a blocking thread, so the runtime stays free. `None` ends the channel.
async fn read_order(ipc: &UnixStream) -> Option<Order> {
    let mut stream = match ipc.try_clone() {
        Ok(stream) => stream,
        Err(err) => {
            error!(%err, "failed to clone the IPC socket");
            return None;
        }
    };
    match tokio::task::spawn_blocking(move || {
        loop {
            match read_frame::<WorkerCommand>(&mut stream) {
                Ok(command) => {
                    return with_listeners(&stream, command)
                        .inspect_err(|err| error!(%err, "failed to take the sockets of the master"))
                        .ok();
                }
                // A descriptor that a service manager handed over can stay in the nonblocking
                // state; a frame that is not there yet is not the end of the channel.
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
    })
    .await
    {
        Ok(Some(order)) => Some(order),
        Ok(None) => {
            info!("the IPC channel ended");
            None
        }
        Err(err) => {
            error!(%err, "the IPC task failed");
            None
        }
    }
}

/// Rebuilds the parsed certificates of the configuration.
fn certs_of(certs: &[crate::ipc::WorkerCert]) -> anyhow::Result<Vec<Arc<crate::certs::Cert>>> {
    certs
        .iter()
        .cloned()
        .map(|cert| cert.into_cert().map(Arc::new).map_err(|err| anyhow!(err)))
        .collect()
}

fn app_info(config_dir: &Path, log_dir: &Path) -> anyhow::Result<AppInfo> {
    Ok(AppInfo {
        version: crate::release::version()?,
        target: "worker",
        profile: "worker",
        features: &[],
        rustc: "",
        config_path: config_dir.to_path_buf(),
        log_path: log_dir.to_path_buf(),
        platform_enabled: false,
        update_available: None,
    })
}

/// The directories of a worker. A worker writes no configuration, so only the log directory
/// holds anything, and only the audit log of its own actions.
pub fn ensure_dirs(config_dir: &PathBuf, log_dir: &PathBuf) -> anyhow::Result<()> {
    use crate::private_fs::{CONFIG_DIR_MODE, LOG_DIR_MODE, private_dir};
    for (dir, mode) in [(config_dir, CONFIG_DIR_MODE), (log_dir, LOG_DIR_MODE)] {
        private_dir(dir, mode).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ACME server checks a challenge right after the master reports it as ready (RFC 8555
    /// section 7.5.1). The master takes the answer to a ping as that proof, so the worker reads no
    /// further command until its server uses the configuration.
    #[tokio::test]
    async fn a_configuration_ends_when_the_server_uses_it() {
        let config = WorkerConfig {
            ports: Vec::new(),
            proxies: Vec::new(),
            access_lists: Vec::new(),
            certs: Vec::new(),
            app: Default::default(),
            challenges: Default::default(),
            panels: Vec::new(),
        };
        let storage = Arc::new(MemoryStorage::new(
            Default::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Default::default(),
        ));
        let (command, mut commands) = tokio::sync::mpsc::channel(1);

        let mut apply = std::pin::pin!(apply_config(config, Vec::new(), &storage, &command));
        assert!(futures::poll!(apply.as_mut()).is_pending());
        let Some(ServerCommand::WorkerApply {
            applied: Some(applied),
            ..
        }) = commands.recv().await
        else {
            panic!("the server got no new configuration");
        };
        assert!(futures::poll!(apply.as_mut()).is_pending());
        applied.send(()).unwrap();
        apply.await.unwrap();
    }
}
