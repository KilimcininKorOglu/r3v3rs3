//! Supervises the worker process that serves the ports of this master.
//!
//! The supervisor owns the IPC half of the worker. It restarts the worker with a backoff when it
//! dies or hangs, sends the current configuration and the new listening sockets whenever the state
//! changes, and asks for its status as a heartbeat. The server of the master opens and closes the
//! sockets.

use crate::args::LogArgs;
use crate::command::ServerCommand;
use crate::fdmanifest::ListenerFd;
use crate::ipc::{
    Handshake, ListenerMeta, PROTOCOL_VERSION, QuarantineChange, WorkerCommand, WorkerConfig,
    WorkerEvent, WorkerSnapshot, read_frame, write_frame,
};
use crate::server::ServerEvent;
use anyhow::Context;
use r3v3rs3_api::app::AppInfo;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tracing::{error, info, warn};

/// The master asks the worker for its status in this interval.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// A worker hangs when it leaves this many status requests in a row without an answer. That takes
/// 45 seconds, as long as a worker waits for a silent master.
const MAX_UNANSWERED: u32 = 3;

/// The same before the first answer. A worker that starts on a busy host needs more time.
const MAX_UNANSWERED_AT_START: u32 = 8;

/// The first restart delay. It doubles up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// The worker limits its drain with `shutdown_graceful_timeout`. The master gives it this much more
/// time to get the order and to end.
const STOP_MARGIN: Duration = Duration::from_secs(2);

/// How often the master looks whether a worker that it stops has ended.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The program of the worker process and what it gets on its command line.
pub struct WorkerProgram {
    pub exe: std::path::PathBuf,
    /// Names the configuration and the log directory.
    pub app_info: AppInfo,
    /// The log settings of the master, so the worker writes to the same files.
    pub logging: LogArgs,
}

/// Runs the supervisor until the master shuts down and the worker finished its requests.
pub fn run(
    bus_tx: broadcast::Sender<ServerEvent>,
    command: mpsc::Sender<ServerCommand>,
    program: WorkerProgram,
) -> impl Future<Output = anyhow::Result<()>> + Send {
    // The caller waits for this future at the stop, so a stop before its first poll must not get
    // lost.
    let events = bus_tx.subscribe();
    let stop = stopped(bus_tx.subscribe());
    async move {
        let mut worker = Worker::default();
        // The loop reads no event while it starts a worker or waits out the backoff, which takes up
        // to a minute.
        let result = tokio::select! {
            result = supervise(&mut worker, events, bus_tx, command, program) => result,
            () = stop => Ok(()),
        };
        worker.stop().await;
        result
    }
}

/// Waits for the shutdown of the master.
async fn stopped(mut events: broadcast::Receiver<ServerEvent>) {
    while !is_stop(&events.recv().await) {}
}

fn is_stop(event: &Result<ServerEvent, broadcast::error::RecvError>) -> bool {
    matches!(
        event,
        Ok(ServerEvent::Shutdown) | Err(broadcast::error::RecvError::Closed)
    )
}

/// The running worker with its channels. Every worker gets new ones, so no message of the worker
/// before it counts for this one.
struct Worker {
    child: Option<KillOnDrop>,
    /// The messages for the worker. The channel has no limit, so a worker that reads nothing never
    /// holds up the supervisor. The heartbeat replaces such a worker, which ends the channel.
    ipc_tx: mpsc::UnboundedSender<IpcMessage>,
    /// The events of the worker. The channel ends with the worker.
    events_rx: mpsc::Receiver<WorkerEvent>,
    sync: WorkerSync,
    heartbeat: Heartbeat,
}

impl Default for Worker {
    /// No worker: both channels are closed.
    fn default() -> Self {
        let (ipc_tx, _) = mpsc::unbounded_channel();
        let (_, events_rx) = mpsc::channel(1);
        Self {
            child: None,
            ipc_tx,
            events_rx,
            sync: WorkerSync::default(),
            heartbeat: Heartbeat::default(),
        }
    }
}

/// The status requests that the worker did not answer yet.
#[derive(Default)]
struct Heartbeat {
    /// The requests since the last answer.
    unanswered: u32,
    /// Whether this worker ever answered.
    answered: bool,
}

impl Heartbeat {
    fn is_hung(&self) -> bool {
        let limit = if self.answered {
            MAX_UNANSWERED
        } else {
            MAX_UNANSWERED_AT_START
        };
        self.unanswered >= limit
    }
}

impl Worker {
    /// Runs one heartbeat. `false` means that the worker ended or hangs, so the caller restarts it.
    async fn heartbeat_tick(
        &mut self,
        command: &mpsc::Sender<ServerCommand>,
    ) -> anyhow::Result<bool> {
        let Some(child) = &mut self.child else {
            return Ok(false);
        };
        if child.0.try_wait()?.is_some() {
            warn!("the worker exited, restarting it");
            return Ok(false);
        }
        if self.heartbeat.is_hung() {
            error!("the worker gives no answer, restarting it");
            return Ok(false);
        }
        if self.heartbeat.unanswered > 0 {
            warn!("the worker missed its heartbeat answer");
            let pid = child.0.id();
            let _ = command
                .send(ServerCommand::SetWorkerStatus { pid, status: None })
                .await;
        }
        // A request that nobody reads any more stays unanswered.
        let _ = self.ipc_tx.send(IpcMessage::Command(WorkerCommand::Status));
        self.heartbeat.unanswered += 1;
        Ok(true)
    }

    /// Kills a worker that hangs, removes one that ended, and waits out the backoff.
    async fn end(&mut self, backoff: &mut Duration) {
        *self = Self::default();
        wait_out(backoff).await;
    }

    /// Orders the worker down and waits until it answered its running requests. A worker that does
    /// not end in time is killed.
    async fn stop(self) {
        let Self {
            child: Some(mut child),
            ipc_tx,
            events_rx,
            sync: WorkerSync {
                sent: Some(sent), ..
            },
            ..
        } = self
        else {
            return;
        };
        // Nobody reads the events of the worker any more. A write of the worker then fails instead
        // of waiting for space.
        drop(events_rx);
        let timeout = sent.config.app.shutdown_graceful_timeout;
        let limit = timeout.saturating_add(STOP_MARGIN);
        match tokio::time::timeout(limit, drain(&mut child, ipc_tx)).await {
            Ok(Ok(())) => info!("the worker ended"),
            Ok(Err(err)) => error!(%err, "failed to wait for the worker"),
            Err(_) => warn!("the worker did not end in time, killing it"),
        }
    }
}

/// Orders the worker down and waits for its end.
async fn drain(
    child: &mut KillOnDrop,
    ipc_tx: mpsc::UnboundedSender<IpcMessage>,
) -> std::io::Result<()> {
    // A failed send means that the worker is gone.
    let _ = ipc_tx.send(IpcMessage::Command(WorkerCommand::Drain));
    drop(ipc_tx);
    while child.0.try_wait()?.is_none() {
        tokio::time::sleep(STOP_POLL_INTERVAL).await;
    }
    Ok(())
}

/// Serves the listeners through one worker at a time until the master shuts down.
async fn supervise(
    worker: &mut Worker,
    mut events: broadcast::Receiver<ServerEvent>,
    bus_tx: broadcast::Sender<ServerEvent>,
    command: mpsc::Sender<ServerCommand>,
    program: WorkerProgram,
) -> anyhow::Result<()> {
    // The workers serve the ports, so this process stops accepting.
    command.send(ServerCommand::SuspendListeners).await?;
    let mut backoff = FIRST_BACKOFF;
    let (link_tx, mut link_rx) = mpsc::channel::<WorkerCommand>(64);
    command
        .send(ServerCommand::SetWorkerLink { sender: link_tx })
        .await?;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        if worker.child.is_none() {
            spawn_worker(worker, &program, &command, &mut backoff).await;
            continue;
        }
        let runs = tokio::select! {
            event = events.recv() => {
                if stop_or_refresh(event, &command, &worker.ipc_tx, &mut worker.sync).await {
                    break;
                }
                true
            }
            _ = heartbeat.tick() => worker.heartbeat_tick(&command).await?,
            event = worker.events_rx.recv() => {
                handle_worker_event(event, &bus_tx, &command, worker, &mut backoff).await
            }
            Some(order) = link_rx.recv() => {
                forward_order(order, &command, &worker.ipc_tx, &mut worker.sync).await;
                true
            }
        };
        if !runs {
            worker.end(&mut backoff).await;
        }
    }
    Ok(())
}

/// Waits for the backoff and doubles it for the next time.
async fn wait_out(backoff: &mut Duration) {
    tokio::time::sleep(*backoff).await;
    *backoff = (*backoff * 2).min(MAX_BACKOFF);
}

/// Asks the server for what a worker must serve now. `None` means that the server stopped.
async fn snapshot(command: &mpsc::Sender<ServerCommand>) -> Option<WorkerSnapshot> {
    let (reply_tx, mut reply_rx) = mpsc::channel(1);
    command
        .send(ServerCommand::WorkerConfigSnapshot { reply: reply_tx })
        .await
        .ok()?;
    reply_rx.recv().await
}

fn metas(listeners: &[Arc<ListenerFd>]) -> Vec<ListenerMeta> {
    listeners
        .iter()
        .map(|listener| ListenerMeta::from(&**listener))
        .collect()
}

/// What the supervisor knows about the state of its worker.
#[derive(Default)]
struct WorkerSync {
    /// What the running worker got last. `None` without a worker.
    sent: Option<Sent>,
    /// The pings of the running worker that have no answer yet.
    unanswered: usize,
}

/// The configuration and the listening sockets of a worker.
#[derive(PartialEq)]
struct Sent {
    config: WorkerConfig,
    listeners: Vec<ListenerMeta>,
}

impl WorkerSync {
    /// Sends the configuration and the new sockets of the master to the worker when they changed.
    /// The ping after them tells when the worker uses them.
    async fn refresh(
        &mut self,
        command: &mpsc::Sender<ServerCommand>,
        ipc_tx: &mpsc::UnboundedSender<IpcMessage>,
    ) {
        // The next worker starts with the state of that time.
        let Some(sent) = &self.sent else {
            return;
        };
        // The worker gets every quarantine change as a command.
        let Some(WorkerSnapshot {
            config, listeners, ..
        }) = snapshot(command).await
        else {
            return;
        };
        let current = Sent {
            config,
            listeners: metas(&listeners),
        };
        // Most events change nothing that the worker serves, and each configuration makes it
        // reload everything.
        if current == *sent {
            return;
        }
        let new = listeners
            .into_iter()
            .filter(|listener| !sent.listeners.contains(&ListenerMeta::from(&**listener)))
            .collect::<Vec<_>>();
        // A worker that is gone gets the state when it starts again.
        if !new.is_empty() {
            let _ = ipc_tx.send(IpcMessage::Listeners(new));
        }
        let config = Box::new(current.config.clone());
        let _ = ipc_tx.send(IpcMessage::Config(config));
        self.sent = Some(current);
        self.ping(ipc_tx);
    }

    fn ping(&mut self, ipc_tx: &mpsc::UnboundedSender<IpcMessage>) {
        let ping = IpcMessage::Command(WorkerCommand::Ping);
        if ipc_tx.send(ping).is_ok() {
            self.unanswered += 1;
        }
    }

    /// Takes the answer to a ping. Every configuration has its own ping, so the worker uses the
    /// last configuration once no ping waits for its answer.
    async fn pong(&mut self, command: &mpsc::Sender<ServerCommand>) {
        self.unanswered = self.unanswered.saturating_sub(1);
        if self.unanswered == 0
            && let Some(sent) = &self.sent
        {
            let _ = command
                .send(ServerCommand::WorkerServes {
                    challenges: sent.config.challenges.clone(),
                    listeners: sent.listeners.clone(),
                })
                .await;
        }
    }
}

/// Passes an order of the master to the worker. With a ping the master asks to hear when the
/// worker uses the current configuration, so the ping goes behind that configuration.
async fn forward_order(
    order: WorkerCommand,
    command: &mpsc::Sender<ServerCommand>,
    ipc_tx: &mpsc::UnboundedSender<IpcMessage>,
    sync: &mut WorkerSync,
) {
    if order == WorkerCommand::Ping {
        return sync.refresh(command, ipc_tx).await;
    }
    let _ = ipc_tx.send(IpcMessage::Command(order));
}

/// Starts a worker with the current state of the master. A failed start waits out the backoff, so
/// the loop tries again. Only an answer of the worker resets the backoff.
async fn spawn_worker(
    worker: &mut Worker,
    program: &WorkerProgram,
    command: &mpsc::Sender<ServerCommand>,
    backoff: &mut Duration,
) {
    info!("starting a worker");
    match start_worker(program, command).await {
        Ok(started) => *worker = started,
        Err(err) => {
            error!(%err, "failed to start a worker, retrying");
            wait_out(backoff).await;
        }
    }
}

/// Carries one event of the worker into the state of the master. `false` means that the worker
/// ended, so the caller restarts it.
async fn handle_worker_event(
    event: Option<WorkerEvent>,
    bus_tx: &broadcast::Sender<ServerEvent>,
    command: &mpsc::Sender<ServerCommand>,
    worker: &mut Worker,
    backoff: &mut Duration,
) -> bool {
    match event {
        None => {
            warn!("the worker closed its channel, restarting it");
            return false;
        }
        Some(WorkerEvent::Fatal(reason)) => {
            error!(%reason, "the worker gave up");
            return false;
        }
        // The runtime state that the worker serves flows into the event stream of the master,
        // so the admin API and the WebUI see it.
        Some(WorkerEvent::Event(event)) => {
            let _ = bus_tx.send(event);
        }
        Some(WorkerEvent::Status(status)) => {
            worker.heartbeat = Heartbeat {
                unanswered: 0,
                answered: true,
            };
            *backoff = FIRST_BACKOFF;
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
        Some(WorkerEvent::Pong) => worker.sync.pong(command).await,
    }
    true
}

/// Sends a changed configuration of the master to the worker. `true` ends the supervisor, because
/// the master shuts down.
async fn stop_or_refresh(
    event: Result<ServerEvent, broadcast::error::RecvError>,
    command: &mpsc::Sender<ServerCommand>,
    ipc_tx: &mpsc::UnboundedSender<IpcMessage>,
    sync: &mut WorkerSync,
) -> bool {
    let stops = is_stop(&event);
    if !stops && event.is_ok() {
        sync.refresh(command, ipc_tx).await;
    }
    stops
}

enum IpcMessage {
    /// The first message, which a worker reads before every other one.
    Handover(Box<WorkerSnapshot>),
    Command(WorkerCommand),
    Config(Box<WorkerConfig>),
    Listeners(Vec<Arc<ListenerFd>>),
}

/// Stops the worker even when the supervisor stops early.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts the worker process and the tasks that drive its channel. The state of the master is the
/// first message, and the ping after it tells when the worker uses it.
async fn start_worker(
    program: &WorkerProgram,
    command: &mpsc::Sender<ServerCommand>,
) -> anyhow::Result<Worker> {
    let snapshot = snapshot(command)
        .await
        .context("the server did not answer the configuration request")?;
    let (ipc, worker_half) = UnixStream::pair()?;
    let writer = ipc.try_clone()?;
    let child = worker_command(program, worker_half.as_raw_fd())
        .spawn()
        .map(KillOnDrop)
        .context("failed to spawn the worker")?;
    std::mem::drop(worker_half);

    let (ipc_tx, ipc_rx) = mpsc::unbounded_channel();
    let (events_tx, events_rx) = mpsc::channel(16);
    spawn_writer(writer, ipc_rx);
    spawn_reader(ipc, events_tx);
    let mut sync = WorkerSync {
        sent: Some(Sent {
            config: snapshot.config.clone(),
            listeners: metas(&snapshot.listeners),
        }),
        unanswered: 0,
    };
    // A worker that is gone closes the other channel, which restarts it.
    let _ = ipc_tx.send(IpcMessage::Handover(Box::new(snapshot)));
    sync.ping(&ipc_tx);
    Ok(Worker {
        child: Some(child),
        ipc_tx,
        events_rx,
        sync,
        heartbeat: Heartbeat::default(),
    })
}

/// Builds the worker process command that reads its IPC socket on descriptor 3.
fn worker_command(program: &WorkerProgram, ipc_fd: std::os::fd::RawFd) -> std::process::Command {
    let app_info = &program.app_info;
    let mut command = std::process::Command::new(&program.exe);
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
        .args(program.logging.to_flags())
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
fn hand_over(ipc: &mut UnixStream, snapshot: &WorkerSnapshot) -> std::io::Result<()> {
    write_frame(
        ipc,
        &Handshake {
            protocol: PROTOCOL_VERSION,
            listeners: metas(&snapshot.listeners),
            quarantined: snapshot.quarantined.clone(),
        },
    )?;
    write_frame(ipc, &snapshot.config)?;
    send_sockets(ipc, &snapshot.listeners)
}

/// Sends the new listening sockets of the master with the command that announces them.
fn write_listeners(ipc: &mut UnixStream, listeners: &[Arc<ListenerFd>]) -> std::io::Result<()> {
    write_frame(ipc, &WorkerCommand::Listeners(metas(listeners)))?;
    send_sockets(ipc, listeners)
}

fn send_sockets(ipc: &UnixStream, listeners: &[Arc<ListenerFd>]) -> std::io::Result<()> {
    let fds = listeners
        .iter()
        .map(|listener| listener.raw_fd())
        .collect::<Vec<_>>();
    super::fdpass::send_fds(ipc, &fds)
}

/// Writes the messages of the master to the worker on a blocking thread.
fn spawn_writer(mut ipc: UnixStream, mut rx: mpsc::UnboundedReceiver<IpcMessage>) {
    tokio::task::spawn_blocking(move || {
        while let Some(message) = rx.blocking_recv() {
            let result = match message {
                IpcMessage::Handover(snapshot) => hand_over(&mut ipc, &snapshot),
                IpcMessage::Command(command) => write_frame(&mut ipc, &command),
                IpcMessage::Config(config) => write_frame(&mut ipc, &WorkerCommand::Config(config)),
                IpcMessage::Listeners(listeners) => write_listeners(&mut ipc, &listeners),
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
    use crate::fdmanifest::ListenerProto;
    use r3v3rs3_api::app::AppConfig;

    /// The worker program `exe` with `dir` as its configuration and log directory.
    fn program(exe: std::path::PathBuf, dir: &std::path::Path) -> WorkerProgram {
        WorkerProgram {
            exe,
            app_info: crate::config::app_info("0.0.0-test", dir, dir),
            logging: LogArgs::default(),
        }
    }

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
            panels: Vec::new(),
        }
    }

    /// A worker that got the configuration and no socket.
    fn synced(config: WorkerConfig) -> WorkerSync {
        WorkerSync {
            sent: Some(Sent {
                config,
                listeners: Vec::new(),
            }),
            unanswered: 0,
        }
    }

    fn snapshot_of(config: WorkerConfig, listeners: Vec<Arc<ListenerFd>>) -> WorkerSnapshot {
        WorkerSnapshot {
            config,
            listeners,
            quarantined: Vec::new(),
        }
    }

    /// Answers one request for the state of the master.
    async fn answer_snapshot(
        commands: &mut mpsc::Receiver<ServerCommand>,
        config: WorkerConfig,
        listeners: Vec<Arc<ListenerFd>>,
    ) {
        let Some(ServerCommand::WorkerConfigSnapshot { reply }) = commands.recv().await else {
            panic!("the supervisor did not ask for the configuration");
        };
        let snapshot = snapshot_of(config, listeners);
        reply.send(snapshot).await.unwrap();
    }

    fn is_ping(message: IpcMessage) -> bool {
        matches!(message, IpcMessage::Command(WorkerCommand::Ping))
    }

    /// A port that could not open gets its socket later, without a change of its settings. The
    /// worker must get that socket, or the clients wait in its queue for ever. The socket goes
    /// before the configuration that uses it, and the ping behind both proves them.
    #[tokio::test]
    async fn a_socket_that_opens_later_reaches_the_worker() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let listener = Arc::new(ListenerFd::new(ListenerProto::Tcp, addr, socket.into()));
        let meta = ListenerMeta::from(&*listener);
        let (command, mut commands) = mpsc::channel(4);
        let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel();
        let mut sync = synced(config("same"));

        tokio::join!(
            sync.refresh(&command, &ipc_tx),
            answer_snapshot(&mut commands, config("same"), vec![listener.clone()])
        );
        let sent = ipc_rx.recv().await.unwrap();
        assert!(matches!(sent, IpcMessage::Listeners(sent) if metas(&sent) == [meta.clone()]));
        let sent = ipc_rx.recv().await.unwrap();
        assert!(matches!(sent, IpcMessage::Config(sent) if *sent == config("same")));
        assert!(is_ping(ipc_rx.recv().await.unwrap()));

        sync.pong(&command).await;
        let served = commands.try_recv().unwrap();
        assert!(
            matches!(served, ServerCommand::WorkerServes { listeners, .. } if listeners == [meta])
        );

        // The worker has the socket now, so it does not get it twice.
        tokio::join!(
            sync.refresh(&command, &ipc_tx),
            answer_snapshot(&mut commands, config("same"), vec![listener])
        );
        assert!(ipc_rx.try_recv().is_err());
    }

    /// A stop of the master is no error of the supervisor. An event that the supervisor reads
    /// after the server ended has no configuration to send, and the stop comes right behind it.
    #[tokio::test]
    async fn a_change_right_before_the_stop_ends_without_an_error() {
        let (command, commands) = mpsc::channel(1);
        drop(commands);
        let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel();
        let mut sync = synced(config("last"));
        let change = ServerEvent::AppConfigUpdated {
            config: Box::new(AppConfig::default()),
        };
        let stops = stop_or_refresh(Ok(change), &command, &ipc_tx, &mut sync).await;
        assert!(!stops);
        let stops = stop_or_refresh(Ok(ServerEvent::Shutdown), &command, &ipc_tx, &mut sync).await;
        assert!(stops);
        assert!(ipc_rx.try_recv().is_err(), "the worker got a message");
    }

    /// A stop waits for the running requests only. Without a worker none runs, so the stop does not
    /// wait for the next start of a worker, which comes up to a minute later.
    #[tokio::test]
    async fn a_stop_does_not_wait_for_the_next_start_of_a_worker() {
        let (events, _) = broadcast::channel(4);
        let (command, mut commands) = mpsc::channel(4);
        let exe = std::path::PathBuf::from("/nonexistent/r3-server");
        let program = program(exe, std::path::Path::new("/nonexistent"));
        let supervisor = tokio::spawn(run(events.clone(), command, program));
        // The start of the worker fails after this answer.
        while let Some(command) = commands.recv().await {
            if let ServerCommand::WorkerConfigSnapshot { reply } = command {
                let snapshot = snapshot_of(config("first"), Vec::new());
                reply.send(snapshot).await.unwrap();
                break;
            }
        }
        events.send(ServerEvent::Shutdown).unwrap();
        tokio::time::timeout(FIRST_BACKOFF / 2, supervisor)
            .await
            .expect("the stop waits for the next start of a worker")
            .unwrap()
            .unwrap();
    }

    /// The drain time is a setting. The longest one means no limit, and the stop must not end with a
    /// panic, because the worker then loses its running requests.
    #[tokio::test]
    async fn the_longest_drain_time_waits_for_the_worker() {
        let mut config = config("last");
        config.app.shutdown_graceful_timeout = Duration::MAX;
        let child = std::process::Command::new("true").spawn().unwrap();
        let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel();
        let worker = Worker {
            child: Some(KillOnDrop(child)),
            ipc_tx,
            sync: synced(config),
            ..Worker::default()
        };
        worker.stop().await;
        let order = ipc_rx.recv().await.unwrap();
        assert!(matches!(order, IpcMessage::Command(WorkerCommand::Drain)));
    }

    /// The supervisor of a worker that hangs: its process runs, but it reads no message. It gives no
    /// answer, or only one right after its start. Every start adds a line to a file.
    struct Hanging {
        dir: std::path::PathBuf,
        events: broadcast::Sender<ServerEvent>,
        commands: mpsc::Receiver<ServerCommand>,
        supervisor: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    impl Hanging {
        fn start(answer: Option<WorkerEvent>) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let dir = std::env::temp_dir().join(format!("r3v3rs3-hang-{}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut frame = Vec::new();
            if let Some(answer) = answer {
                write_frame(&mut frame, &answer).unwrap();
            }
            std::fs::write(dir.join("answer"), frame).unwrap();
            let exe = dir.join("worker.sh");
            let script = "#!/bin/sh\ndir=\"${0%/*}\"\necho started >> \"$dir/starts\"\n\
                          cat \"$dir/answer\" >&3\nexec sleep 600\n";
            std::fs::write(&exe, script).unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
            let (events, _) = broadcast::channel(4);
            let (command, commands) = mpsc::channel(4);
            let supervisor = tokio::spawn(run(events.clone(), command, program(exe, &dir)));
            Self {
                dir,
                events,
                commands,
                supervisor,
            }
        }

        /// Answers the next request for the state of the master.
        async fn answer_next_snapshot(&mut self, config: WorkerConfig) {
            while let Some(command) = self.commands.recv().await {
                if let ServerCommand::WorkerConfigSnapshot { reply } = command {
                    let snapshot = snapshot_of(config, Vec::new());
                    // A start that took too long asks again.
                    let _ = reply.send(snapshot).await;
                    return;
                }
            }
        }

        /// Lets `seconds` pass for the supervisor and answers its requests with `config`. Every
        /// second takes 20 ms, in which the worker process runs.
        async fn pass(&mut self, seconds: u32, config: &WorkerConfig) {
            for _ in 0..seconds {
                tokio::time::advance(Duration::from_secs(1)).await;
                while futures::FutureExt::now_or_never(self.answer_next_snapshot(config.clone()))
                    .is_some()
                {}
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn starts(&self) -> usize {
            match std::fs::read_to_string(self.dir.join("starts")) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
                starts => starts.unwrap().lines().count(),
            }
        }

        /// Ends the supervisor, which kills its worker.
        async fn stop(self) {
            self.supervisor.abort();
            assert!(self.supervisor.await.unwrap_err().is_cancelled());
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    /// Checks that a worker that hangs is replaced within a minute after `patience` seconds, and not
    /// before, because a worker that is only slow still serves its connections.
    async fn check_replacement(answer: Option<WorkerEvent>, config: WorkerConfig, patience: u32) {
        tokio::time::pause();
        let mut hanging = Hanging::start(answer);
        hanging.pass(patience, &config).await;
        let early = hanging.starts();
        hanging.pass(60, &config).await;
        let late = hanging.starts();
        hanging.stop().await;
        assert_eq!(early, 1, "a slow worker was replaced");
        assert!(late >= 2, "the worker that hangs was not replaced");
    }

    /// Requirement: the ports are served again when the worker hangs. Its process does not end by
    /// itself, so the master must replace it. A worker waits 45 seconds for a silent master, and
    /// the master waits as long for a silent worker.
    #[tokio::test]
    async fn a_worker_that_hangs_is_replaced() {
        let status = crate::ipc::WorkerStatus {
            pid: 1,
            uptime_secs: 0,
            open_connections: 0,
            counters: Default::default(),
        };
        let answer = WorkerEvent::Status(Box::new(status));
        check_replacement(Some(answer), config("small"), 40).await;
    }

    /// The same for a worker that hangs before it read its first configuration. That configuration
    /// is larger than the buffer of the socket, so the master cannot write all of it. A start on a
    /// busy host took more than 30 seconds, so a worker gets more time for its first answer.
    #[tokio::test]
    async fn a_worker_that_hangs_at_its_start_is_replaced() {
        let config = config(&"x".repeat(4 * 1024 * 1024));
        check_replacement(None, config, 100).await;
    }

    /// Requirement: a worker that reads nothing holds up nothing in the master. The supervisor asks
    /// for the state after each change, also when the messages for the worker pile up.
    #[tokio::test]
    async fn a_worker_that_reads_nothing_does_not_block_the_supervisor() {
        let mut hanging = Hanging::start(None);
        hanging.answer_next_snapshot(config("first")).await;
        let mut followed = 0;
        for change in 0..40 {
            let event = ServerEvent::AppConfigUpdated {
                config: Box::new(AppConfig::default()),
            };
            hanging.events.send(event).unwrap();
            let config = config(&format!("{change}{}", "x".repeat(256 * 1024)));
            let answer = hanging.answer_next_snapshot(config);
            if tokio::time::timeout(Duration::from_secs(5), answer)
                .await
                .is_err()
            {
                break;
            }
            followed += 1;
        }
        hanging.stop().await;
        assert_eq!(followed, 40, "the supervisor waits for the worker");
    }

    /// The ACME server checks a challenge right after the master reports it as ready (RFC 8555
    /// section 7.5.1). The answer to the ping before the new configuration proves nothing about it,
    /// so only the last answer counts.
    #[tokio::test]
    async fn the_challenges_count_as_served_after_the_last_ping() {
        let (command, mut commands) = mpsc::channel(4);
        let (ipc_tx, mut ipc_rx) = mpsc::unbounded_channel();
        let mut sync = synced(config("old"));
        sync.ping(&ipc_tx);
        tokio::join!(
            sync.refresh(&command, &ipc_tx),
            answer_snapshot(&mut commands, config("new"), Vec::new())
        );

        // The ping goes behind the configuration that it proves.
        assert!(is_ping(ipc_rx.recv().await.unwrap()));
        let sent = ipc_rx.recv().await.unwrap();
        assert!(matches!(sent, IpcMessage::Config(sent) if *sent == config("new")));
        assert!(is_ping(ipc_rx.recv().await.unwrap()));

        sync.pong(&command).await;
        assert!(commands.try_recv().is_err());
        sync.pong(&command).await;
        let served = commands.try_recv().unwrap();
        assert!(
            matches!(served, ServerCommand::WorkerServes { challenges, .. } if challenges == config("new").challenges)
        );
    }
}
