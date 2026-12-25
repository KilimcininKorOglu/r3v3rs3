use self::rpc::RpcCallback;
use self::state::ServerState;
use crate::accounts::AccountDirectory;
use crate::audit::{AuditStore, SqliteAuditStore};
use crate::command::ServerCommand;
use crate::config::storage::Storage;
use crate::fdmanifest;
use crate::security::AutoQuarantineTracker;
use r3v3rs3_api::app::AppInfo;
use r3v3rs3_api::event::ServerEvent;
use r3v3rs3_api::quarantine::QuarantinedIpEntry;
use state::Received;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{info, warn};

mod acme_list;
mod acme_schedule;
mod connection;
mod credentials;
mod discovery;
pub mod fdpass;
mod held;
pub mod notify;
mod platform_restart;
mod port_list;
mod proxy_list;
mod quic;
pub mod rpc;
pub mod self_upgrade;
mod state;
pub mod supervisor;
mod tcp;
mod udp;
pub mod upgrade;
mod vhost_overlap;
pub mod worker;

pub struct Server {
    app_info: AppInfo,
    server_state: ServerState,
    command_recv: mpsc::Receiver<ServerCommand>,
    event_recv: broadcast::Receiver<ServerEvent>,
}

impl Server {
    pub async fn new<S>(app_info: AppInfo, config: S) -> (Self, ServerChannels)
    where
        S: Storage,
    {
        Self::new_shared(app_info, Arc::new(config)).await
    }

    /// A server with a storage that other tasks also use.
    pub async fn new_shared(
        app_info: AppInfo,
        storage: Arc<dyn Storage>,
    ) -> (Self, ServerChannels) {
        let (command_send, command_recv) = mpsc::channel(1);
        let (callback_send, callback_recv) = mpsc::channel(16);
        let (event_send, _) = broadcast::channel(16);
        // A storage with its own audit store, and a single server in its log database.
        let audit_store = storage.clone().audit_store().unwrap_or_else(|| {
            Arc::new(SqliteAuditStore::new(app_info.log_path.join("log.db"))) as Arc<dyn AuditStore>
        });
        let server_state = ServerState::new(
            storage,
            audit_store,
            &app_info.config_path,
            command_send.clone(),
            callback_send,
            event_send.clone(),
        )
        .await;
        let accounts = server_state.account_directory();
        let server = Self {
            app_info,
            server_state,
            command_recv,
            event_recv: event_send.subscribe(),
        };
        let channels = ServerChannels {
            command: command_send,
            callback: callback_recv,
            event: event_send,
            accounts,
        };
        (server, channels)
    }

    /// The addresses that the server refuses. The value stays current while the server runs.
    pub fn quarantine(&self) -> Arc<AutoQuarantineTracker> {
        self.server_state.quarantine()
    }

    /// The check interval that the update check task reads again on every round.
    pub fn update_check_interval(&self) -> watch::Receiver<std::time::Duration> {
        self.server_state.update_check_interval()
    }

    pub async fn start(self) -> anyhow::Result<()> {
        start_server(
            self.app_info,
            self.server_state,
            self.command_recv,
            self.event_recv,
        )
        .await
    }

    /// A master that takes over from the process before it, after an upgrade. It refuses the
    /// quarantined addresses from its first connection on.
    pub async fn new_shared_inheriting(
        app_info: AppInfo,
        storage: Arc<dyn Storage>,
        inherited: upgrade::Inherited,
    ) -> (Self, ServerChannels) {
        let (command_send, command_recv) = mpsc::channel(1);
        let (callback_send, callback_recv) = mpsc::channel(16);
        let (event_send, _) = broadcast::channel(16);
        // A storage with its own audit store, and a single server in its log database.
        let audit_store = storage.clone().audit_store().unwrap_or_else(|| {
            Arc::new(crate::audit::SqliteAuditStore::new(
                app_info.log_path.join("log.db"),
            )) as Arc<dyn AuditStore>
        });
        let server_state = state::ServerState::new_inheriting(
            storage,
            audit_store,
            &app_info.config_path,
            command_send.clone(),
            callback_send,
            event_send.clone(),
            inherited.listeners,
        )
        .await;
        // The server takes no connection before its start.
        server_state.restore_quarantines(&inherited.quarantined);
        let accounts = server_state.account_directory();
        let server = Self {
            app_info,
            server_state,
            command_recv,
            event_recv: event_send.subscribe(),
        };
        let channels = ServerChannels {
            command: command_send,
            callback: callback_recv,
            event: event_send,
            accounts,
        };
        (server, channels)
    }

    /// A worker server of a master process. It serves the listeners that the master hands over
    /// and starts no platform, discovery or ACME task. It refuses the `quarantined` addresses from
    /// its first connection on.
    pub async fn new_worker(
        app_info: AppInfo,
        storage: Arc<dyn Storage>,
        listeners: Vec<fdmanifest::ListenerFd>,
        quarantined: &[QuarantinedIpEntry],
    ) -> (Self, ServerChannels) {
        let (command_send, command_recv) = mpsc::channel(1);
        let (callback_send, callback_recv) = mpsc::channel(16);
        let (event_send, _) = broadcast::channel(16);
        let audit_store = Arc::new(crate::audit::MemoryAuditStore::new()) as Arc<dyn AuditStore>;
        let server_state = state::ServerState::new_worker(
            storage,
            audit_store,
            &app_info.config_path,
            command_send.clone(),
            callback_send,
            event_send.clone(),
            listeners,
        )
        .await;
        // The server takes no connection before its start.
        server_state.restore_quarantines(quarantined);
        let accounts = server_state.account_directory();
        let server = Self {
            app_info,
            server_state,
            command_recv,
            event_recv: event_send.subscribe(),
        };
        let channels = ServerChannels {
            command: command_send,
            callback: callback_recv,
            event: event_send,
            accounts,
        };
        (server, channels)
    }
}

pub struct ServerChannels {
    pub command: mpsc::Sender<ServerCommand>,
    pub callback: mpsc::Receiver<RpcCallback>,
    pub event: broadcast::Sender<ServerEvent>,
    /// The accounts without their secrets. The value changes when an account changes.
    pub accounts: watch::Receiver<Arc<AccountDirectory>>,
}

impl ServerChannels {
    pub fn shutdown(&self) {
        let _ = self.event.send(ServerEvent::Shutdown);
    }
}

async fn start_server(
    app_info: AppInfo,
    mut server: ServerState,
    mut command_recv: mpsc::Receiver<ServerCommand>,
    mut event_recv: broadcast::Receiver<ServerEvent>,
) -> anyhow::Result<()> {
    let mut background_task_interval =
        tokio::time::interval(server.config().background_task_interval);
    background_task_interval.tick().await;
    let mut opened_platform = server.opened_platform();

    loop {
        tokio::select! {
            () = platform_restart::opened(&mut opened_platform) => {
                server.finish_platform_restart().await;
            }
            cmd = command_recv.recv() => {
                if let Some(cmd) = cmd {
                    server.handle_command(cmd).await;
                }
            }
            event = event_recv.recv() => {
                match event {
                    Ok(ServerEvent::Shutdown) => {
                        break
                    },
                    Ok(ServerEvent::AppConfigUpdated { config }) => {
                        let mut new_interval = tokio::time::interval(config.background_task_interval);
                        new_interval.tick().await;
                        background_task_interval = new_interval;
                    },
                    Err(RecvError::Lagged(n)) => {
                        warn!("event stream lagged: {}", n);
                    }
                    _ => ()
                }
            }
            sock = server.select(), if server.has_active_listeners() => {
                match sock {
                    Some(Received::Tcp(index, stream)) => {
                        server.handle_tcp_connection(index, stream);
                    }
                    Some(Received::Udp(index, config_index, datagram)) => {
                        server.handle_udp_packet(index, config_index, datagram);
                    }
                    Some(Received::Quic(index, conn)) => {
                        server.handle_quic_connection(index, *conn).await;
                    }
                    None => (),
                }
            }
            _ = background_task_interval.tick() => {
                info!("Starting background tasks (interval: {:?})", background_task_interval.period());
                server.run_background_tasks(&app_info).await;
                let mut new_interval = tokio::time::interval(server.config().background_task_interval);
                new_interval.tick().await;
                background_task_interval = new_interval;
            }
        }
    }

    let stopped_at = std::time::Instant::now();
    server.stop_accepting();
    if server.restarts_platform() {
        // The platform that opens now must close with the server.
        let opened = platform_restart::opened(&mut opened_platform);
        handle_commands_until(&mut server, &mut command_recv, opened).await;
        server.finish_platform_restart().await;
    }
    let drained = server.drained();
    handle_commands_until(&mut server, &mut command_recv, drained).await;
    let delivered = server.notifications_delivered(stopped_at);
    handle_commands_until(&mut server, &mut command_recv, delivered).await;
    // A command that comes now gets an error instead of waiting without end.
    drop(command_recv);
    server.shutdown().await;
    Ok(())
}

/// Answers the commands until `end`, so the jobs and the requests that still run can finish.
async fn handle_commands_until(
    server: &mut ServerState,
    command_recv: &mut mpsc::Receiver<ServerCommand>,
    end: impl Future<Output = ()>,
) {
    tokio::pin!(end);
    loop {
        tokio::select! {
            () = &mut end => break,
            Some(cmd) = command_recv.recv() => server.handle_command(cmd).await,
        }
    }
    // The last job ends when its command is in the channel, not when the server handled it.
    while let Ok(cmd) = command_recv.try_recv() {
        server.handle_command(cmd).await;
    }
}
