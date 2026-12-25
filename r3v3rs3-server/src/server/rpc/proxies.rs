use super::RpcMethod;
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use crate::proxy::tls::upstream_client_config;
use crate::server::credentials::{ensure_proxy_restored, mask_proxy, restore_secrets, seal};
use crate::server::proxy_list::ProxyContext;
use crate::server::state::ServerState;
use crate::server::vhost_overlap;
use r3v3rs3_api::audit::AuditAction;
use r3v3rs3_api::discovery::DiscoverySource;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::policy::{AuthPolicy, ForwardAuth, OidcAuth};
use r3v3rs3_api::priority::StreamPriorityConfig;
use r3v3rs3_api::proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, ProxyStatus};
use r3v3rs3_api::security_headers::{
    SecurityHeadersAudit, SecurityProfile, analyze_response_rules, apply_profile_to_rules,
};
use r3v3rs3_api::vhost::VirtualHost;
use url::Url;

pub struct GetProxyList;

impl RpcMethod for GetProxyList {
    type Output = Vec<ProxyEntry>;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let entries = state
            .proxies
            .contexts()
            .map(|ctx| {
                let mut entry = masked(ctx.entry.clone());
                entry.status = Some(proxy_status(state, ctx));
                entry
            })
            .collect();
        Ok(entries)
    }

    fn restrict(mut output: Self::Output, caller: &Caller) -> Self::Output {
        output.retain(|entry| caller.can_see(entry.id));
        output
    }
}

pub struct GetProxy {
    pub id: ShortId,
}

impl RpcMethod for GetProxy {
    type Output = ProxyEntry;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state
            .proxies
            .get(self.id)
            .map(|ctx| {
                let mut entry = masked(ctx.entry.clone());
                entry.status = Some(proxy_status(state, ctx));
                entry
            })
            .ok_or(Error::IdNotFound {
                id: self.id.to_string(),
            })
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }
}

pub struct GetProxyStatus {
    pub id: ShortId,
}

impl RpcMethod for GetProxyStatus {
    type Output = ProxyStatus;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state
            .proxies
            .get(self.id)
            .map(|ctx| proxy_status(state, ctx))
            .ok_or(Error::IdNotFound {
                id: self.id.to_string(),
            })
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }
}

/// Finds the upstream server of a proxy that a gRPC call goes to. The answer holds the secrets of
/// the server URL, so it is only for the call and never for an API answer.
pub struct GetGrpcTarget {
    pub id: ShortId,
    /// The server that the caller names, or the first server without it.
    pub requested: Option<String>,
}

pub struct GrpcTarget {
    pub url: String,
    /// The service of the health check settings of the proxy.
    pub service: Option<String>,
}

impl RpcMethod for GetGrpcTarget {
    type Output = GrpcTarget;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        let ctx = state.proxies.get(self.id).ok_or(Error::IdNotFound {
            id: self.id.to_string(),
        })?;
        let no_server = || Error::GrpcError {
            reason: "no upstream servers configured for gRPC".to_string(),
        };
        let ProxyKind::Http(http) = &ctx.entry.proxy.kind else {
            return Err(no_server());
        };
        let mut servers = http.routes.iter().flat_map(|route| &route.servers);
        let first = servers.clone().next().ok_or_else(no_server)?;
        // A target outside the upstream servers of the proxy is refused as a request the account
        // may not make, so the admin API cannot be used to reach any other address.
        let server = match &self.requested {
            Some(requested) => servers
                .find(|server| is_same_address(&server.url.0, requested))
                .ok_or(Error::Forbidden)?,
            None => first,
        };
        Ok(GrpcTarget {
            url: server.url.0.to_string(),
            service: http.health_check.grpc_service.clone(),
        })
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }
}

/// Whether the text names the scheme, the host, the port and the path of the server. The secrets
/// of the URL do not count, because the answer would tell the caller whether a guess is right.
fn is_same_address(server: &Url, requested: &str) -> bool {
    let address = |url: &Url| {
        (
            url.scheme().to_string(),
            url.host_str().map(str::to_string),
            url.port_or_known_default(),
            url.path().trim_end_matches('/').to_string(),
        )
    };
    Url::parse(requested).is_ok_and(|requested| address(&requested) == address(server))
}

pub(crate) fn proxy_status(
    state: &ServerState,
    ctx: &crate::server::proxy_list::ProxyContext,
) -> ProxyStatus {
    ProxyStatus {
        state: ctx.status.state,
        upstreams: state.registries.groups.snapshot(ctx.entry.id),
        srv: match &ctx.entry.proxy.kind {
            ProxyKind::Http(http) => state.registries.srv.snapshot(&http.srv_names()),
            _ => Vec::new(),
        },
    }
}

pub struct PurgeProxyCache {
    pub id: ShortId,
    pub path: Option<String>,
}

impl RpcMethod for PurgeProxyCache {
    type Output = ();
    const PERMISSION: Permission = Permission::EditProxies;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        if state.proxies.get(self.id).is_none() {
            return Err(Error::IdNotFound {
                id: self.id.to_string(),
            });
        }
        if let Some(path) = &self.path
            && !path.trim().is_empty()
        {
            state.registries.caches.purge_path(self.id, path);
            return Ok(());
        }
        let at = state.registries.caches.purge(self.id);
        state.storage.purge_shared_cache(self.id, at).await
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::PurgeProxyCache).id(self.id))
    }
}

pub struct DeleteProxy {
    pub id: ShortId,
}

impl RpcMethod for DeleteProxy {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::EditProxies;

    /// Removes the proxy from the proxy lists of the accounts after the deletion.
    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        ensure_manual(state, self.id)?;
        let previous = proxy_entries(state);
        state.proxies.delete(self.id)?;
        state.commit_proxies(previous).await?;
        state.revoke_proxy(self.id).await
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::DeleteProxy).id(self.id))
    }
}

pub struct AddProxy {
    pub entry: Proxy,
    /// The account whose proxy list gets the new proxy.
    pub owner: Option<String>,
}

impl RpcMethod for AddProxy {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::EditProxies;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.call_with_caller(state, &Caller::system()).await
    }

    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        validate_proxy_rules(&self.entry, None, caller, state)?;
        let proxy = seal(self.entry).await?;
        let id = state.generate_id();
        // The account gets the id first, so a failed account save adds no proxy that its creator
        // cannot see.
        if let Some(owner) = &self.owner {
            state.grant_proxy(owner, id).await?;
        }
        let previous = proxy_entries(state);
        if state.proxies.set((id, proxy).into()) {
            state.commit_proxies(previous).await?;
        }
        Ok(())
    }

    /// The server adds the generated id to the entry.
    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::CreateProxy).summary(self.entry.name.clone()))
    }
}

pub struct UpdateProxy {
    pub entry: ProxyEntry,
}

impl RpcMethod for UpdateProxy {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::EditProxies;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.call_with_caller(state, &Caller::system()).await
    }

    /// A user or a token without a new secret keeps its current hash.
    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        let ctx = ensure_editable(state, self.entry.id)?;
        let mut proxy = self.entry.proxy;
        restore_secrets(&mut proxy, &ctx.entry.proxy);
        save_proxy(state, self.entry.id, proxy, caller).await
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.entry.id)
    }

    fn audit(&self) -> Option<AuditRecord> {
        let record = AuditRecord::new(AuditAction::UpdateProxy).id(self.entry.id);
        Some(record.summary(self.entry.proxy.name.clone()))
    }
}

pub enum StreamPriorityMutation {
    Replace(StreamPriorityConfig),
    Patch {
        enabled: bool,
        inject_header: Option<bool>,
        adaptive_concurrency: Option<bool>,
    },
}

impl StreamPriorityMutation {
    fn apply(self, priority: &mut StreamPriorityConfig) {
        match self {
            Self::Replace(config) => {
                *priority = config;
            }
            Self::Patch {
                enabled,
                inject_header,
                adaptive_concurrency,
            } => {
                priority.enabled = enabled;
                if let Some(inject) = inject_header {
                    priority.inject_header = inject;
                }
                if let Some(adaptive) = adaptive_concurrency {
                    priority.adaptive_concurrency = adaptive;
                }
            }
        }
    }
}

pub struct UpdateProxyStreamPriority {
    pub id: ShortId,
    pub mutation: StreamPriorityMutation,
}

impl RpcMethod for UpdateProxyStreamPriority {
    type Output = ();
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::EditProxies;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.call_with_caller(state, &Caller::system()).await
    }

    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        let ctx = ensure_editable(state, self.id)?;
        let mut proxy = ctx.entry.proxy.clone();
        match &mut proxy.kind {
            ProxyKind::Http(http) => self.mutation.apply(&mut http.stream_priority),
            _ => return Err(Error::NotHttpProxy { id: self.id }),
        }
        save_proxy(state, self.id, proxy, caller).await
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }

    fn audit(&self) -> Option<AuditRecord> {
        let record = AuditRecord::new(AuditAction::UpdateProxyStreamPriority).id(self.id);
        Some(record.summary("update_proxy_stream_priority"))
    }
}

pub struct ApplyProxySecurityHeadersProfile {
    pub id: ShortId,
    pub profile: SecurityProfile,
}

impl RpcMethod for ApplyProxySecurityHeadersProfile {
    type Output = SecurityHeadersAudit;
    const MUTATES: bool = true;
    const PERMISSION: Permission = Permission::EditProxies;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.call_with_caller(state, &Caller::system()).await
    }

    async fn call_with_caller(
        self,
        state: &mut ServerState,
        caller: &Caller,
    ) -> Result<Self::Output, Error> {
        let ctx = ensure_editable(state, self.id)?;
        let mut proxy = ctx.entry.proxy.clone();
        let audit = match &mut proxy.kind {
            ProxyKind::Http(http) => {
                let updated = apply_profile_to_rules(&http.headers.response, self.profile);
                http.headers.response = updated;
                analyze_response_rules(&http.headers.response)
            }
            _ => return Err(Error::NotHttpProxy { id: self.id }),
        };
        save_proxy(state, self.id, proxy, caller).await?;
        Ok(audit)
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        Some(self.id)
    }

    fn audit(&self) -> Option<AuditRecord> {
        let record = AuditRecord::new(AuditAction::ApplyProxySecurityHeaderProfile).id(self.id);
        Some(record.summary("apply_proxy_security_headers_profile"))
    }
}

/// The entry without the password hashes and the token digests.
fn masked(mut entry: ProxyEntry) -> ProxyEntry {
    mask_proxy(&mut entry.proxy);
    entry
}

fn proxy_entries(state: &ServerState) -> Vec<ProxyEntry> {
    state.proxies.entries().cloned().collect()
}

/// Refuses a change of a proxy of Docker or etcd and of a preview app. The proxy of another
/// platform app takes a change of the settings that do not come from the app.
fn ensure_editable(state: &ServerState, id: ShortId) -> Result<&ProxyContext, Error> {
    match state.proxies.get(id) {
        Some(ctx) if ctx.entry.is_editable() => Ok(ctx),
        _ => ensure_manual(state, id),
    }
}

/// Validates a changed proxy, hashes its new secrets, saves it and applies it to the ports.
async fn save_proxy(
    state: &mut ServerState,
    id: ShortId,
    proxy: Proxy,
    caller: &Caller,
) -> Result<(), Error> {
    let app = ensure_editable(state, id)?
        .entry
        .source
        .as_ref()
        .and_then(DiscoverySource::editable_app);
    if let Some(app) = app {
        return save_app_proxy(state, (id, app), proxy, caller).await;
    }
    validate_proxy_rules(&proxy, Some(id), caller, state)?;
    let proxy = seal(proxy).await?;
    let previous = proxy_entries(state);
    if state.proxies.set((id, proxy).into()) {
        state.commit_proxies(previous).await?;
    }
    Ok(())
}

/// Saves the changed settings of the proxy of a platform app. The next publish of the platform
/// builds the proxy again, so only the difference from the generated proxy is stored.
async fn save_app_proxy(
    state: &mut ServerState,
    (id, app): (ShortId, ShortId),
    proxy: Proxy,
    caller: &Caller,
) -> Result<(), Error> {
    let not_found = || Error::IdNotFound { id: id.to_string() };
    let shown = state.proxies.get(id).ok_or_else(not_found)?;
    let shown = shown.entry.proxy.clone();
    let base = state.generated_app_proxy(app).ok_or_else(not_found)?;
    let stored = state.storage.load_app_proxy_settings().await?;
    let stored = stored.get(&app).cloned().unwrap_or_default();
    // A locked field is refused before the other checks, so the error names the real reason.
    stored.updated(&base, &shown, &proxy)?;
    validate_proxy_rules(&proxy, Some(id), caller, state)?;
    let proxy = seal(proxy).await?;
    let settings = stored.updated(&base, &shown, &proxy)?;
    state.commit_app_proxy_settings(app, &settings).await
}

/// Service discovery owns a discovered proxy, so the API cannot delete it.
fn ensure_manual(state: &ServerState, id: ShortId) -> Result<&ProxyContext, Error> {
    match state.proxies.get(id) {
        Some(ctx) if ctx.entry.is_discovered() => Err(Error::ProxyReadOnly { id }),
        Some(ctx) => Ok(ctx),
        None => Err(Error::IdNotFound { id: id.to_string() }),
    }
}

/// Rejects an edited proxy that uses an access list that does not exist. A proxy that discovery
/// publishes skips this check, and its routes with a missing access list reject every client.
fn ensure_access_lists(proxy: &Proxy, state: &ServerState) -> Result<(), Error> {
    let missing = proxy
        .kind
        .access_lists()
        .into_iter()
        .find(|id| !state.access_lists.iter().any(|list| list.id == *id));
    match missing {
        Some(id) => Err(Error::AccessListNotFound { id }),
        None => Ok(()),
    }
}

fn validate_proxy_rules(
    proxy: &Proxy,
    proxy_id: Option<ShortId>,
    caller: &Caller,
    state: &ServerState,
) -> Result<(), Error> {
    validate_proxy(proxy, state)?;
    ensure_proxy_restored(proxy)?;
    ensure_ranges_fit(proxy, state)?;
    ensure_transparent_reachable(proxy, state)?;
    ensure_access_lists(proxy, state)?;
    ensure_client_cert_allowed(proxy, caller)?;
    ensure_forward_auth_allowed(proxy, caller)?;
    ensure_no_unseen_host_overlap(proxy, proxy_id, caller, state)?;
    ensure_no_unseen_port_conflict(proxy, proxy_id, caller, state)
}

/// A port range maps each port to the upstream port at the same position, so every upstream
/// server of the proxy must be a range of the same size; a single port needs single upstreams.
fn ensure_ranges_fit(proxy: &Proxy, state: &ServerState) -> Result<(), Error> {
    let listens = proxy
        .ports
        .iter()
        .filter_map(|id| state.ports.get(*id))
        .map(|ctx| &ctx.entry().port.listen);
    match listens.into_iter().find(|l| !proxy.kind.fits_ports_of(l)) {
        Some(listen) => Err(Error::UpstreamRangeMismatch {
            addr: listen.to_string(),
        }),
        None => Ok(()),
    }
}

/// A transparent port sends from the client address, and the kernel refuses to send a packet
/// with a foreign source to a loopback address (measured: `EINVAL`), so its upstream servers
/// must not be loopback addresses.
fn ensure_transparent_reachable(proxy: &Proxy, state: &ServerState) -> Result<(), Error> {
    let transparent = proxy
        .ports
        .iter()
        .filter_map(|id| state.ports.get(*id))
        .any(|ctx| ctx.entry().port.opts.transparent);
    let loopback = proxy
        .kind
        .stream_upstreams()
        .into_iter()
        .find(|up| up.ip_addr().is_ok_and(|ip| ip.is_loopback()));
    match (transparent, loopback) {
        (true, Some(up)) => Err(Error::TransparentLoopbackUpstream {
            addr: up.to_string(),
        }),
        _ => Ok(()),
    }
}

/// Checks the forward auth URL and the OIDC provider addresses of the proxy and of each route,
/// because the authentication of a route replaces that of the proxy.
fn ensure_forward_auth_allowed(proxy: &Proxy, caller: &Caller) -> Result<(), Error> {
    let ProxyKind::Http(http) = &proxy.kind else {
        return Ok(());
    };
    let routes = http.routes.iter().filter_map(|route| route.auth.as_ref());
    std::iter::once(&http.auth)
        .chain(routes)
        .try_for_each(|policy| ensure_auth_url_allowed(policy, caller))
}

fn ensure_auth_url_allowed(policy: &AuthPolicy, caller: &Caller) -> Result<(), Error> {
    match policy {
        AuthPolicy::Forward(forward) => ensure_forward_url_allowed(forward, caller),
        AuthPolicy::Oidc(oidc) => ensure_oidc_urls_allowed(oidc, caller),
        _ => Ok(()),
    }
}

/// An account with a proxy list must not make the proxy send requests into the network of the
/// server. Every account may name a public provider.
fn ensure_oidc_urls_allowed(oidc: &OidcAuth, caller: &Caller) -> Result<(), Error> {
    if caller.proxies.is_some() && oidc.endpoint_urls().any(is_internal_url) {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Whether a URL names a host inside the network of the server. A URL without a host counts too.
fn is_internal_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return true;
    };
    url.host()
        .is_none_or(|host| r3v3rs3_api::webhook::is_restricted_host(&host))
}

fn ensure_forward_url_allowed(forward: &ForwardAuth, caller: &Caller) -> Result<(), Error> {
    let host = forward.url.0.host_str().unwrap_or_default();
    if crate::proxy::http::auth::forward::is_cloud_metadata_host(host) {
        return Err(Error::Forbidden);
    }
    if caller.proxies.is_some() && crate::proxy::http::auth::forward::is_loopback_host(host) {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Checks the upstream timeouts and the health check, and that the upstream client certificate of
/// the proxy is a client certificate with a private key.
pub fn validate_proxy(proxy: &Proxy, state: &ServerState) -> Result<(), Error> {
    proxy.kind.validate_upstream()?;
    upstream_client_config(&state.certs, proxy.kind.client_cert()).map(|_| ())
}

fn ensure_client_cert_allowed(proxy: &Proxy, caller: &Caller) -> Result<(), Error> {
    if proxy.kind.client_cert().is_some() {
        caller.authorize(Permission::Edit)?;
    }
    Ok(())
}

fn has_vhost_overlap(
    vhosts_a: &[VirtualHost],
    vhosts_b: &[VirtualHost],
    budget: &mut usize,
) -> bool {
    for a in vhosts_a {
        for b in vhosts_b {
            if vhost_overlap::vhosts_overlap(a, b, budget) {
                return true;
            }
        }
    }
    false
}

fn http_proxies_overlap(a: &HttpProxy, b: &HttpProxy, budget: &mut usize) -> bool {
    if a.vhosts.is_empty() || b.vhosts.is_empty() {
        return true;
    }
    has_vhost_overlap(&a.vhosts, &b.vhosts, budget)
}

fn shares_any_port(a: &[ShortId], b: &[ShortId]) -> bool {
    a.iter().any(|p| b.contains(p))
}

fn ensure_no_unseen_host_overlap(
    proxy: &Proxy,
    proxy_id: Option<ShortId>,
    caller: &Caller,
    state: &ServerState,
) -> Result<(), Error> {
    let Some(allowed) = &caller.proxies else {
        return Ok(());
    };
    let ProxyKind::Http(http) = &proxy.kind else {
        return Ok(());
    };
    let mut budget = vhost_overlap::OVERLAP_BUDGET;
    for unseen in state.proxies.entries() {
        if Some(unseen.id) == proxy_id || allowed.contains(&unseen.id) {
            continue;
        }
        let ProxyKind::Http(unseen_http) = &unseen.proxy.kind else {
            continue;
        };
        if shares_any_port(&proxy.ports, &unseen.proxy.ports)
            && http_proxies_overlap(http, unseen_http, &mut budget)
        {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}

fn ensure_no_unseen_port_conflict(
    proxy: &Proxy,
    proxy_id: Option<ShortId>,
    caller: &Caller,
    state: &ServerState,
) -> Result<(), Error> {
    let Some(allowed) = &caller.proxies else {
        return Ok(());
    };
    // One proxy serves a TCP port and one a UDP port, so a second proxy on the port takes the
    // traffic of the first or stops it.
    if matches!(proxy.kind, ProxyKind::Http(_)) {
        return Ok(());
    }
    for unseen in state.proxies.entries() {
        if Some(unseen.id) == proxy_id || allowed.contains(&unseen.id) {
            continue;
        }
        if shares_any_port(&proxy.ports, &unseen.proxy.ports) {
            return Err(Error::Forbidden);
        }
    }
    Ok(())
}
