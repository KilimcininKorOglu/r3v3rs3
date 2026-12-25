use crate::{
    accounts::{Caller, Permission},
    audit::AuditRecord,
    cdn::CdnRanges,
    certs::{
        Cert,
        acme::{AcmeOrder, AcmeTarget},
        challenges::ServedChallenges,
    },
    discovery::{DiscoveredProxy, DiscoverySnapshot},
    notify::Notification,
};
use r3v3rs3_api::{error::Error, id::ShortId};
use std::{any::Any, sync::Arc, time::Duration};

/// The longest time that a request waits for the server loop.
pub const SERVER_TIMEOUT: Duration = Duration::from_secs(30);

/// An RPC method with its type erased, as the admin API sends it to the server loop.
///
/// The state is the `ServerState` of the server loop. It is passed as `Any`, so this trait does
/// not depend on the server module; the implementation downcasts it.
#[async_trait::async_trait]
pub trait ErasedRpcMethod: Any + Send + Sync {
    async fn call(
        &mut self,
        state: &mut (dyn Any + Send),
        caller: &Caller,
    ) -> Result<Box<dyn Any + Send + Sync>, Error>;

    fn mutates(&self) -> bool;

    fn permission(&self) -> Permission;

    fn proxy_scope(&self) -> Option<ShortId>;

    /// Whether the method runs only after a restart of the platform ended.
    fn waits_for_platform(&self) -> bool;

    fn audit(&self) -> Option<AuditRecord>;
}

pub enum ServerCommand {
    AddCert {
        cert: Arc<Cert>,
    },
    SetBroadcastEvents {
        enabled: bool,
    },
    AddAcmeOrders {
        orders: Vec<AcmeOrder>,
    },
    /// An ACME order ended. `error` describes the failure of a failed order.
    AcmeOrderFinished {
        target: AcmeTarget,
        error: Option<String>,
    },
    CallMethod {
        id: usize,
        arg: Box<dyn ErasedRpcMethod>,
        caller: Caller,
    },
    SetCdnRanges {
        ranges: CdnRanges,
    },
    /// The app store refresh downloaded a newer catalog.
    SetAppStore {
        catalog: r3v3rs3_api::store::StoreCatalog,
    },
    /// The engine catalog refresh downloaded a newer catalog.
    SetEngines {
        catalog: r3v3rs3_api::platform::EnginesCatalog,
    },
    /// Periodic check to auto-update the GeoIP database.
    CheckGeoIpUpdate,
    /// The update check learned the newest release, or that this build is current again.
    SetUpdateAvailable {
        tag: Option<String>,
    },
    /// The host ports that the running apps of the local target need open in the firewall.
    SetAppHostPorts {
        ports: Vec<r3v3rs3_api::firewall::HostPort>,
    },
    /// Replaces the state and the proxies of a discovery provider.
    SetDiscovery {
        snapshot: DiscoverySnapshot,
    },
    /// Asks whether the proxy list would take this proxy of a discovery provider, and changes
    /// nothing. The answer of a refused proxy is the reason.
    CheckDiscoveredProxy {
        proxy: Box<DiscoveredProxy>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// The targets of a DNS SRV name changed, so the proxies must be reloaded.
    SrvUpdated {
        name: String,
    },
    /// A deployment platform event for the webhook of the settings.
    Notify {
        notification: Notification,
    },
    /// A certificate notification delivery succeeded, so its event key is marked as sent.
    CertificateNotificationDelivered {
        key: String,
    },
    /// The worker wrote the new configuration into its storage, so the ports, the proxies, the
    /// access lists, the certificates and the ACME challenges must reload from it. `listeners` are
    /// the new sockets of the master for these ports. `applied` gets a message when the server uses
    /// the new configuration.
    WorkerApply {
        listeners: Vec<crate::fdmanifest::ListenerFd>,
        applied: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// A supervisor reports that its worker answers these ACME challenges and holds these
    /// listening sockets and no other.
    WorkerServes {
        challenges: ServedChallenges,
        listeners: Vec<crate::ipc::ListenerMeta>,
    },
    /// This process stops accepting connections, because the workers serve the ports. It still
    /// opens the sockets of the ports for them.
    SuspendListeners,
    /// A supervisor asks for the configuration and the sockets that a worker serves.
    WorkerConfigSnapshot {
        reply: tokio::sync::mpsc::Sender<crate::ipc::WorkerSnapshot>,
    },
    /// A supervisor reports what the worker with this pid serves. A `None` status marks the
    /// worker as unreachable.
    SetWorkerStatus {
        pid: u32,
        status: Option<crate::ipc::WorkerStatus>,
    },
    /// A supervisor gives the master the channel that carries commands to its worker.
    SetWorkerLink {
        sender: tokio::sync::mpsc::Sender<crate::ipc::WorkerCommand>,
    },
    /// An update replaced the file of the GeoIP database. The master, which loaded it already,
    /// tells its worker, and the worker loads it again.
    GeoIpUpdated,
    /// Applies a quarantine change of another process of this server. `notify` sends the
    /// webhook of a new quarantine, which only the master does.
    ApplyQuarantine {
        change: crate::ipc::QuarantineChange,
        notify: bool,
    },
    /// Sets the channel that carries the quarantines of this worker to its master.
    SetQuarantineNotifier {
        sender: tokio::sync::mpsc::UnboundedSender<r3v3rs3_api::quarantine::QuarantinedIpEntry>,
    },
    /// An upgrade asks for duplicates of the listening sockets that this process has now.
    ListenerManifest {
        reply: tokio::sync::oneshot::Sender<std::io::Result<Vec<crate::fdmanifest::ListenerFd>>>,
    },
    /// A new process serves the ports now. Both processes would read the packets of a shared UDP
    /// socket, so this one closes its HTTP/3 connections and leaves the sockets.
    ListenersHandedOver,
}

impl std::fmt::Debug for ServerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AddCert { cert } => f.debug_struct("AddCert").field("id", &cert.id()).finish(),
            Self::SetBroadcastEvents { enabled } => f
                .debug_struct("SetBroadcastEvents")
                .field("enabled", enabled)
                .finish(),
            Self::AddAcmeOrders { orders } => f
                .debug_struct("AddAcmeOrders")
                .field("orders", &orders.len())
                .finish(),
            Self::AcmeOrderFinished { target, error } => f
                .debug_struct("AcmeOrderFinished")
                .field("target", target)
                .field("error", error)
                .finish(),
            Self::CallMethod { id, caller, .. } => f
                .debug_struct("CallMethod")
                .field("id", id)
                .field("caller", &caller.username)
                .finish(),
            Self::SetCdnRanges { ranges } => f
                .debug_struct("SetCdnRanges")
                .field("updated_at", &ranges.updated_at)
                .finish(),
            Self::SetAppStore { catalog } => f
                .debug_struct("SetAppStore")
                .field("updated_at", &catalog.updated_at)
                .field("apps", &catalog.apps.len())
                .finish(),
            Self::SetEngines { catalog } => f
                .debug_struct("SetEngines")
                .field("updated_at", &catalog.updated_at)
                .field("engines", &catalog.engines.len())
                .finish(),
            Self::CheckGeoIpUpdate => f.debug_struct("CheckGeoIpUpdate").finish(),
            Self::SetUpdateAvailable { tag } => f
                .debug_struct("SetUpdateAvailable")
                .field("tag", tag)
                .finish(),
            Self::SetAppHostPorts { ports } => f
                .debug_struct("SetAppHostPorts")
                .field("ports", ports)
                .finish(),
            // The definitions can hold plain text passwords, so only the counts are printed.
            Self::SetDiscovery { snapshot } => f
                .debug_struct("SetDiscovery")
                .field("provider", &snapshot.provider)
                .field("state", &snapshot.state)
                .field("proxies", &snapshot.proxies.as_ref().map(Vec::len))
                .finish(),
            Self::CheckDiscoveredProxy { proxy, .. } => f
                .debug_struct("CheckDiscoveredProxy")
                .field("source", &proxy.source)
                .finish(),
            Self::SrvUpdated { name } => f.debug_struct("SrvUpdated").field("name", name).finish(),
            Self::Notify { notification } => f
                .debug_struct("Notify")
                .field("event", &notification.event)
                .finish(),
            Self::CertificateNotificationDelivered { key } => f
                .debug_struct("CertificateNotificationDelivered")
                .field("key", key)
                .finish(),
            Self::WorkerApply { .. } => f.debug_struct("WorkerApply").finish(),
            Self::WorkerServes {
                challenges,
                listeners,
            } => f
                .debug_struct("WorkerServes")
                .field("http", &challenges.http.len())
                .field("tls_alpn", &challenges.tls_alpn.len())
                .field("listeners", &listeners.len())
                .finish(),
            Self::SuspendListeners => f.debug_struct("SuspendListeners").finish(),
            Self::WorkerConfigSnapshot { .. } => f.debug_struct("WorkerConfigSnapshot").finish(),
            Self::SetWorkerStatus { pid, status } => f
                .debug_struct("SetWorkerStatus")
                .field("pid", pid)
                .field(
                    "open_connections",
                    &status.as_ref().map(|s| s.open_connections),
                )
                .finish(),
            Self::SetWorkerLink { .. } => f.debug_struct("SetWorkerLink").finish(),
            Self::GeoIpUpdated => f.debug_struct("GeoIpUpdated").finish(),
            Self::ApplyQuarantine { change, notify } => f
                .debug_struct("ApplyQuarantine")
                .field("change", change)
                .field("notify", notify)
                .finish(),
            Self::SetQuarantineNotifier { .. } => f.debug_struct("SetQuarantineNotifier").finish(),
            Self::ListenerManifest { .. } => f.debug_struct("ListenerManifest").finish(),
            Self::ListenersHandedOver => f.debug_struct("ListenersHandedOver").finish(),
        }
    }
}
