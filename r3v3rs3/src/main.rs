#![forbid(unsafe_code)]

use anyhow::Context as _;
use clap::Parser;
use directories::ProjectDirs;
use r3v3rs3::agent::client::{AgentClient, AgentTiming};
use r3v3rs3::agent::compose::AgentCompose;
use r3v3rs3::agent::executor::Executor;
use r3v3rs3::agent::token::EnrollmentToken;
use r3v3rs3::args::{AgentArgs, Command, LogArgs, StartArgs};
use r3v3rs3::build::compose::DockerCompose;
use r3v3rs3::command::{SERVER_TIMEOUT, ServerCommand};
use r3v3rs3::config::new_appinfo;
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage;
use r3v3rs3::fdmanifest::ListenerFd;
use r3v3rs3::log::DatabaseLayer;
use r3v3rs3::platform::dr_restore::{apply_pending_restore, discard_uploads, has_pending_restore};
use r3v3rs3::running::RunningWork;
use r3v3rs3::runtime::docker::DockerCli;
use r3v3rs3::security::AutoQuarantineTracker;
use r3v3rs3::server::supervisor::WorkerProgram;
use r3v3rs3::server::upgrade::{Handover, Inherited, ProcessRequest, UPGRADE_IPC_FD};
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3_api::app::{AppConfig, AppInfo};
use r3v3rs3_api::auth::MIN_PASSWORD_LENGTH;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{error, info};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{self, FilterExt};
use tracing_subscriber::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Every subcommand (the agent and the worker too) reports and compares the release version.
    r3v3rs3::init();
    // The provider pins the key exchange groups of every TLS config, including the post-quantum
    // X25519MLKEM768 hybrid.
    tokio_rustls::rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("failed to install the rustls crypto provider");
    let args = r3v3rs3::args::Cli::parse();
    let exe_args: Vec<String> = std::env::args().skip(1).collect();

    match args.command {
        Command::Start(args) => start(args, exe_args).await?,
        Command::AddUser(args) => add_user(args).await?,
        Command::Agent(args) => agent(args).await?,
        Command::Worker(args) => worker(args).await?,
        Command::DisasterRecovery(args) => disaster_recovery_cli(args).await?,
        Command::Unblock(args) => unblock(args).await?,
    }

    Ok(())
}

/// Asks the running server over its local control socket to release an address.
async fn unblock(args: r3v3rs3::args::UnblockArgs) -> anyhow::Result<()> {
    let config_dir = get_config_dir(args.config_dir)?;
    let result = r3v3rs3::admin::control::request_unblock(&config_dir, args.ip).await?;
    println!("{} released: {result}", args.ip);
    Ok(())
}

/// Enrolls the agent at its first start, then holds its connection to the master until SIGINT.
async fn agent(args: AgentArgs) -> anyhow::Result<()> {
    // A service manager writes the output to a file or the journal, which shows no colors.
    tracing_subscriber::fmt()
        .with_max_level(args.log_level)
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let data_dir = match args.data_dir {
        Some(dir) => dir,
        None => ProjectDirs::from("", "", "r3v3rs3")
            .ok_or_else(|| {
                anyhow::anyhow!("failed to get project directories, try setting --data-dir")
            })?
            .data_dir()
            .join("agent"),
    };
    let token = args
        .token
        .as_deref()
        .map(str::parse::<EnrollmentToken>)
        .transpose()?;
    let docker_config = r3v3rs3::build::buildkit::docker_config_dir(&data_dir).await?;
    let runtime = Arc::new(
        r3v3rs3::platform::docker_runtime(&args.docker)?.with_cli(DockerCli {
            docker_host: args.docker.clone(),
            work_dir: data_dir.join("builds"),
            docker_config: docker_config.clone(),
        }),
    );
    let compose = AgentCompose::new(
        Arc::new(DockerCompose::new(args.docker).with_docker_config(docker_config)),
        data_dir.join("compose"),
    );
    let executor = Executor::new(runtime, compose);
    let client = AgentClient::new(args.master, data_dir, AgentTiming::default(), executor);
    let identity = client.identity(token.as_ref()).await?;
    info!(target = %identity.target, "the agent starts");
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to install the SIGTERM handler")?;
    tokio::select! {
        result = client.run(&identity) => result,
        _ = tokio::signal::ctrl_c() => {
            info!("received ctrl-c signal");
            Ok(())
        }
        _ = sigterm.recv() => {
            info!("received sigterm signal");
            Ok(())
        }
    }
}

/// Serves the listeners that a master process hands over over the IPC socket.
async fn worker(args: r3v3rs3::args::WorkerArgs) -> anyhow::Result<()> {
    let config_dir = get_config_dir(args.config_dir)?;
    let log_dir = get_log_dir(args.log_dir)?;
    r3v3rs3::server::worker::ensure_dirs(&config_dir, &log_dir)?;
    let logs = init_logging(&args.logging, &log_dir).await?;
    let result = run_worker(args.ipc, &config_dir, &log_dir).await;
    logs.finish().await;
    result
}

/// Serves until the master orders the end, or until a stop signal without a master.
async fn run_worker(
    ipc: std::os::fd::RawFd,
    config_dir: &Path,
    log_dir: &Path,
) -> anyhow::Result<()> {
    info!("the worker starts");
    let stopped = stop_signal_without_master()?;
    tokio::select! {
        result = r3v3rs3::server::worker::run(ipc, config_dir, log_dir) => result,
        () = stopped => {
            info!("received a stop signal, and the master is gone");
            Ok(())
        }
    }
}

/// systemd and a terminal send their stop signal to the worker too, and its default action ends the
/// running requests. The master orders the worker down, so the signal counts only without a master.
/// Then the worker ends at once, because systemd starts the service again after its last process.
fn stop_signal_without_master() -> anyhow::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let master = std::os::unix::process::parent_id();
    let mut interrupt =
        signal(SignalKind::interrupt()).context("failed to install the SIGINT handler")?;
    let mut terminate =
        signal(SignalKind::terminate()).context("failed to install the SIGTERM handler")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        wait_for_end_of(master).await;
    })
}

/// Reads the server config. Uses SqliteStorage if present or migrates from config.toml.
async fn read_local_config(config_dir: &Path) -> anyhow::Result<AppConfig> {
    SqliteStorage::read_local_config(config_dir).await
}

/// The writers of the log file, the access log file and the log database. The process keeps them
/// until its end, because every later line is lost.
struct LogWriters {
    /// A dropped guard writes the waiting lines and ends its writer.
    files: (Option<WorkerGuard>, Option<WorkerGuard>),
    database: DatabaseLayer,
}

impl LogWriters {
    /// Writes everything that waits.
    async fn finish(self) {
        self.database.flush().await;
        drop(self.files);
    }
}

/// Starts the log file, the access log file and the log database.
async fn init_logging(args: &LogArgs, log_dir: &Path) -> anyhow::Result<LogWriters> {
    let (log, log_guard) = r3v3rs3::log::create_layer(
        log_dir,
        args.log.clone(),
        "r3v3rs3.log",
        args.log_level,
        args.log_format,
    )?;
    let (access_log, access_guard) = r3v3rs3::log::create_layer(
        log_dir,
        args.access_log.clone(),
        "access.log",
        args.access_log_level,
        args.log_format,
    )?;
    let db = DatabaseLayer::new(&log_dir.join("log.db"), args.log_level).await?;

    let access_log_filter =
        filter::filter_fn(|metadata| metadata.target().starts_with("r3v3rs3::access_log"));
    let is_span = filter::filter_fn(|metadata| metadata.is_span());
    tracing_subscriber::registry()
        .with(log.with_filter(access_log_filter.clone().not()))
        .with(access_log.with_filter(access_log_filter.or(is_span)))
        .with(db.clone())
        .init();
    Ok(LogWriters {
        files: (log_guard, access_guard),
        database: db,
    })
}

/// Builds the server that reads its state from the config directory.
async fn new_server(
    app_info: AppInfo,
    _local: AppConfig,
    config_dir: &Path,
    inherited: Inherited,
) -> anyhow::Result<(Server, ServerChannels)> {
    let storage = Arc::new(SqliteStorage::open(config_dir).await?);
    Ok(Server::new_shared_inheriting(app_info, storage, inherited).await)
}

/// The ways to ask this process for an upgrade or a restart.
struct ProcessRequests {
    /// SIGUSR2 asks for an upgrade.
    signal: tokio::signal::unix::Signal,
    /// The endpoints that install a release or restore a backup ask over this channel.
    panel: tokio::sync::mpsc::Receiver<ProcessRequest>,
    /// The process that handed the listeners to this one, until it ends.
    previous: Option<u32>,
}

impl ProcessRequests {
    /// Also returns the sender for the panel. The default action of SIGUSR2 ends the process, so
    /// call this before the start opens a port. A signal during the start waits for
    /// `wait_for_stop`. The previous process can end as soon as this one took the listeners over,
    /// so its id is read here too.
    fn listen() -> anyhow::Result<(Self, tokio::sync::mpsc::Sender<ProcessRequest>)> {
        let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined2())
            .context("failed to install the SIGUSR2 handler")?;
        let (sender, panel) = tokio::sync::mpsc::channel(1);
        let previous =
            std::env::var_os(UPGRADE_IPC_FD).map(|_| std::os::unix::process::parent_id());
        let requests = Self {
            signal,
            panel,
            previous,
        };
        Ok((requests, sender))
    }
}

/// The signals that end this process. They also count while it finishes its requests for a restart.
struct StopSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl StopSignals {
    fn listen() -> anyhow::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())
                .context("failed to install the SIGINT handler")?,
            terminate: signal(SignalKind::terminate())
                .context("failed to install the SIGTERM handler")?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => info!("received ctrl-c signal"),
            _ = self.terminate.recv() => info!("received sigterm signal"),
        }
    }
}

/// What the process does after the server ended.
enum Ended {
    Exit,
    Restart,
}

async fn start(mut args: StartArgs, exe_args: Vec<String>) -> anyhow::Result<()> {
    let (requests, request_sender) = ProcessRequests::listen()?;
    let log_dir = get_log_dir(args.log_dir.take())?;
    r3v3rs3::private_fs::create_dir(&log_dir, r3v3rs3::private_fs::LOG_DIR_MODE)?;
    let logs = init_logging(&args.logging, &log_dir).await?;
    let ended = serve(args, &log_dir, &exe_args, requests, request_sender).await;
    // A restart replaces this program without running its destructors.
    logs.finish().await;
    match ended? {
        Ended::Exit => Ok(()),
        Ended::Restart => match r3v3rs3::server::upgrade::restart(&exe_args)? {},
    }
}

/// Runs the server until it stops and its requests finished.
async fn serve(
    mut args: StartArgs,
    log_dir: &Path,
    exe_args: &[String],
    requests: ProcessRequests,
    request_sender: tokio::sync::mpsc::Sender<ProcessRequest>,
) -> anyhow::Result<Ended> {
    let (app_info, local, server, channels, webui_listener) =
        prepare(&mut args, log_dir, requests.previous).await?;
    let mut stop_signals = StopSignals::listen()?;
    r3v3rs3::cdn::fetch::spawn_refresh_task(channels.command.clone());
    r3v3rs3::appstore::fetch::spawn_refresh_task(channels.command.clone());
    r3v3rs3::engines::install_embedded();
    r3v3rs3::engines::fetch::spawn_refresh_task(channels.command.clone());
    r3v3rs3::proxy::geoip::spawn_periodic_update_task(channels.command.clone());
    r3v3rs3::server::self_upgrade::spawn_check_task(
        channels.command.clone(),
        server.update_check_interval(),
    );
    let worker = RunningWork::default();
    let supervisor = spawn_supervisor(&app_info, args.logging, &local, &channels, &worker)?;
    // The workers serve the ports, so the worker master hands no ports to a new process, and an
    // upgrade restarts it. The listener of the WebUI travels with the ports of a master upgrade,
    // so the new process serves the panel without a bind that the old one holds. A process that
    // started from an upgrade owns its inherited listeners and hands their copies over again.
    let handover = if local.worker_mode == r3v3rs3_api::app::WorkerMode::Workers {
        None
    } else {
        Some(HandoverSource {
            command: channels.command.clone(),
            webui: webui_listener.listener().map(webui_fd).transpose()?,
            quarantine: server.quarantine(),
        })
    };
    let server_task = tokio::spawn(server.start());
    let (event_send, command_send) = (channels.event.clone(), channels.command.clone());
    // The listeners are bound, so systemd may mark the service active (Type=notify).
    r3v3rs3::server::notify::ready();

    let config_dir = app_info.config_path.clone();
    let stop = wait_for_stop(requests, &mut stop_signals, exe_args, handover, &config_dir);
    let api = admin_api(app_info, channels, webui_listener, request_sender, &worker);
    let stop = serve_admin(api, stop).await?;

    // A failed send means that the server ended, and its task gives the reason.
    if let Stop::HandedOver = stop {
        let _ = command_send.send(ServerCommand::ListenersHandedOver).await;
    }
    let _ = event_send.send(r3v3rs3_api::event::ServerEvent::Shutdown);
    let drain = wait_for_drain(server_task, supervisor);
    match stop {
        Stop::Restart => drain_for_restart(drain, stop_signals).await,
        Stop::Requested | Stop::HandedOver => drain.await.map(|()| Ended::Exit),
    }
}

/// Waits for the end of the requests before a restart. A stop signal in the meantime ends the
/// process instead, also when it arrives together with the end of the last request.
async fn drain_for_restart(
    drain: impl Future<Output = anyhow::Result<()>>,
    mut stop_signals: StopSignals,
) -> anyhow::Result<Ended> {
    tokio::pin!(drain);
    tokio::select! {
        biased;
        () = stop_signals.recv() => return drain.await.map(|()| Ended::Exit),
        result = &mut drain => result?,
    }
    info!("the server starts again");
    Ok(Ended::Restart)
}

/// Waits until this process and its worker finished their requests.
async fn wait_for_drain(
    server_task: tokio::task::JoinHandle<anyhow::Result<()>>,
    supervisor: Option<tokio::task::JoinHandle<()>>,
) -> anyhow::Result<()> {
    let result = server_task.await;
    // The worker finishes its requests, also when the server of this process failed.
    if let Some(supervisor) = supervisor {
        supervisor.await?;
    }
    result?
}

/// Why the process stops.
enum Stop {
    /// A signal ended it, or the admin API.
    Requested,
    /// A new process serves the ports.
    HandedOver,
    /// The next start of this process loads the restored state.
    Restart,
}

/// Where an upgrade gets the listeners. The ports change while the server runs, so the server gives
/// their sockets only when the upgrade asks for them. A list from the start would miss the later
/// ports, and its copies would keep the deleted ports open.
struct HandoverSource {
    command: tokio::sync::mpsc::Sender<ServerCommand>,
    webui: Option<ListenerFd>,
    quarantine: Arc<AutoQuarantineTracker>,
}

impl HandoverSource {
    /// The listeners of the ports that are open now, and the listener of the WebUI.
    async fn collect(&self) -> anyhow::Result<Handover> {
        let mut listeners = tokio::time::timeout(SERVER_TIMEOUT, self.port_listeners())
            .await
            .context("the server did not give its listeners in time")??;
        if let Some(webui) = &self.webui {
            listeners.push(webui.try_clone()?);
        }
        Ok(Handover {
            listeners,
            quarantine: self.quarantine.clone(),
        })
    }

    async fn port_listeners(&self) -> anyhow::Result<Vec<ListenerFd>> {
        let (reply, listeners) = tokio::sync::oneshot::channel();
        self.command
            .send(ServerCommand::ListenerManifest { reply })
            .await
            .map_err(|_| anyhow::anyhow!("the server ended"))?;
        Ok(listeners.await.context("the server ended")??)
    }
}

/// A duplicate of the listener of the WebUI.
fn webui_fd(listener: &tokio::net::TcpListener) -> std::io::Result<ListenerFd> {
    use std::os::fd::AsFd as _;
    let fd = listener.as_fd().try_clone_to_owned()?;
    let proto = r3v3rs3::fdmanifest::ListenerProto::Tcp;
    Ok(ListenerFd::new(proto, listener.local_addr()?, fd))
}

/// The directories, the config and the server of a fresh start. Also returns how the admin API
/// serves the panel. The logging runs already, so a directory that the server may not change is
/// reported.
async fn prepare(
    args: &mut StartArgs,
    log_dir: &Path,
    previous: Option<u32>,
) -> anyhow::Result<(
    AppInfo,
    r3v3rs3_api::app::AppConfig,
    r3v3rs3::server::Server,
    ServerChannels,
    AdminServe,
)> {
    use r3v3rs3::private_fs::{CONFIG_DIR_MODE, LOG_DIR_MODE};
    r3v3rs3::private_fs::tighten(log_dir, LOG_DIR_MODE);

    let config_dir = get_config_dir(args.config_dir.take())?;
    r3v3rs3::private_fs::private_dir(&config_dir, CONFIG_DIR_MODE)?;

    let app_info = new_appinfo(&config_dir, log_dir);
    let (local, (inherited, inherited_webui)) =
        load_state(&config_dir, args.webui, previous).await?;
    let webui_listener = admin_serve(args, &local, inherited_webui).await?;
    announce_panel(&webui_listener)?;

    let (server, channels) =
        new_server(app_info.clone(), local.clone(), &config_dir, inherited).await?;
    Ok((app_info, local, server, channels, webui_listener))
}

/// The server config and the listeners of the previous process. The config comes first, so a new
/// process that cannot read it stops before the previous one hands the listeners over. Only a
/// pending restore needs the other order: the previous process closes the database after the
/// handover.
async fn load_state(
    config_dir: &Path,
    webui: SocketAddr,
    previous: Option<u32>,
) -> anyhow::Result<(AppConfig, InheritedState)> {
    // The previous process of an upgrade can still receive one.
    if previous.is_none() {
        discard_uploads(config_dir);
    }
    if !has_pending_restore(config_dir)? {
        let local = read_local_config(config_dir).await?;
        return Ok((local, inherit(webui).await?));
    }
    let inherited = inherit(webui).await?;
    if let Some(previous) = previous {
        wait_for_end_of(previous).await;
    }
    apply_pending_restore(config_dir).await?;
    Ok((read_local_config(config_dir).await?, inherited))
}

/// Waits until the parent process ended. The kernel then gives this process another parent. The
/// wait has no limit of its own: `shutdown_graceful_timeout` limits the drain of the previous
/// process of an upgrade, and nothing else serves the listeners after a failure here.
async fn wait_for_end_of(parent: u32) {
    while std::os::unix::process::parent_id() == parent {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// How the admin API serves the panel.
enum AdminServe {
    /// On a TCP listener, and in process for the proxies of this process.
    Listener(tokio::net::TcpListener),
    /// Only in process, for the proxy routes that point at the address.
    InProcess(SocketAddr),
    /// Not at all.
    Off,
}

impl AdminServe {
    fn listener(&self) -> Option<&tokio::net::TcpListener> {
        match self {
            Self::Listener(listener) => Some(listener),
            _ => None,
        }
    }
}

/// Tells the proxies the address of the panel before the ports open. With a listener, a request
/// that a proxy sends there keeps the session cookie of the panel, and the workers get the address
/// with their configuration. Without one, a request waits until the admin API is ready.
fn announce_panel(serve: &AdminServe) -> anyhow::Result<()> {
    match serve {
        AdminServe::Listener(listener) => {
            r3v3rs3::proxy::panel::announce(vec![listener.local_addr()?]);
        }
        AdminServe::InProcess(addr) => r3v3rs3::proxy::panel::expect(*addr),
        AdminServe::Off => {}
    }
    Ok(())
}

/// The listener of the WebUI: the one that an upgrade inherited, or a fresh bind. Without the
/// listener the panel is served in process only, which the workers mode cannot do, because its
/// proxies run in other processes.
async fn admin_serve(
    args: &StartArgs,
    local: &AppConfig,
    inherited: Option<tokio::net::TcpListener>,
) -> anyhow::Result<AdminServe> {
    if !args.webui_listen && !args.no_webui {
        anyhow::ensure!(
            local.worker_mode != r3v3rs3_api::app::WorkerMode::Workers,
            "R3V3RS3_WEBUI_LISTEN=false needs the single process mode: the workers reach the \
             panel over TCP"
        );
        return Ok(AdminServe::InProcess(args.webui));
    }
    match inherited {
        Some(listener) => Ok(AdminServe::Listener(listener)),
        None if !args.no_webui => {
            let listener = tokio::net::TcpListener::bind(args.webui)
                .await
                .with_context(|| format!("failed to bind the admin address on {}", args.webui))?;
            Ok(AdminServe::Listener(listener))
        }
        None => Ok(AdminServe::Off),
    }
}

/// What the server takes over from the previous process, and the listener of the WebUI.
type InheritedState = (Inherited, Option<tokio::net::TcpListener>);

/// After a SIGUSR2 the new process inherits the listeners and the quarantined addresses of the
/// previous one. The listener that carries the WebUI address becomes the listener of the admin
/// server, the rest are the ports.
async fn inherit(webui: SocketAddr) -> anyhow::Result<InheritedState> {
    let Ok(fd) = std::env::var(UPGRADE_IPC_FD) else {
        return Ok((Inherited::default(), None));
    };
    let Inherited {
        listeners,
        quarantined,
    } = r3v3rs3::server::upgrade::child_handover(fd.parse()?).await?;
    info!(
        listeners = listeners.len(),
        quarantined = quarantined.len(),
        "inherited the listeners of the previous process"
    );
    let mut ports = Vec::new();
    let mut webui_listener = None;
    for listener in listeners {
        if listener.addr == webui {
            let r3v3rs3::fdmanifest::ListenerFd { fd, .. } = listener;
            let std_listener = std::net::TcpListener::from(fd);
            std_listener.set_nonblocking(true)?;
            webui_listener = Some(tokio::net::TcpListener::from_std(std_listener)?);
        } else {
            ports.push(listener);
        }
    }
    let inherited = Inherited {
        listeners: ports,
        quarantined,
    };
    Ok((inherited, webui_listener))
}

/// Runs the worker supervisor in the background when the worker mode is on. Its task ends after the
/// worker finished its requests at the stop, and it counts in `worker` until then.
fn spawn_supervisor(
    app_info: &AppInfo,
    logging: LogArgs,
    local: &r3v3rs3_api::app::AppConfig,
    channels: &ServerChannels,
    worker: &RunningWork,
) -> anyhow::Result<Option<tokio::task::JoinHandle<()>>> {
    if local.worker_mode != r3v3rs3_api::app::WorkerMode::Workers {
        return Ok(None);
    }
    let program = WorkerProgram {
        exe: std::env::current_exe()?,
        app_info: app_info.clone(),
        logging,
    };
    let supervisor =
        r3v3rs3::server::supervisor::run(channels.event.clone(), channels.command.clone(), program);
    let running = worker.start();
    Ok(Some(tokio::spawn(async move {
        let _running = running;
        if let Err(err) = supervisor.await {
            error!(%err, "the worker supervisor stopped");
        }
    })))
}

/// Waits for a reason to stop. A failed upgrade is none: this process keeps serving. The copy
/// of the WebUI listener in `handover` closes when this returns, because it would keep the port open.
///
/// SQLite forbids to replace a database that another process has open
/// (https://www.sqlite.org/howtocorrupt.html, 4.2), so after an upgrade a restart waits until the
/// previous process ended. That process can also have answered a restore itself.
async fn wait_for_stop(
    requests: ProcessRequests,
    stop_signals: &mut StopSignals,
    exe_args: &[String],
    handover: Option<HandoverSource>,
    config_dir: &Path,
) -> Stop {
    let ProcessRequests {
        mut signal,
        mut panel,
        mut previous,
    } = requests;
    let mut restart_waits = false;
    loop {
        let request = tokio::select! {
            () = stop_signals.recv() => return Stop::Requested,
            _ = signal.recv() => ProcessRequest::HandOver,
            // A closed channel (no panel, `--no-webui`) turns this branch off instead of
            // reading its `None` as a request.
            Some(request) = panel.recv() => request,
            () = end_of_previous(previous) => {
                previous = None;
                if !restart_waits && !restore_waits(config_dir) {
                    continue;
                }
                ProcessRequest::Restart
            }
        };
        info!(?request, "received a request for this process");
        match (request, &handover) {
            (ProcessRequest::HandOver, Some(handover)) => {
                if try_hand_over(exe_args, handover).await {
                    return Stop::HandedOver;
                }
            }
            // The workers hold the ports, so an upgrade has nothing to hand over. The restart runs
            // the installed release.
            _ if previous.is_none() => return Stop::Restart,
            _ => {
                restart_waits = true;
                info!("the restart waits for the end of the previous process");
            }
        }
    }
}

/// Waits until the previous process of an upgrade ended. Without one it waits forever.
async fn end_of_previous(previous: Option<u32>) {
    match previous {
        Some(previous) => wait_for_end_of(previous).await,
        None => std::future::pending().await,
    }
}

/// Tells whether a restore waits for the next start. After a failed check the server keeps
/// serving, and the next start checks again.
fn restore_waits(config_dir: &Path) -> bool {
    has_pending_restore(config_dir).unwrap_or_else(|err| {
        error!(%err, "failed to look for a pending restore");
        false
    })
}

/// Runs the admin API until it fails or `stop` ends. Without the admin API it waits for `stop`
/// only. The admin API keeps running after a stop: it answers its running requests when the
/// server stops, and the server waits for them.
async fn serve_admin(
    api: Option<(Option<SocketAddr>, AdminApi)>,
    stop: impl Future<Output = Stop>,
) -> anyhow::Result<Stop> {
    tokio::pin!(stop);
    let Some((addr, api)) = api else {
        return Ok(stop.await);
    };
    tokio::select! {
        ended = tokio::spawn(api) => {
            if let Err(err) = ended.unwrap_or_else(|err| Err(err.into())) {
                error!(?addr, %err, "admin API stopped with an error");
                let msg = match addr {
                    Some(a) => format!("admin API failed on {a}"),
                    None => "admin API failed".to_string(),
                };
                return Err(err).context(msg);
            }
            Ok(Stop::Requested)
        }
        stop = &mut stop => Ok(stop),
    }
}

type AdminApi = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>;

/// The admin API that `serve_admin` runs with its address, or `None` when the admin API is off. The
/// `worker` reaches the panel only through the listener, so the listener stays open until the
/// worker ended.
fn admin_api(
    app_info: AppInfo,
    channels: ServerChannels,
    admin: AdminServe,
    request_sender: tokio::sync::mpsc::Sender<ProcessRequest>,
    worker: &RunningWork,
) -> Option<(Option<SocketAddr>, AdminApi)> {
    let ServerChannels {
        command,
        callback,
        event,
        accounts,
        ..
    } = channels;
    match admin {
        AdminServe::Listener(listener) => {
            let addr = listener.local_addr().ok();
            let api = r3v3rs3::admin::start_admin_on(
                app_info,
                r3v3rs3::admin::AdminListener::new(listener, worker.ended()),
                command,
                callback,
                event,
                accounts,
                request_sender,
            );
            Some((addr, Box::pin(api)))
        }
        AdminServe::InProcess(addr) => {
            let api = r3v3rs3::admin::start_admin_in_process(
                app_info,
                addr,
                command,
                callback,
                event,
                accounts,
                request_sender,
            );
            Some((Some(addr), Box::pin(api)))
        }
        AdminServe::Off => None,
    }
}

/// Hands the listeners to a new process. Returns `false` when the handover failed and this
/// process must keep serving.
async fn try_hand_over(exe_args: &[String], source: &HandoverSource) -> bool {
    let handed_over = match source.collect().await {
        Ok(handover) => r3v3rs3::server::upgrade::hand_over(exe_args, &handover).await,
        Err(err) => Err(err),
    };
    match handed_over {
        Ok(()) => true,
        Err(err) => {
            error!(err = ?err, "the upgrade failed, this process keeps serving");
            false
        }
    }
}

/// Writes the account to the config directory.
async fn create_account(
    args: &r3v3rs3::args::AddUserArgs,
    password: &str,
    _local: AppConfig,
    config_dir: &Path,
) -> anyhow::Result<r3v3rs3_api::auth::Account> {
    let storage = SqliteStorage::open(config_dir).await?;
    Ok(storage
        .add_account(&args.name, password, args.totp, args.role)
        .await?)
}

fn read_password() -> anyhow::Result<String> {
    if let Ok(password) = std::env::var("R3V3RS3_PASSWORD")
        && !password.is_empty()
    {
        return Ok(password);
    }
    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    Ok(rpassword::prompt_password("password?: ")?)
}

async fn add_user(mut args: r3v3rs3::args::AddUserArgs) -> anyhow::Result<()> {
    r3v3rs3_api::auth::validate_username(&args.name)?;
    let config_dir = get_config_dir(args.config_dir.take())?;
    apply_pending_restore(&config_dir).await?;
    let local = read_local_config(&config_dir).await?;
    let password = read_password()?;
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        anyhow::bail!("the password needs at least {MIN_PASSWORD_LENGTH} characters");
    }
    let account = create_account(&args, &password, local, &config_dir).await?;
    if let Some(totp) = account.totp {
        println!("\nUse this code to setup your TOTP client:\n{totp}\n");
    }
    Ok(())
}

fn get_config_dir(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = dir {
        Ok(dir)
    } else {
        let dir = ProjectDirs::from("", "", "r3v3rs3").ok_or_else(|| {
            anyhow::anyhow!("failed to get project directories, try setting --config-dir")
        })?;
        Ok(dir.config_dir().to_owned())
    }
}

fn get_log_dir(dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = dir {
        Ok(dir)
    } else {
        let dir = ProjectDirs::from("", "", "r3v3rs3").ok_or_else(|| {
            anyhow::anyhow!("failed to get project directories, try setting --log-dir")
        })?;
        Ok(dir.data_dir().join("logs"))
    }
}

async fn disaster_recovery_cli(args: r3v3rs3::args::DisasterRecoveryArgs) -> anyhow::Result<()> {
    match args.action {
        r3v3rs3::args::DisasterRecoveryAction::Backup(cli_args) => {
            cli_backup_action(cli_args).await?;
        }
        r3v3rs3::args::DisasterRecoveryAction::Restore(cli_args) => {
            cli_restore_action(cli_args).await?;
        }
    }
    Ok(())
}

async fn cli_backup_action(
    cli_args: r3v3rs3::args::DisasterRecoveryBackupCliArgs,
) -> anyhow::Result<()> {
    let config_dir = get_config_dir(cli_args.config_dir)?;
    let passphrase = match cli_args.passphrase {
        Some(p) => p,
        None => rpassword::prompt_password("Enter encryption passphrase: ")?,
    };
    let (entry, path) = r3v3rs3::platform::disaster_recovery::run_cli_backup(
        &config_dir,
        cli_args.output.as_deref(),
        &passphrase,
        cli_args.upload_s3,
        cli_args.include_backups,
    )
    .await?;
    println!("Disaster recovery backup created successfully:");
    println!("  ID:          {}", entry.id);
    println!("  Path:        {}", path.display());
    println!("  Size:        {} bytes", entry.size);
    println!("  SHA-256:     {}", entry.sha256);
    println!("  Files Count: {}", entry.files_count);
    println!(
        "  S3 Copy:     {}",
        if entry.s3_replicated { "yes" } else { "no" }
    );
    Ok(())
}

async fn cli_restore_action(
    cli_args: r3v3rs3::args::DisasterRecoveryRestoreCliArgs,
) -> anyhow::Result<()> {
    let config_dir = get_config_dir(cli_args.config_dir)?;
    let passphrase = match cli_args.passphrase {
        Some(p) => p,
        None => rpassword::prompt_password("Enter decryption passphrase: ")?,
    };
    let restored = r3v3rs3::platform::disaster_recovery::run_cli_restore(
        &cli_args.file,
        &config_dir,
        &passphrase,
    )
    .await?;
    println!("Disaster recovery restore completed successfully!");
    println!("  Files restored: {}", restored);
    println!("  Config dir:     {}", config_dir.display());
    println!("\nYou can now start the server with: r3-server start");
    Ok(())
}
