#![allow(dead_code)]

pub mod dns;
pub mod e2e;
pub mod pki;
pub mod process;
pub mod quic;

use futures::Future;
use hickory_resolver::{Resolver, config::LookupIpStrategy, system_conf::read_system_conf};
use r3v3rs3::{
    accounts::Caller,
    cdn::CdnRanges,
    certs::{Cert, acme::AcmeEntry},
    command::ServerCommand,
    config::{
        account::verify_and_update,
        new_appinfo,
        storage::{AccountEdit, Storage},
    },
    server::{
        Server, ServerChannels,
        rpc::{ErasedRpcMethod, RpcMethod, RpcWrapper, discovery::GetDiscoveryStatus},
    },
};
use r3v3rs3_api::{
    app::AppConfig,
    app_proxy::AppProxySettings,
    auth::{Account, LoginMethod, LoginRequest, LoginResponse, Role},
    discovery::DiscoveryStatus,
    error::Error,
    git_connection::PublicUrl,
    id::ShortId,
    multiaddr::Multiaddr,
    policy::IpFilter,
    port::{Port, PortEntry},
    proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Route, Server as UpstreamUrl},
    store::StoreCatalog,
};
use socket2::{Domain, Socket, Type};
use std::{
    collections::{BTreeSet, HashMap},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use url::Url;

pub async fn with_server<S, F, O>(s: S, func: F) -> anyhow::Result<()>
where
    S: Storage,
    F: FnOnce(ServerChannels) -> O,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    // The server writes its audit log in the log directory, so the tests use a temporary one.
    let log_dir = std::env::temp_dir().join(format!("r3v3rs3-test-logs-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let app_info = new_appinfo(Path::new("."), &log_dir);
    let (server, channels) = Server::new(app_info, s).await;
    let event_send = channels.event.clone();
    let task = tokio::spawn(server.start());
    func(channels).await?;
    event_send.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    Ok(())
}

/// Waits until a TCP listener accepts connections on the address.
pub async fn wait_for_listener(addr: SocketAddr) -> anyhow::Result<()> {
    let listening = || async move { Ok(tokio::net::TcpStream::connect(addr).await.is_ok()) };
    wait_until(
        listening,
        &format!("server did not start listening on {addr}"),
    )
    .await
}

/// Checks every 100 ms until `ready` returns true. Fails with `failure` after 50 checks.
pub async fn wait_until<F, Fut>(mut ready: F, failure: &str) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    for _ in 0..50 {
        if ready().await? {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("{failure}")
}

/// Calls an RPC method through the server command channel and returns its result.
pub async fn call<M>(
    channels: &mut ServerChannels,
    method: M,
) -> anyhow::Result<Result<M::Output, Error>>
where
    M: RpcMethod + 'static,
{
    call_as(channels, Caller::system(), method).await
}

/// Calls an RPC method for an account and returns its result.
pub async fn call_as<M>(
    channels: &mut ServerChannels,
    caller: Caller,
    method: M,
) -> anyhow::Result<Result<M::Output, Error>>
where
    M: RpcMethod + 'static,
{
    let arg = Box::new(RpcWrapper::new(method)) as Box<dyn ErasedRpcMethod>;
    channels
        .command
        .send(ServerCommand::CallMethod { id: 1, arg, caller })
        .await?;
    let callback = channels
        .callback
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback channel closed"))?;
    Ok(callback.result.and_then(|value| {
        value
            .downcast::<M::Output>()
            .map(|value| *value)
            .map_err(|_| Error::FailedToInvokeRpc)
    }))
}

/// Reads the discovery statuses until `done` accepts them.
pub async fn wait_for_discovery(
    channels: &mut ServerChannels,
    done: impl Fn(&[DiscoveryStatus]) -> bool,
) -> anyhow::Result<Vec<DiscoveryStatus>> {
    wait_for_rpc(channels, || GetDiscoveryStatus, |statuses| done(statuses)).await
}

/// Calls the method until its output passes the check.
pub async fn wait_for_rpc<M>(
    channels: &mut ServerChannels,
    method: impl Fn() -> M,
    done: impl Fn(&M::Output) -> bool,
) -> anyhow::Result<M::Output>
where
    M: RpcMethod + 'static,
    M::Output: std::fmt::Debug,
{
    let mut output = call(channels, method()).await??;
    for _ in 0..100 {
        if done(&output) {
            return Ok(output);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        output = call(channels, method()).await??;
    }
    anyhow::bail!("unexpected output: {output:?}")
}

/// Sends requests until the proxy answers with the expected status.
pub async fn wait_for_status(url: &str, expected: u16) -> anyhow::Result<String> {
    wait_for_host_status(url, None, expected).await
}

/// Sends requests with the optional `Host` header until `accept` accepts the status and the body
/// of a response. Returns the body, or the last status and body in the error.
async fn wait_for_response(
    url: &str,
    host: Option<&str>,
    attempts: usize,
    accept: impl Fn(u16, &str) -> bool,
) -> anyhow::Result<String> {
    let client = reqwest::Client::new();
    let mut last = None;
    for _ in 0..attempts {
        let mut request = client.get(url);
        if let Some(host) = host {
            request = request.header(reqwest::header::HOST, host);
        }
        if let Ok(res) = request.send().await {
            let status = res.status().as_u16();
            let body = res.text().await?;
            if accept(status, &body) {
                return Ok(body);
            }
            last = Some((status, body));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("{url} (host {host:?}) did not answer as expected, last response: {last:?}")
}

/// Sends requests with the `Host` header until the proxy answers with the expected status.
pub async fn wait_for_host_status(
    url: &str,
    host: Option<&str>,
    expected: u16,
) -> anyhow::Result<String> {
    wait_for_response(url, host, 50, |status, _| status == expected).await
}

/// Sends requests with the `Host` header until the proxy answers with the expected body.
pub async fn wait_for_host_body(url: &str, host: &str, expected: &str) -> anyhow::Result<()> {
    wait_for_response(url, Some(host), 100, |_, body| body == expected).await?;
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct TestStorage {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    pub config: AppConfig,
    pub ports: Vec<PortEntry>,
    pub proxies: Vec<ProxyEntry>,
    pub access_lists: Vec<r3v3rs3_api::access_list::AccessListEntry>,
    pub certs: HashMap<ShortId, Arc<Cert>>,
    pub acems: HashMap<ShortId, AcmeEntry>,
    pub accounts: HashMap<String, Account>,
    pub cdn_ranges: Option<CdnRanges>,
    pub app_store: Option<StoreCatalog>,
    pub engines: Option<r3v3rs3_api::platform::EnginesCatalog>,
    pub dns_credentials: HashMap<
        ShortId,
        (
            r3v3rs3_api::acme::DnsCredentialInfo,
            r3v3rs3_api::acme::DnsProvider,
        ),
    >,
    pub app_proxy_settings: HashMap<ShortId, AppProxySettings>,
    /// The error of `load_app_proxy_settings`.
    pub app_proxy_settings_error: Option<Error>,
    /// The error of `ensure_writable`.
    pub write_error: Option<Error>,
    /// The error of every save and delete.
    pub save_error: Option<Error>,
    /// The error of `verify_account`.
    pub verify_error: Option<Error>,
}

fn fail_with(error: &Option<Error>) -> Result<(), Error> {
    error.clone().map_or(Ok(()), Err)
}

/// An account that keeps the password itself instead of a hash.
fn plain_account(password: &str, role: Role, proxies: Option<BTreeSet<ShortId>>) -> Account {
    Account {
        password: password.to_string(),
        role,
        proxies,
        ..Default::default()
    }
}

impl TestStorage {
    pub fn builder() -> TestStorageBuilder {
        TestStorageBuilder::new()
    }

    /// Applies `change` unless a save error is set.
    async fn save(&self, change: impl FnOnce(&mut Inner) + Send) -> Result<(), Error> {
        let mut inner = self.inner.lock().await;
        fail_with(&inner.save_error)?;
        change(&mut inner);
        Ok(())
    }

    pub async fn set_write_error(&self, error: Option<Error>) {
        self.inner.lock().await.write_error = error;
    }

    pub async fn set_save_error(&self, error: Option<Error>) {
        self.inner.lock().await.save_error = error;
    }

    pub async fn set_verify_error(&self, error: Option<Error>) {
        self.inner.lock().await.verify_error = error;
    }

    pub async fn set_app_proxy_settings_error(&self, error: Option<Error>) {
        self.inner.lock().await.app_proxy_settings_error = error;
    }

    /// Holds up every read and write, password checks included, until the returned guard drops.
    async fn hold(&self) -> impl Send + use<> {
        self.inner.clone().lock_owned().await
    }

    /// Sends a sign-in and closes its connection while the server still checks the password.
    pub async fn hang_up_during_check(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<()> {
        let held = self.hold().await;
        let answer = tokio::time::timeout(Duration::from_millis(500), request.send()).await;
        anyhow::ensure!(answer.is_err(), "the server answered during the check");
        // The server needs a moment to see the closed connection.
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
        Ok(())
    }

    /// Sends the requests together while the storage holds up their checks, so no check ends
    /// before every request reached its own. Returns the status codes in the order of the
    /// requests.
    pub async fn send_during_one_check(
        &self,
        requests: Vec<reqwest::RequestBuilder>,
    ) -> anyhow::Result<Vec<u16>> {
        let held = self.hold().await;
        let sends = requests.into_iter().map(|request| request.send());
        let sent = tokio::spawn(futures::future::join_all(sends));
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(held);
        let mut statuses = Vec::new();
        for answer in sent.await? {
            statuses.push(answer?.status().as_u16());
        }
        Ok(statuses)
    }
}

#[async_trait::async_trait]
impl Storage for TestStorage {
    async fn ensure_writable(&self) -> Result<(), Error> {
        fail_with(&self.inner.lock().await.write_error)
    }

    async fn save_app_config(&self, config: &AppConfig) -> Result<(), Error> {
        self.save(|inner| inner.config.clone_from(config)).await
    }

    async fn load_app_config(&self) -> AppConfig {
        self.inner.lock().await.config.clone()
    }

    async fn save_ports(&self, entries: &[PortEntry]) -> Result<(), Error> {
        self.save(|inner| inner.ports = entries.to_vec()).await
    }

    async fn load_ports(&self) -> Vec<PortEntry> {
        self.inner.lock().await.ports.clone()
    }

    async fn load_proxies(&self) -> Vec<ProxyEntry> {
        self.inner.lock().await.proxies.clone()
    }

    async fn save_proxies(&self, proxies: &[ProxyEntry]) -> Result<(), Error> {
        self.save(|inner| inner.proxies = proxies.to_vec()).await
    }

    async fn load_access_lists(&self) -> Vec<r3v3rs3_api::access_list::AccessListEntry> {
        self.inner.lock().await.access_lists.clone()
    }

    async fn load_app_proxy_settings(&self) -> Result<HashMap<ShortId, AppProxySettings>, Error> {
        let inner = self.inner.lock().await;
        fail_with(&inner.app_proxy_settings_error)?;
        Ok(inner.app_proxy_settings.clone())
    }

    async fn save_app_proxy_settings(
        &self,
        app: ShortId,
        settings: &AppProxySettings,
    ) -> Result<(), Error> {
        self.save(|inner| {
            inner.app_proxy_settings.remove(&app);
            if !settings.is_empty() {
                inner.app_proxy_settings.insert(app, settings.clone());
            }
        })
        .await
    }

    async fn save_access_lists(
        &self,
        lists: &[r3v3rs3_api::access_list::AccessListEntry],
    ) -> Result<(), Error> {
        self.save(|inner| inner.access_lists = lists.to_vec()).await
    }

    async fn save_cert(&self, cert: &Cert) -> Result<(), Error> {
        let cert = Arc::new(cert.clone());
        self.save(|inner| {
            inner.certs.insert(cert.id(), cert);
        })
        .await
    }

    async fn save_acme(&self, acme: &AcmeEntry) -> Result<(), Error> {
        self.save(|inner| {
            inner.acems.insert(acme.id(), acme.clone());
        })
        .await
    }

    async fn delete_acme(&self, id: ShortId) -> Result<(), Error> {
        self.save(|inner| {
            inner.acems.remove(&id);
        })
        .await
    }

    async fn delete_cert(&self, id: ShortId) -> Result<(), Error> {
        self.save(|inner| {
            inner.certs.remove(&id);
        })
        .await
    }

    async fn load_acmes(&self) -> Vec<AcmeEntry> {
        self.inner.lock().await.acems.values().cloned().collect()
    }

    async fn load_dns_credentials(
        &self,
    ) -> Result<Vec<r3v3rs3_api::acme::DnsCredentialInfo>, Error> {
        Ok(self
            .inner
            .lock()
            .await
            .dns_credentials
            .values()
            .map(|(info, _)| info.clone())
            .collect())
    }

    async fn save_dns_credential(
        &self,
        id: ShortId,
        name: &str,
        provider: &r3v3rs3_api::acme::DnsProvider,
    ) -> Result<(), Error> {
        self.save(|inner| {
            inner.dns_credentials.insert(
                id,
                (
                    r3v3rs3_api::acme::DnsCredentialInfo {
                        id,
                        name: name.to_string(),
                        provider: provider.name().to_string(),
                    },
                    provider.clone(),
                ),
            );
        })
        .await
    }

    async fn delete_dns_credential(&self, id: ShortId) -> Result<(), Error> {
        self.save(|inner| {
            inner.dns_credentials.remove(&id);
        })
        .await
    }

    async fn dns_provider_of(
        &self,
        id: ShortId,
    ) -> Result<Option<r3v3rs3_api::acme::DnsProvider>, Error> {
        Ok(self
            .inner
            .lock()
            .await
            .dns_credentials
            .get(&id)
            .map(|(_, provider)| provider.clone()))
    }

    async fn load_certs(&self) -> Vec<Arc<Cert>> {
        self.inner.lock().await.certs.values().cloned().collect()
    }

    async fn add_account(
        &self,
        name: &str,
        password: &str,
        _totp: bool,
        role: Role,
    ) -> Result<Account, Error> {
        let mut account = plain_account(password, role, None);
        account.credentials_changed_at = r3v3rs3::clock::unix_ms();
        let mut inner = self.inner.lock().await;
        if let Some(prev) = inner.accounts.get(name) {
            account.credentials_changed_at = account
                .credentials_changed_at
                .max(prev.credentials_changed_at);
        }
        inner.accounts.insert(name.to_string(), account.clone());
        Ok(account)
    }

    async fn verify_account(
        &self,
        request: LoginRequest,
        public_url: Option<&PublicUrl>,
    ) -> Result<LoginResponse, Error> {
        let mut inner = self.inner.lock().await;
        fail_with(&inner.verify_error)?;
        let LoginMethod::Password { password } = &request.method else {
            let (response, _) = verify_and_update(&mut inner.accounts, request, public_url)?;
            return Ok(response);
        };
        match inner.accounts.get(&request.username) {
            Some(account) if !password_matches(&account.password, password) => {
                Err(Error::InvalidLoginCredentials)
            }
            Some(account) if account.totp.is_some() => Ok(LoginResponse::TotpRequired),
            Some(_) => Ok(LoginResponse::Success),
            None => Err(Error::InvalidLoginCredentials),
        }
    }

    async fn load_accounts(&self) -> Result<HashMap<String, Account>, Error> {
        Ok(self.inner.lock().await.accounts.clone())
    }

    async fn edit_accounts(&self, edit: AccountEdit<'_>) -> Result<bool, Error> {
        let mut inner = self.inner.lock().await;
        let mut accounts = inner.accounts.clone();
        let changed = edit(&mut accounts)?;
        if changed {
            fail_with(&inner.save_error)?;
            inner.accounts = accounts;
        }
        Ok(changed)
    }

    async fn save_cdn_ranges(&self, ranges: &CdnRanges) -> Result<(), Error> {
        self.save(|inner| inner.cdn_ranges = Some(ranges.clone()))
            .await
    }

    async fn load_cdn_ranges(&self) -> Option<CdnRanges> {
        self.inner.lock().await.cdn_ranges.clone()
    }

    async fn save_app_store(&self, catalog: &StoreCatalog) -> Result<(), Error> {
        self.save(|inner| inner.app_store = Some(catalog.clone()))
            .await
    }

    async fn load_app_store(&self) -> Option<StoreCatalog> {
        self.inner.lock().await.app_store.clone()
    }

    async fn save_engines(
        &self,
        catalog: &r3v3rs3_api::platform::EnginesCatalog,
    ) -> Result<(), Error> {
        self.save(|inner| inner.engines = Some(catalog.clone()))
            .await
    }

    async fn load_engines(&self) -> Option<r3v3rs3_api::platform::EnginesCatalog> {
        self.inner.lock().await.engines.clone()
    }
}

#[derive(Debug, Default)]
pub struct TestStorageBuilder {
    inner: Inner,
}

impl TestStorageBuilder {
    pub fn new() -> Self {
        Self {
            inner: Inner::default(),
        }
    }

    pub fn config(mut self, config: AppConfig) -> Self {
        self.inner.config = config;
        self
    }

    pub fn ports(mut self, ports: Vec<PortEntry>) -> Self {
        self.inner.ports = ports;
        self
    }

    pub fn proxies(mut self, proxies: Vec<ProxyEntry>) -> Self {
        self.inner.proxies = proxies;
        self
    }

    pub fn access_lists(mut self, lists: Vec<r3v3rs3_api::access_list::AccessListEntry>) -> Self {
        self.inner.access_lists = lists;
        self
    }

    pub fn certs(mut self, certs: HashMap<ShortId, Arc<Cert>>) -> Self {
        self.inner.certs = certs;
        self
    }

    pub fn acems(mut self, acems: HashMap<ShortId, AcmeEntry>) -> Self {
        self.inner.acems = acems;
        self
    }

    /// Admin accounts with their passwords.
    pub fn accounts(mut self, accounts: HashMap<String, String>) -> Self {
        self.inner.accounts = accounts
            .into_iter()
            .map(|(name, password)| {
                let account = Account {
                    password,
                    ..Default::default()
                };
                (name, account)
            })
            .collect();
        self
    }

    /// Adds an account with a role and an optional proxy list.
    pub fn account(
        self,
        name: &str,
        password: &str,
        role: Role,
        proxies: Option<BTreeSet<ShortId>>,
    ) -> Self {
        self.stored_account(name, plain_account(password, role, proxies))
    }

    /// Adds an account as it is, for example with a TOTP secret.
    pub fn stored_account(mut self, name: &str, account: Account) -> Self {
        self.inner.accounts.insert(name.to_string(), account);
        self
    }

    pub fn build(self) -> TestStorage {
        TestStorage {
            inner: Arc::new(Mutex::new(self.inner)),
        }
    }
}

pub fn port_entry(id: &str, listen: Multiaddr) -> PortEntry {
    PortEntry {
        id: id.parse().unwrap(),
        port: Port {
            active: true,
            name: String::new(),
            listen,
            opts: Default::default(),
        },
        status: None,
    }
}

pub fn http_port_entry(id: &str, port: &TestPort) -> PortEntry {
    port_entry(id, port.multiaddr_http())
}

/// The builder stores plain passwords, and the admin API stores Argon2 hashes.
fn password_matches(stored: &str, password: &str) -> bool {
    match argon2::PasswordHash::new(stored) {
        Ok(hash) => argon2::PasswordVerifier::verify_password(
            &argon2::Argon2::default(),
            password.as_bytes(),
            &hash,
        )
        .is_ok(),
        Err(_) => stored == password,
    }
}

/// Signs in to the admin API as `admin` with the password `secret` and returns the session cookie.
pub async fn admin_session_cookie(addr: SocketAddr) -> anyhow::Result<String> {
    session_cookie(addr, "admin", "secret").await
}

/// Signs in to the admin API and returns the session cookie.
pub async fn session_cookie(
    addr: SocketAddr,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    session_cookie_from(&format!("http://{addr}"), username, password).await
}

/// Whether the server ends the open response stream within `seconds`.
pub async fn stream_ends_within(
    stream: &mut reqwest::Response,
    seconds: u64,
) -> anyhow::Result<bool> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    while let Ok(chunk) = tokio::time::timeout_at(deadline, stream.chunk()).await {
        if chunk?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Signs in to the admin API at the URL `panel` and returns the session cookie.
pub async fn session_cookie_from(
    panel: &str,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    let res = reqwest::Client::new()
        .post(format!("{panel}/api/login"))
        .json(&LoginRequest {
            username: username.to_string(),
            method: LoginMethod::Password {
                password: password.to_string(),
            },
            insecure: true,
        })
        .send()
        .await?
        .error_for_status()?;
    let cookie = res
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .ok_or_else(|| anyhow::anyhow!("login response has no session cookie"))?;
    Ok(cookie.to_string())
}

/// Sends a request to the admin API and returns the status and the body.
pub async fn send(
    addr: SocketAddr,
    method: reqwest::Method,
    path: &str,
    cookie: &str,
    body: Option<serde_json::Value>,
) -> anyhow::Result<(u16, String)> {
    let mut request = reqwest::Client::new()
        .request(method, format!("http://{addr}{path}"))
        .header(reqwest::header::COOKIE, cookie);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await?;
    Ok((response.status().as_u16(), response.text().await?))
}

/// Signs in again after the rate limit of the sign-in endpoint allows another request.
pub async fn login_when_allowed(
    addr: SocketAddr,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match session_cookie(addr, username, password).await {
                Err(err) if err.to_string().contains("429") => {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the sign-in stayed rate limited"))?
}

pub fn proxy_entry(id: &str, port_id: &str, kind: ProxyKind) -> ProxyEntry {
    ProxyEntry {
        id: id.parse().unwrap(),
        proxy: Proxy {
            ports: vec![port_id.parse().unwrap()],
            kind,
            ..Default::default()
        },
        source: None,
        status: None,
    }
}

pub fn http_proxy_entry(id: &str, port_id: &str, http: HttpProxy) -> ProxyEntry {
    proxy_entry(id, port_id, ProxyKind::Http(Box::new(http)))
}

pub fn http_route(path: &str, upstream: &str, ip_filter: Option<IpFilter>) -> Route {
    Route {
        path: path.into(),
        servers: vec![UpstreamUrl::new(upstream.parse().unwrap())],
        ip_filter,
        ..Default::default()
    }
}

/// Serves the axum app on a new local port and returns the root URL of the server.
pub async fn serve_http_upstream(app: axum::Router) -> anyhow::Result<Url> {
    let port = alloc_tcp_port().await?;
    let listener = tokio::net::TcpListener::bind(port.socket_addr()).await?;
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
        listener, app,
    )));
    Ok(port.http_url("/"))
}

/// The ports that the tests hand to the servers they start. The range lies below the ephemeral
/// ports of Linux and macOS, so no socket that asks the kernel for any port, such as a mock server
/// or a client connection of a test running in parallel, gets one of them.
const TEST_PORTS: std::ops::Range<u16> = 20_000..30_000;

/// The locks of the ports that this process took. They stay until the process ends, because a
/// test hands the bare number to its server and drops the `TestPort`.
static HELD_PORTS: std::sync::Mutex<Vec<std::fs::File>> = std::sync::Mutex::new(Vec::new());

pub async fn alloc_tcp_port() -> Result<TestPort, std::io::Error> {
    alloc_port(Type::STREAM).await
}

pub async fn alloc_udp_port() -> Result<TestPort, std::io::Error> {
    alloc_port(Type::DGRAM).await
}

/// Takes a free port of `TEST_PORTS` that no other test holds, in this process or another one.
async fn alloc_port(kind: Type) -> Result<TestPort, std::io::Error> {
    let ip = localhost_ip().await?;
    let start = rand::random_range(TEST_PORTS);
    for port in (start..TEST_PORTS.end).chain(TEST_PORTS.start..start) {
        let Some(lock) = lock_port(port)? else {
            continue;
        };
        if is_free(port, kind)? {
            HELD_PORTS
                .lock()
                .map_err(|_| std::io::Error::other("a test panicked while it took a port"))?
                .push(lock);
            return Ok(TestPort {
                addr: SocketAddr::new(ip, port),
            });
        }
    }
    Err(std::io::Error::other("every test port is in use"))
}

/// The address that the resolver of the server gives first for `localhost`.
async fn localhost_ip() -> Result<IpAddr, std::io::Error> {
    let (conf, mut opts) = read_system_conf().unwrap_or_default();
    opts.ip_strategy = LookupIpStrategy::Ipv4AndIpv6;
    let mut builder = Resolver::builder_with_config(
        conf,
        hickory_resolver::net::runtime::TokioRuntimeProvider::default(),
    );
    *builder.options_mut() = opts;
    let resolver = builder.build().map_err(std::io::Error::other)?;
    let found = resolver
        .lookup_ip("localhost")
        .await
        .map_err(std::io::Error::other)?;
    found
        .iter()
        .next()
        .ok_or_else(|| std::io::Error::other("localhost has no address"))
}

/// The lock of a test port, or nothing while another test holds it.
fn lock_port(port: u16) -> Result<Option<std::fs::File>, std::io::Error> {
    let dir = std::env::temp_dir().join("r3v3rs3-test-ports");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(port.to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Whether no program uses the port on a loopback address. A client that connects to `localhost`
/// tries both families, so a listener on the other family would answer it too.
fn is_free(port: u16, kind: Type) -> Result<bool, std::io::Error> {
    let loopback: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
    for ip in loopback {
        let addr = SocketAddr::new(ip, port);
        let socket = Socket::new(Domain::for_address(addr), kind, None)?;
        match socket.bind(&addr.into()) {
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => return Ok(false),
            // A host without IPv6 has no `::1`.
            Err(err) if err.kind() != std::io::ErrorKind::AddrNotAvailable => return Err(err),
            _ => {}
        }
    }
    Ok(true)
}

/// The ports that the kernel gives to a socket that asks for any port: the setting of Linux
/// (ip(7), `ip_local_port_range`), else the dynamic ports of RFC 6335, which macOS uses.
fn ephemeral_ports() -> anyhow::Result<std::ops::RangeInclusive<u16>> {
    let setting = Path::new("/proc/sys/net/ipv4/ip_local_port_range");
    if !setting.exists() {
        return Ok(49_152..=65_535);
    }
    let text = std::fs::read_to_string(setting)?;
    let (first, last) = text
        .trim()
        .split_once(char::is_whitespace)
        .ok_or_else(|| anyhow::anyhow!("unexpected port range {text:?}"))?;
    Ok(first.parse()?..=last.trim().parse()?)
}

/// A test hands its port to a server that listens on it later. In that time no other socket may
/// get the port: neither from the kernel nor from another test.
#[tokio::test]
async fn an_allocated_port_goes_to_no_other_socket() -> anyhow::Result<()> {
    let ephemeral = ephemeral_ports()?;
    for port in [alloc_tcp_port().await?, alloc_udp_port().await?] {
        let port = port.socket_addr().port();
        assert!(!ephemeral.contains(&port), "{port} is in {ephemeral:?}");
        assert!(lock_port(port)?.is_none(), "another test can take {port}");
    }
    Ok(())
}

/// A TCP port that refuses every connection: no program listens on port 1, and it is no ephemeral
/// port, so a connection to it cannot pick it as its own source port and connect to itself. A
/// socket that is bound but does not listen is no replacement: macOS drops the connection attempt
/// instead of refusing it.
pub fn closed_tcp_port() -> TestPort {
    TestPort {
        addr: (Ipv4Addr::LOCALHOST, 1).into(),
    }
}

pub struct TestPort {
    addr: SocketAddr,
}

impl TestPort {
    /// A port that the other side of the test expects at a fixed address.
    pub fn fixed(addr: SocketAddr) -> Self {
        Self { addr }
    }

    pub fn socket_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn multiaddr_http(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/tcp/{}/http", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn multiaddr_https(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/tcp/{}/https", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn multiaddr_tcp(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/tcp/{}", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn multiaddr_udp(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/udp/{}", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn multiaddr_quic_https(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/udp/{}/quic/https", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn multiaddr_tls(&self) -> Multiaddr {
        let protocol = if self.addr.is_ipv4() { "ip4" } else { "ip6" };
        let addr = self.addr.ip();
        format!("/{protocol}/{addr}/tcp/{}/tls", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn http_url(&self, path: &str) -> Url {
        format!("http://localhost:{}{path}", self.addr.port())
            .parse()
            .unwrap()
    }

    pub fn https_url(&self, path: &str) -> Url {
        format!("https://localhost:{}{path}", self.addr.port())
            .parse()
            .unwrap()
    }
}
