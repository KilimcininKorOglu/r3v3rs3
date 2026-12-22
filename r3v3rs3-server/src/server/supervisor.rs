//! Supervises the worker process that serves the ports of this master.
//!
//! The supervisor owns the duplicated descriptors of the listeners and the IPC half of the
//! worker. It restarts the worker with a backoff when it dies, sends the current configuration
//! whenever the state changes, and pings it as a heartbeat.

use crate::command::ServerCommand;
use crate::fdmanifest::ListenerFd;
use crate::ipc::{
    Handshake, PROTOCOL_VERSION, QuarantineChange, WorkerCommand, WorkerConfig, WorkerEvent,
    read_frame, write_frame,
};
use crate::server::ServerEvent;
use anyhow::Context;
use r3v3rs3_api::app::{AppConfig, AppInfo};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tracing::{error, info, warn};

/// The master pings the worker in this interval.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// The first restart delay. It doubles up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Runs the supervisor until the master shuts down.
pub async fn run(
    bus_tx: broadcast::Sender<ServerEvent>,
    command: mpsc::Sender<ServerCommand>,
    exe: std::path::PathBuf,
    app_info: AppInfo,
    app: AppConfig,
    manifest: Vec<ListenerFd>,
) -> anyhow::Result<()> {
    let events = bus_tx.subscribe();
    if manifest.is_empty() {
        info!("no listeners to hand to a worker");
        return Ok(());
    }
    let (snapshot_tx, mut snapshot_rx) = mpsc::channel(1);
    command
        .send(ServerCommand::WorkerConfigSnapshot { reply: snapshot_tx })
        .await?;
    let config: WorkerConfig = snapshot_rx
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("the server did not answer the configuration request"))?;

    // The workers serve the ports, so this process stops accepting.
    command.send(ServerCommand::SuspendListeners).await?;

    supervise(
        events, bus_tx, command, exe, app_info, app, manifest, config,
    )
    .await
}

/// Serves the listeners through one worker at a time until the master shuts down.
#[allow(clippy::too_many_arguments)]
async fn supervise(
    mut events: broadcast::Receiver<ServerEvent>,
    bus_tx: broadcast::Sender<ServerEvent>,
    command: mpsc::Sender<ServerCommand>,
    exe: std::path::PathBuf,
    app_info: AppInfo,
    app: AppConfig,
    manifest: Vec<ListenerFd>,
    config: WorkerConfig,
) -> anyhow::Result<()> {
    let mut worker: Option<KillOnDrop> = None;
    let mut sync = WorkerSync {
        config,
        unanswered: 0,
    };
    let mut backoff = FIRST_BACKOFF;
    // A heartbeat with no answer since the last tick marks the worker as unreachable.
    let mut awaiting_status = false;
    let (events_tx, mut events_rx) = mpsc::channel::<WorkerEvent>(16);
    // Nobody reads this first channel, so its receiver is closed at once. A send then fails
    // instead of filling the channel and stopping the supervisor.
    let (mut ipc_tx, _) = mpsc::channel::<IpcMessage>(16);
    let (link_tx, mut link_rx) = mpsc::channel::<WorkerCommand>(64);
    command
        .send(ServerCommand::SetWorkerLink { sender: link_tx })
        .await?;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if worker.is_none()
            && let Some(session) = spawn_worker(
                &exe,
                &app_info,
                &app,
                &manifest,
                &sync.config,
                events_tx.clone(),
                &mut backoff,
            )
            .await
        {
            ipc_tx = session.ipc_tx;
            worker = Some(KillOnDrop(session.child));
            // The worker before it answers no more pings.
            sync.unanswered = 0;
            sync.ping(&ipc_tx).await;
        }
        tokio::select! {
            event = events.recv() => {
                if stop_or_refresh(event, &command, &ipc_tx, &mut sync).await? {
                    break;
                }
            }
            _ = heartbeat.tick() => {
                if heartbeat_tick(&mut worker, &command, &ipc_tx, &mut awaiting_status)
                    .await?
                {
                    restart_dead_worker(&mut worker, &mut backoff).await;
                }
            }
            event = events_rx.recv() => {
                handle_worker_event(
                    event,
                    &bus_tx,
                    &command,
                    &mut awaiting_status,
                    &mut worker,
                    &mut sync,
                )
                .await;
            }
            Some(order) = link_rx.recv() => {
                forward_order(order, &command, &ipc_tx, &mut sync).await?;
            }
        }
    }
    Ok(())
}

/// What the supervisor knows about the configuration of its worker.
struct WorkerSync {
    /// The last configuration for the worker, which the next worker starts with.
    config: WorkerConfig,
    /// The pings of the running worker that have no answer yet.
    unanswered: usize,
}

impl WorkerSync {
    /// Sends the configuration of the master to the worker when it changed. The ping after it
    /// tells when the worker uses it.
    async fn refresh(
        &mut self,
        command: &mpsc::Sender<ServerCommand>,
        ipc_tx: &mpsc::Sender<IpcMessage>,
    ) -> anyhow::Result<()> {
        let (reply_tx, mut reply_rx) = mpsc::channel(1);
        command
            .send(ServerCommand::WorkerConfigSnapshot { reply: reply_tx })
            .await?;
        // Most events change nothing that the worker serves, and each configuration makes it
        // reload everything.
        if let Some(current) = reply_rx.recv().await
            && current != self.config
        {
            self.config = current.clone();
            // A worker that is gone gets the configuration when it starts again.
            let _ = ipc_tx.send(IpcMessage::Config(Box::new(current))).await;
            self.ping(ipc_tx).await;
        }
        Ok(())
    }

    async fn ping(&mut self, ipc_tx: &mpsc::Sender<IpcMessage>) {
        let ping = IpcMessage::Command(WorkerCommand::Ping);
        if ipc_tx.send(ping).await.is_ok() {
            self.unanswered += 1;
        }
    }

    /// Takes the answer to a ping. Every configuration has its own ping, so the worker uses the
    /// last configuration once no ping waits for its answer.
    async fn pong(&mut self, command: &mpsc::Sender<ServerCommand>) {
        self.unanswered = self.unanswered.saturating_sub(1);
        if self.unanswered == 0 {
            let challenges = self.config.challenges.clone();
            let _ = command
                .send(ServerCommand::WorkerServes { challenges })
                .await;
        }
    }
}

/// Passes an order of the master to the worker. With a ping the master asks to hear when the
/// worker uses the current configuration, so the ping goes behind that configuration.
async fn forward_order(
    order: WorkerCommand,
    command: &mpsc::Sender<ServerCommand>,
    ipc_tx: &mpsc::Sender<IpcMessage>,
    sync: &mut WorkerSync,
) -> anyhow::Result<()> {
    if order == WorkerCommand::Ping {
        return sync.refresh(command, ipc_tx).await;
    }
    let _ = ipc_tx.send(IpcMessage::Command(order)).await;
    Ok(())
}

/// Starts a worker and returns it. A failed start waits out the backoff and returns `None`,
/// so the loop tries again.
async fn spawn_worker(
    exe: &std::path::Path,
    app_info: &AppInfo,
    app: &AppConfig,
    manifest: &[ListenerFd],
    config: &WorkerConfig,
    events_tx: mpsc::Sender<WorkerEvent>,
    backoff: &mut Duration,
) -> Option<WorkerSession> {
    info!("starting a worker");
    match start_worker(exe, app_info, app, manifest, config, events_tx).await {
        Ok(session) => {
            *backoff = FIRST_BACKOFF;
            Some(session)
        }
        Err(err) => {
            error!(%err, "failed to start a worker, retrying");
            tokio::time::sleep(*backoff).await;
            *backoff = (*backoff * 2).min(MAX_BACKOFF);
            None
        }
    }
}

/// Drops a worker that the heartbeat found dead and waits out the backoff.
async fn restart_dead_worker(worker: &mut Option<KillOnDrop>, backoff: &mut Duration) {
    *worker = None;
    tokio::time::sleep(*backoff).await;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
}

/// Runs one heartbeat. `true` means the worker exited, so the caller restarts it.
async fn heartbeat_tick(
    worker: &mut Option<KillOnDrop>,
    command: &mpsc::Sender<ServerCommand>,
    ipc_tx: &mpsc::Sender<IpcMessage>,
    awaiting_status: &mut bool,
) -> anyhow::Result<bool> {
    let Some(child) = worker.as_mut() else {
        return Ok(false);
    };
    if child.0.try_wait()?.is_some() {
        warn!("the worker exited, restarting it");
        *awaiting_status = false;
        return Ok(true);
    }
    let pid = child.0.id();
    if *awaiting_status {
        warn!("the worker missed its heartbeat answer");
        let _ = command
            .send(ServerCommand::SetWorkerStatus { pid, status: None })
            .await;
    }
    *awaiting_status = ipc_tx
        .send(IpcMessage::Command(WorkerCommand::Status))
        .await
        .is_ok();
    Ok(false)
}

/// Carries one event of the worker into the state of the master.
async fn handle_worker_event(
    event: Option<WorkerEvent>,
    bus_tx: &broadcast::Sender<ServerEvent>,
    command: &mpsc::Sender<ServerCommand>,
    awaiting_status: &mut bool,
    worker: &mut Option<KillOnDrop>,
    sync: &mut WorkerSync,
) {
    match event {
        Some(WorkerEvent::Fatal(reason)) => {
            error!(%reason, "the worker gave up");
            *worker = None;
        }
        // The runtime state that the worker serves flows into the event stream of the master,
        // so the admin API and the WebUI see it.
        Some(WorkerEvent::Event(event)) => {
            let _ = bus_tx.send(event);
        }
        Some(WorkerEvent::Status(status)) => {
            *awaiting_status = false;
            let pid = status.pid;
            let _ = command
                .send(ServerCommand::SetWorkerStatus {
                    pid,
                    status: Some(*status),
                })
                .await;
        }
        // The master lists the quarantine of the worker and sends its webhook.
        Some(WorkerEvent::Quarantined(entry)) => {
            let change = QuarantineChange::Add(entry);
            let _ = command
                .send(ServerCommand::ApplyQuarantine {
                    change,
                    notify: true,
                })
                .await;
        }
        Some(WorkerEvent::Pong) => sync.pong(command).await,
        None => {}
    }
}

/// Sends a changed configuration of the master to the worker. `true` ends the supervisor, because
/// the master shuts down.
async fn stop_or_refresh(
    event: Result<ServerEvent, broadcast::error::RecvError>,
    command: &mpsc::Sender<ServerCommand>,
    ipc_tx: &mpsc::Sender<IpcMessage>,
    sync: &mut WorkerSync,
) -> anyhow::Result<bool> {
    match event {
        Ok(ServerEvent::Shutdown) | Err(broadcast::error::RecvError::Closed) => Ok(true),
        Err(broadcast::error::RecvError::Lagged(_)) => Ok(false),
        Ok(_) => {
            sync.refresh(command, ipc_tx).await?;
            Ok(false)
        }
    }
}

enum IpcMessage {
    Command(WorkerCommand),
    Config(Box<WorkerConfig>),
}

/// Stops the worker even when the supervisor stops early.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One running worker: its process and the tasks that drive its channel.
struct WorkerSession {
    child: Child,
    ipc_tx: mpsc::Sender<IpcMessage>,
}

/// Starts the worker process, sends the handshake and keeps the IPC half.
async fn start_worker(
    exe: &std::path::Path,
    app_info: &AppInfo,
    app: &AppConfig,
    manifest: &[ListenerFd],
    config: &WorkerConfig,
    events_tx: mpsc::Sender<WorkerEvent>,
) -> anyhow::Result<WorkerSession> {
    let (ipc, worker_half) = UnixStream::pair()?;
    let child = worker_command(exe, app_info, worker_half.as_raw_fd())
        .spawn()
        .context("failed to spawn the worker")?;
    std::mem::drop(worker_half);

    let (mut ipc, config, app) = (ipc, config.clone(), app.clone());
    let manifest = manifest
        .iter()
        .map(ListenerFd::try_clone)
        .collect::<std::io::Result<Vec<_>>>()?;
    // The handshake of a worker that starts slowly blocks, so it runs off the runtime.
    let session = tokio::task::spawn_blocking(move || -> anyhow::Result<WorkerSession> {
        handshake(&mut ipc, &app, &manifest, &config)?;
        let (ipc_tx, ipc_rx) = mpsc::channel(16);
        spawn_writer(ipc.try_clone()?, ipc_rx);
        spawn_reader(ipc.try_clone()?, events_tx);
        Ok(WorkerSession { child, ipc_tx })
    })
    .await
    .context("the worker task failed")??;
    Ok(session)
}

/// Builds the worker process command that reads its IPC socket on descriptor 3.
fn worker_command(
    exe: &std::path::Path,
    app_info: &AppInfo,
    ipc_fd: std::os::fd::RawFd,
) -> std::process::Command {
    let mut command = std::process::Command::new(exe);
    command
        .args([
            "worker",
            "--ipc",
            "3",
            "--config-dir",
            &app_info.config_path.display().to_string(),
            "--log-dir",
            &app_info.log_path.display().to_string(),
        ])
        .stdin(std::process::Stdio::null());
    // SAFETY: between fork and exec the closure calls only dup2 and fcntl, which are
    // async-signal-safe, and it allocates nothing.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(move || {
            if libc::dup2(ipc_fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command
}

/// Sends the handshake, the configuration and the descriptors to the worker.
fn handshake(
    ipc: &mut UnixStream,
    app: &AppConfig,
    manifest: &[ListenerFd],
    config: &WorkerConfig,
) -> anyhow::Result<()> {
    let _ = app;
    write_frame(
        ipc,
        &Handshake {
            protocol: PROTOCOL_VERSION,
            listeners: manifest
                .iter()
                .map(|listener| crate::ipc::ListenerMeta {
                    proto: listener.proto,
                    addr: listener.addr,
                })
                .collect(),
        },
    )?;
    write_frame(ipc, config)?;
    super::fdpass::send_fds(
        ipc,
        &manifest
            .iter()
            .map(|listener| listener.fd.as_raw_fd())
            .collect::<Vec<_>>(),
    )?;
    Ok(())
}

/// Writes the messages of the master to the worker on a blocking thread.
fn spawn_writer(mut ipc: UnixStream, mut rx: mpsc::Receiver<IpcMessage>) {
    tokio::task::spawn_blocking(move || {
        while let Some(message) = rx.blocking_recv() {
            let result = match message {
                IpcMessage::Command(command) => write_frame(&mut ipc, &command),
                IpcMessage::Config(config) => write_frame(&mut ipc, &WorkerCommand::Config(config)),
            };
            if let Err(err) = result {
                error!(%err, "failed to write to the worker");
                break;
            }
        }
    });
}

/// Reads the events of the worker on a blocking thread.
fn spawn_reader(mut ipc: UnixStream, tx: mpsc::Sender<WorkerEvent>) {
    tokio::task::spawn_blocking(move || {
        loop {
            match read_frame::<WorkerEvent>(&mut ipc) {
                Ok(event) => {
                    if tx.blocking_send(event).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    info!(%err, "the event channel of the worker ended");
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration with one HTTP-01 challenge.
    fn config(token: &str) -> WorkerConfig {
        WorkerConfig {
            ports: Vec::new(),
            proxies: Vec::new(),
            access_lists: Vec::new(),
            certs: Vec::new(),
            app: AppConfig::default(),
            challenges: crate::certs::challenges::ServedChallenges {
                http: [(token.to_string(), format!("{token}.key"))].into(),
                tls_alpn: Vec::new(),
            },
        }
    }

    /// Answers one request for the configuration of the master.
    async fn answer_snapshot(commands: &mut mpsc::Receiver<ServerCommand>, config: WorkerConfig) {
        let Some(ServerCommand::WorkerConfigSnapshot { reply }) = commands.recv().await else {
            panic!("the supervisor did not ask for the configuration");
        };
        reply.send(config).await.unwrap();
    }

    /// The ACME server checks a challenge right after the master reports it as ready (RFC 8555
    /// section 7.5.1). The answer to the ping before the new configuration proves nothing about it,
    /// so only the last answer counts.
    #[tokio::test]
    async fn the_challenges_count_as_served_after_the_last_ping() {
        let (command, mut commands) = mpsc::channel(4);
        let (ipc_tx, mut ipc_rx) = mpsc::channel(4);
        let mut sync = WorkerSync {
            config: config("old"),
            unanswered: 0,
        };
        sync.ping(&ipc_tx).await;
        let (refreshed, ()) = tokio::join!(
            sync.refresh(&command, &ipc_tx),
            answer_snapshot(&mut commands, config("new"))
        );
        refreshed.unwrap();

        // The ping goes behind the configuration that it proves.
        let ping =
            |message: IpcMessage| matches!(message, IpcMessage::Command(WorkerCommand::Ping));
        assert!(ping(ipc_rx.recv().await.unwrap()));
        let sent = ipc_rx.recv().await.unwrap();
        assert!(matches!(sent, IpcMessage::Config(sent) if *sent == config("new")));
        assert!(ping(ipc_rx.recv().await.unwrap()));

        sync.pong(&command).await;
        assert!(commands.try_recv().is_err());
        sync.pong(&command).await;
        let served = commands.try_recv().unwrap();
        assert!(
            matches!(served, ServerCommand::WorkerServes { challenges } if challenges == config("new").challenges)
        );
    }
}
