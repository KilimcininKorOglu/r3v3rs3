use crate::accounts::{AccountDirectory, AccountEntry, Caller};
use crate::audit::{AuditLog, AuditRecord};
use crate::command::{SERVER_TIMEOUT, ServerCommand};
use crate::log::logged_request_id;
use crate::proxy::http::is_event_stream;
use crate::proxy::panel;
use crate::running::RunningWork;
use crate::security::ban::SharedIpBans;
use crate::security::login_attempts::SharedLoginAttempts;
use crate::security::login_attempts::retry_after_seconds;
use crate::server::rpc::auth::{
    GetAdminListeners, GetAuditLog, GetLoginAttempts, GetPlatform, GetSessionBackend, GetSqlitePool,
};
use crate::server::rpc::config::GetConfig;
use crate::server::rpc::{ErasedRpcMethod, RpcCallback, RpcMethod, RpcWrapper};
use crate::server::upgrade::ProcessRequest;
use crate::sessions::{LocalSessions, SessionBackend};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{
    HeaderName, HeaderValue, Method, StatusCode,
    header::{
        CACHE_CONTROL, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE, RETRY_AFTER,
        X_CONTENT_TYPE_OPTIONS,
    },
};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, middleware};
use axum::{
    Router,
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
};
use futures::{Stream, StreamExt};
use logs::LogReader;
use openapi::{ApiDoc, DOCS_PATH, ErrorResponses, OPENAPI_PATH};
use r3v3rs3_api::app::{AppConfig, AppInfo, UpgradeStage};
use r3v3rs3_api::error::{Error, ErrorMessage};
use r3v3rs3_api::event::ServerEvent;
use std::any::Any;
use std::collections::HashMap;
use std::{
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::Sender;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio_stream::wrappers::{ReceiverStream, WatchStream};
use tokio_util::sync::CancellationToken;
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::{GovernorError, GovernorLayer};
use tower_http::compression::CompressionLayer;
use tracing::{Instrument, error, trace, warn};
use utoipa::OpenApi;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt};
use utoipa_axum::routes;
use utoipa_swagger_ui::SwaggerUi;

mod access_lists;
mod accounts;
mod acme;
mod anomaly;
mod app_files;
mod app_info;
mod audit;
pub(crate) mod auth;
mod backups;
pub(crate) mod ban;
mod cdn;
mod certs;
mod config;
pub mod control;
pub(crate) mod ct;
mod dashboard;
pub(crate) mod databases;
mod disaster_recovery;
mod discovery;
mod dns_credentials;
mod error_page_themes;
mod firewall;
mod geoip;
mod git;
mod grpc;
pub(crate) mod health;
mod hooks;
pub mod logs;
mod mcp;
mod metrics;
mod oauth;
pub(crate) mod oauth2;
mod openapi;
mod platform;
mod ports;
mod proxies;
mod quarantine;
mod request_metrics;
mod security_headers;
pub mod static_file;
mod store;
mod traffic;
mod upgrade;
mod webhooks;
mod workers;

/// The scopes of the access token that a request to the MCP endpoint carried.
#[derive(Clone, Debug)]
pub struct McpScope(pub String);

pub async fn start_admin(
    app_info: AppInfo,
    addr: SocketAddr,
    command: mpsc::Sender<ServerCommand>,
    callback: mpsc::Receiver<RpcCallback>,
    event: broadcast::Sender<ServerEvent>,
    accounts: watch::Receiver<Arc<AccountDirectory>>,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // Only tests start the admin API this way. No server process reads the requests of this
    // channel, so an upgrade request answers with an error.
    let (process, _) = mpsc::channel(1);
    start_admin_on(
        app_info, listener, command, callback, event, accounts, process,
    )
    .await
}

/// The TCP listener of the admin API.
pub struct AdminListener {
    tcp: tokio::net::TcpListener,
    /// The listener stays open after the stop of the server until this ends.
    unused: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl AdminListener {
    pub fn new(
        tcp: tokio::net::TcpListener,
        unused: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            tcp,
            unused: Box::pin(unused),
        }
    }
}

/// A listener that closes at the stop of the server.
impl From<tokio::net::TcpListener> for AdminListener {
    fn from(tcp: tokio::net::TcpListener) -> Self {
        Self::new(tcp, std::future::ready(()))
    }
}

/// The admin API on a listener that the caller bound, for example one that an upgrade
/// inherited. When the server stops, it closes the listener as soon as nothing needs it and
/// answers the running requests, and the server waits for those. The proxy reaches the panel until the server ended, and only
/// then this returns, so the caller must not drop the future at a stop.
pub async fn start_admin_on(
    app_info: AppInfo,
    listener: impl Into<AdminListener>,
    command: mpsc::Sender<ServerCommand>,
    callback: mpsc::Receiver<RpcCallback>,
    event: broadcast::Sender<ServerEvent>,
    accounts: watch::Receiver<Arc<AccountDirectory>>,
    process: mpsc::Sender<ProcessRequest>,
) -> anyhow::Result<()> {
    let AdminListener { tcp, unused } = listener.into();
    let event_recv = event.subscribe();
    let server = command.clone();
    let (app, listeners) =
        build_admin(app_info, command, callback, event, accounts, process).await?;
    let addr = tcp.local_addr()?;
    panel::install(addr, app.clone());
    let _registered = PanelGuard(addr);
    let running = listeners.start();

    axum::serve(tcp, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            shutdown(event_recv).await;
            unused.await;
        })
        .await?;
    // The server waits for the requests of this listener before it ends.
    drop(running);
    server_end(&server).await;
    Ok(())
}

/// The admin API without a TCP listener: only the proxy of this process serves it, in process,
/// for the routes that point at `addr`. Returns when the server ended, because the client
/// connections of the proxy still bring requests while the server waits for their end.
pub async fn start_admin_in_process(
    app_info: AppInfo,
    addr: SocketAddr,
    command: mpsc::Sender<ServerCommand>,
    callback: mpsc::Receiver<RpcCallback>,
    event: broadcast::Sender<ServerEvent>,
    accounts: watch::Receiver<Arc<AccountDirectory>>,
    process: mpsc::Sender<ProcessRequest>,
) -> anyhow::Result<()> {
    let server = command.clone();
    let (app, _) = build_admin(app_info, command, callback, event, accounts, process).await?;
    panel::install(addr, app);
    let _registered = PanelGuard(addr);
    server_end(&server).await;
    Ok(())
}

/// Waits until the server takes no more commands: it answers them until its last client
/// connection ended.
async fn server_end(command: &mpsc::Sender<ServerCommand>) {
    command.closed().await;
}

/// Waits for the shutdown of the server.
async fn shutdown(mut event_recv: broadcast::Receiver<ServerEvent>) {
    loop {
        let event = event_recv.recv().await;
        trace!("received server event: {:?}", event);
        match event {
            Ok(ServerEvent::Shutdown) | Err(RecvError::Closed) => break,
            Err(RecvError::Lagged(n)) => warn!("event stream lagged: {}", n),
            Ok(_) => {}
        }
    }
}

/// Removes the panel from the registry when the admin API stops, also on an error.
struct PanelGuard(SocketAddr);

impl Drop for PanelGuard {
    fn drop(&mut self) {
        panel::clear(self.0);
    }
}

/// Loads the state of the admin API, starts its background tasks and builds its router, apart
/// from any listener. Also returns the counter of the listeners that a stop waits for.
async fn build_admin(
    app_info: AppInfo,
    command: mpsc::Sender<ServerCommand>,
    callback: mpsc::Receiver<RpcCallback>,
    event: broadcast::Sender<ServerEvent>,
    accounts: watch::Receiver<Arc<AccountDirectory>>,
    process: mpsc::Sender<ProcessRequest>,
) -> anyhow::Result<(Router, RunningWork)> {
    let data = Data::new(app_info).await?;
    let data = Arc::new(Mutex::new(data));
    let app_state = AppState {
        sender: command,
        event: event.clone(),
        event_listener_counter: Arc::new(AtomicUsize::new(0)),
        accounts,
        process,
        upgrade_stage: Arc::new(std::sync::Mutex::new(None)),
        data: data.clone(),
    };

    spawn_rpc_callbacks(callback, data.clone());
    load_server_state(&app_state).await?;
    let listeners = app_state
        .call_system(GetAdminListeners)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load the listener counter: {err}"))?;
    spawn_config_events(event, data);

    let config_dir = app_state.data.lock().await.app_info.config_path.clone();
    control::spawn(app_state.clone(), &config_dir);
    anomaly::ensure_anomaly_monitor_running(app_state.clone(), config_dir.clone());
    ct::ensure_ct_monitor_running(app_state.clone(), config_dir);
    Ok((admin_router(app_state)?, *listeners))
}

fn spawn_rpc_callbacks(mut callback: mpsc::Receiver<RpcCallback>, data: Arc<Mutex<Data>>) {
    tokio::spawn(async move {
        while let Some(cb) = callback.recv().await {
            let mut data = data.lock().await;
            if let Some(tx) = data.rpc_callbacks.remove(&cb.id) {
                let _ = tx.send(cb.result);
            }
        }
        // The server stopped, so the calls that still wait get an error.
        data.lock().await.rpc_callbacks.clear();
    });
}

fn spawn_config_events(event: broadcast::Sender<ServerEvent>, data: Arc<Mutex<Data>>) {
    let mut event_recv = event.subscribe();
    tokio::spawn(async move {
        loop {
            match event_recv.recv().await {
                Ok(ServerEvent::AppConfigUpdated { config }) => {
                    handle_app_config_update(&data, *config).await;
                }
                Ok(ServerEvent::Shutdown) => break,
                Err(RecvError::Lagged(n)) => {
                    warn!("event stream lagged: {}", n);
                }
                _ => (),
            }
        }
    });
}

async fn init_mcp_auth(data: &mut Data, pool: Option<sqlx::SqlitePool>) {
    if data.mcp.is_persistent() {
        return;
    }
    if let Some(p) = pool
        && let Ok(mcp) = oauth2::McpAuthorizations::from_pool(p)
            .await
            .inspect_err(warn_mcp_store)
    {
        data.mcp = mcp;
        return;
    }
    let db_path = data
        .app_info
        .config_path
        .join(crate::platform::DATABASE_FILE);
    if (data.config.mcp.enabled || data.config.platform.enabled || db_path.exists())
        && let Ok(mcp) = oauth2::McpAuthorizations::open(&db_path)
            .await
            .inspect_err(warn_mcp_store)
    {
        data.mcp = mcp;
    }
}

fn warn_mcp_store(err: &anyhow::Error) {
    warn!(%err, "failed to open the store of the MCP authorizations");
}

async fn handle_app_config_update(data: &Arc<Mutex<Data>>, config: AppConfig) {
    let mut data = data.lock().await;
    data.config = config;
    init_mcp_auth(&mut data, None).await;
}

/// Reads the config, the sessions and the audit log of the server. The server broadcasts its
/// initial config before the admin API subscribes, so the admin API reads it explicitly.
async fn load_server_state(app_state: &AppState) -> anyhow::Result<()> {
    let config = app_state
        .call_system(GetConfig)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load app config: {err}"))?;
    let sessions = app_state
        .call_system(GetSessionBackend)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load the sessions: {err}"))?;
    let (login_attempts, ip_bans) = *app_state
        .call_system(GetLoginAttempts)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load the failed sign-ins: {err}"))?;
    let audit = app_state
        .call_system(GetAuditLog)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load the audit log: {err}"))?;
    let platform = app_state
        .call_system(GetPlatform)
        .await
        .map_err(|err| anyhow::anyhow!("failed to load the deployment platform: {err}"))?;
    let pool = app_state
        .call_system(GetSqlitePool)
        .await
        .ok()
        .and_then(|b| *b)
        .or_else(|| platform.pool());
    let mut data = app_state.data.lock().await;
    data.config = *config;
    data.sessions = *sessions;
    data.login_attempts = login_attempts;
    data.ip_bans = ip_bans;
    data.audit = Some(*audit);

    init_mcp_auth(&mut data, pool).await;
    Ok(())
}

fn rate_limit_error_response(base: impl IntoResponse, error: GovernorError) -> Response {
    match error {
        GovernorError::TooManyRequests { wait_time, headers } => {
            let mut res = base.into_response();
            if let Some(headers) = headers {
                res.headers_mut().extend(headers);
            }
            if !res.headers().contains_key(RETRY_AFTER)
                && let Ok(val) = HeaderValue::from_str(&wait_time.to_string())
            {
                res.headers_mut().insert(RETRY_AFTER, val);
            }
            res
        }
        _ => AppError::Anyhow(anyhow::anyhow!(error)).into_response(),
    }
}

const RATE_LIMITER_PRUNE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

type RateLimiterPruner = Box<dyn Fn() + Send + Sync>;

fn spawn_rate_limiter_pruner(pruners: Vec<RateLimiterPruner>) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let mut interval = tokio::time::interval(RATE_LIMITER_PRUNE_INTERVAL);
            loop {
                interval.tick().await;
                for prune in &pruners {
                    prune();
                }
            }
        });
    }
}

/// Builds the admin router. The OpenAPI document and the Swagger UI require a session, like the
/// other endpoints under `/api` except sign-in and sign-out.
fn admin_router(app_state: AppState) -> anyhow::Result<Router> {
    let verify = middleware::from_fn_with_state(app_state.clone(), auth::verify);
    // Every limit counts the resolved client address. The address of the connection is the same
    // for all clients behind a trusted proxy, and one of them could use up the limit of the rest.
    let client_key = ResolvedClientIpKeyExtractor {
        state: app_state.clone(),
    };
    let register_governor = GovernorConfigBuilder::default()
        .per_second(2)
        .burst_size(5)
        .key_extractor(client_key.clone())
        .finish()
        .ok_or_else(|| anyhow::anyhow!("invalid mcp register rate limit config"))?;
    let reg_limiter = register_governor.limiter().clone();
    let register_limit = GovernorLayer::new(Arc::new(register_governor))
        .error_handler(|error| rate_limit_error_response(StatusCode::TOO_MANY_REQUESTS, error));
    let token_governor = GovernorConfigBuilder::default()
        .per_second(5)
        .burst_size(10)
        .key_extractor(client_key.clone())
        .finish()
        .ok_or_else(|| anyhow::anyhow!("invalid mcp token rate limit config"))?;
    let tok_limiter = token_governor.limiter().clone();
    let token_limit = GovernorLayer::new(Arc::new(token_governor))
        .error_handler(|error| rate_limit_error_response(StatusCode::TOO_MANY_REQUESTS, error));
    let mut pruners: Vec<RateLimiterPruner> = vec![
        Box::new(move || reg_limiter.retain_recent()),
        Box::new(move || tok_limiter.retain_recent()),
    ];
    // The authorization endpoint redirects to the sign-in page when signed out; the consent
    // submission requires an active session. The token and metadata endpoints are public.
    let mcp_oauth = OpenApiRouter::new()
        .routes(routes!(oauth2::authorize))
        .routes(routes!(oauth2::consent).layer(verify.clone()))
        .routes(routes!(oauth2::token).layer(token_limit))
        .routes(routes!(oauth2::register).layer((
            register_limit,
            DefaultBodyLimit::max(oauth2::MAX_REGISTRATION_BODY),
        )));
    let (api, mut openapi) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .nest("/api", auth_routes(client_key, &mut pruners)?)
        .nest(
            "/api",
            resource_routes()
                .route_layer(middleware::from_fn(viewer_read_only))
                .route_layer(verify.clone()),
        )
        // The webhooks and the OAuth callback carry a signature or a one-time state instead of a
        // session.
        .merge(public_routes(&app_state, &mut pruners)?)
        .merge(
            OpenApiRouter::new()
                .routes(routes!(oauth2::authorization_server_metadata))
                .routes(routes!(oauth2::protected_resource_metadata))
                .routes(routes!(oauth2::mcp_resource_metadata))
                .nest("/oauth", mcp_oauth),
        )
        .merge(metrics_routes(&app_state))
        .merge(health_routes())
        .split_for_parts();
    // utoipa fills in the package version of this crate, which is fixed; the document reports the
    // release version instead.
    openapi.info.version = crate::release::version()?.to_string();
    spawn_rate_limiter_pruner(pruners);
    let stopping = middleware::from_fn_with_state(stop_token(&app_state), end_event_streams);
    Ok(api
        .merge(docs_and_mcp_routes(&app_state, openapi))
        // The rejection mapper reads the plain-text body, so it must run inside the compression
        // layer, and inside the request id layer, which adds the id to the JSON it produces.
        .layer(middleware::from_fn(map_extractor_rejections))
        .layer(middleware::from_fn(request_id_middleware))
        .layer(middleware::from_fn(request_metrics::record))
        .layer(stopping)
        .layer(CompressionLayer::new())
        // Every admin response carries the config of the server, so no cache may keep it. The
        // layer sits above the fallback, which sets its own Cache-Control for the WebUI files.
        .layer(middleware::map_response(no_store))
        .fallback(static_file::fallback)
        .layer(middleware::map_response(no_sniff))
        .with_state(app_state))
}

/// Keeps a browser from reading a response as another type than the server names. A downloaded
/// file of an app could otherwise run as a page of the panel. The layer sits above the
/// fallback, so the WebUI files carry the header too.
async fn no_sniff(mut res: Response) -> Response {
    res.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res
}

/// A token that is cancelled when the server stops.
fn stop_token(app_state: &AppState) -> CancellationToken {
    let token = CancellationToken::new();
    let stopped = shutdown(app_state.event.subscribe());
    let stopping = token.clone();
    tokio::spawn(async move {
        stopped.await;
        stopping.cancel();
    });
    token
}

/// Ends the event streams when the server stops. Such a stream has no end of its own, and its
/// client connects again. An event stream that answers another method than `GET`, for example an
/// MCP call, ends with its answer, so it is a running request.
async fn end_event_streams(
    State(stopping): State<CancellationToken>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let is_get = req.method() == Method::GET;
    let res = next.run(req).await;
    if !is_get || !is_event_stream(res.headers()) {
        return res;
    }
    let stopped = stopping.cancelled_owned();
    res.map(|body| Body::from_stream(body.into_data_stream().take_until(stopped)))
}

/// The Swagger UI with the OpenAPI document, behind a session, and the MCP endpoint, behind a
/// bearer token.
fn docs_and_mcp_routes(
    app_state: &AppState,
    openapi: utoipa::openapi::OpenApi,
) -> Router<AppState> {
    let verify = middleware::from_fn_with_state(app_state.clone(), auth::verify);
    let docs: Router<AppState> =
        Router::from(SwaggerUi::new(DOCS_PATH).url(OPENAPI_PATH, openapi)).route_layer(verify);
    let mcp_verify = middleware::from_fn_with_state(app_state.clone(), oauth2::verify_bearer);
    let state = app_state.clone();
    let mcp_service = mcp::StreamableHttpService::new(
        move || Ok(mcp::McpServer::new(state.clone())),
        mcp::LocalSessionManager::default().into(),
        // The allowed host list of rmcp guards a local server against DNS rebinding, which
        // rides on ambient browser credentials. The endpoint takes a bearer token only, and the
        // panel answers under its public host, so the list would refuse every remote client.
        mcp::StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let mcp_router: Router<AppState> = Router::new()
        .nest_service("/api/mcp", mcp_service)
        .route_layer(mcp_verify);
    mcp_router.merge(docs)
}

pub const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

async fn request_id_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let request_id = extract_or_generate_request_id(req.headers());
    // The level keeps the span, and with it the id, at every log level that logs an error.
    let span = tracing::error_span!("api", request_id = %logged_request_id(&request_id));
    let mut res = next.run(req).instrument(span).await;
    if let Ok(val) = HeaderValue::from_str(&request_id) {
        res.headers_mut().insert(X_REQUEST_ID, val);
    }
    if res.status().is_client_error() || res.status().is_server_error() {
        inject_error_request_id(res, &request_id).await
    } else {
        res
    }
}

fn extract_or_generate_request_id(headers: &axum::http::HeaderMap) -> String {
    match headers.get(&X_REQUEST_ID).and_then(|v| v.to_str().ok()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => crate::proxy::http::header_rules::new_request_id(),
    }
}

async fn inject_error_request_id(
    res: axum::response::Response,
    request_id: &str,
) -> axum::response::Response {
    let is_json = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"));
    if !is_json {
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let Ok(mut err_msg) = serde_json::from_slice::<ErrorMessage>(&bytes) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    err_msg.request_id = Some(request_id.to_string());
    let Ok(new_body) = serde_json::to_vec(&err_msg) else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    let mut res = Response::from_parts(parts, axum::body::Body::from(new_body));
    res.headers_mut().remove(CONTENT_LENGTH);
    res
}

/// The routes besides GET that a viewer may call: its own passkeys and API tokens, and the POST
/// routes that only compute a result from the request and the stored configuration. The passkey
/// and token routes check the credential of the request themselves (`session_routes`), because a
/// read token of any account has the role of a viewer here.
const VIEWER_WRITE_ROUTES: [&str; 9] = [
    "/api/auth/passkey/register",
    "/api/auth/passkey/{id}/delete",
    "/api/auth/tokens",
    "/api/auth/tokens/{id}",
    "/api/proxies/dry-run",
    "/api/proxies/{id}/grpc/reflect",
    "/api/proxies/{id}/grpc/health",
    "/api/certs/coverage",
    "/api/security/headers/analyze",
];

/// Refuses every request of a viewer that can change state with `403 forbidden`, before the body
/// is read. Each handler checks the role as well; this layer makes the refusal of a viewer
/// independent of the order in which a handler parses its body and checks the role.
async fn viewer_read_only(
    Extension(caller): Extension<Caller>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let read = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    let allowed = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|path| VIEWER_WRITE_ROUTES.contains(&path.as_str()));
    if caller.role == r3v3rs3_api::auth::Role::Viewer && !read && !allowed {
        return AppError::R3v3rs3(Error::Forbidden).into_response();
    }
    next.run(req).await
}

/// The statuses of the plain text answers that the extractors and the body limits of axum send.
const REJECTION_STATUSES: [StatusCode; 4] = [
    StatusCode::BAD_REQUEST,
    StatusCode::UNPROCESSABLE_ENTITY,
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    StatusCode::PAYLOAD_TOO_LARGE,
];

async fn map_extractor_rejections(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let res = next.run(req).await;
    let status = res.status();
    if !REJECTION_STATUSES.contains(&status) {
        return res;
    }

    let is_text_plain = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|val| val.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/plain"));

    if !is_text_plain {
        return res;
    }
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        // The body limit of a route answers in plain text. The client gets the named error.
        return AppError::from(Error::RequestBodyTooLarge).into_response();
    }

    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let text = String::from_utf8_lossy(&bytes);
    let message = sanitize_rejection_message(&text, status);
    (
        status,
        Json(ErrorMessage {
            message,
            error: None,
            request_id: None,
        }),
    )
        .into_response()
}

fn sanitize_rejection_message(text: &str, status: StatusCode) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("content-type: application/json") {
        "Expected request with Content-Type: application/json".to_string()
    } else if lower.contains("missing request body") {
        "Request body is required".to_string()
    } else if lower.contains("path parameter") {
        "Invalid path parameter in request URL".to_string()
    } else if lower.contains("query") {
        "Invalid query parameters in request URL".to_string()
    } else {
        sanitize_payload_rejection(text, &lower, status)
    }
}

fn sanitize_payload_rejection(text: &str, lower: &str, status: StatusCode) -> String {
    if lower.contains("failed to parse the request body as json")
        || lower.contains("expected value at")
        || lower.contains("syntax error")
    {
        "Malformed or invalid JSON payload".to_string()
    } else if let Some(field) = extract_missing_field(text) {
        format!("Missing required field: {field}")
    } else if lower.contains("failed to deserialize the request body")
        || lower.contains("invalid type")
        || status == StatusCode::UNPROCESSABLE_ENTITY
    {
        "Invalid field format or value in request payload".to_string()
    } else {
        "Invalid request payload".to_string()
    }
}

fn extract_missing_field(text: &str) -> Option<&str> {
    let pos = text.find("missing field `")?;
    let field = text[pos + 15..].split('`').next()?;
    if field.is_empty() { None } else { Some(field) }
}

async fn no_store(mut res: Response) -> Response {
    let headers = res.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    res
}

fn auth_routes(
    client_key: ResolvedClientIpKeyExtractor,
    pruners: &mut Vec<RateLimiterPruner>,
) -> anyhow::Result<OpenApiRouter<AppState>> {
    let governor_conf = GovernorConfigBuilder::default()
        .per_second(4)
        .burst_size(2)
        .key_extractor(client_key)
        .finish()
        .ok_or_else(|| anyhow::anyhow!("invalid login rate limit config"))?;
    let limiter = governor_conf.limiter().clone();
    pruners.push(Box::new(move || limiter.retain_recent()));
    let login_limit = GovernorLayer::new(Arc::new(governor_conf)).error_handler(|error| {
        rate_limit_error_response(AppError::R3v3rs3(Error::TooManyLoginAttempts), error)
    });
    Ok(OpenApiRouter::new()
        .routes(routes!(auth::login).layer(login_limit.clone()))
        .routes(routes!(auth::logout))
        .nest(
            "/auth",
            OpenApiRouter::new().routes(routes!(auth::get_passkey_challenge).layer(login_limit)),
        ))
}

/// The largest webhook event. A push of many commits stays far below it.
const MAX_HOOK_BODY: usize = 5 * 1024 * 1024;

/// Maximum body limit for a certificate upload and a configuration restore (100MB).
const MAX_CONFIG_BODY: usize = 100 * 1024 * 1024;

/// Maximum body limit for volume archives (512MB).
const MAX_ARCHIVE_BODY: usize = 512 * 1024 * 1024;

#[derive(Clone)]
struct ResolvedClientIpKeyExtractor {
    state: AppState,
}

impl ResolvedClientIpKeyExtractor {
    /// The trusted proxies of the admin API. A loopback peer is not trusted on its own, because
    /// any process of the host can send forged headers from there. While another task holds the
    /// state, no peer is trusted and the limit counts the address of the connection.
    fn trusted_proxies(&self) -> Vec<ipnet::IpNet> {
        self.state
            .data
            .try_lock()
            .map(|data| data.config.admin.trusted_proxies.clone())
            .unwrap_or_default()
    }
}

impl tower_governor::key_extractor::KeyExtractor for ResolvedClientIpKeyExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, req: &axum::http::Request<T>) -> Result<Self::Key, GovernorError> {
        let proxied = req
            .extensions()
            .get::<crate::proxy::http::client_ip::ProxiedClient>();
        let peer_ip = tower_governor::key_extractor::PeerIpKeyExtractor.extract(req)?;
        let ip = auth::client_ip_with(&self.trusted_proxies(), peer_ip, req.headers(), proxied);
        Ok(r3v3rs3_api::client_ip::canonical_client_ip(ip))
    }
}

/// The routes without a session. They share one rate limit per client address.
fn public_routes(
    app_state: &AppState,
    pruners: &mut Vec<RateLimiterPruner>,
) -> anyhow::Result<OpenApiRouter<AppState>> {
    let governor_conf = GovernorConfigBuilder::default()
        .per_second(1)
        .burst_size(10)
        .key_extractor(ResolvedClientIpKeyExtractor {
            state: app_state.clone(),
        })
        .finish()
        .ok_or_else(|| anyhow::anyhow!("invalid webhook rate limit config"))?;
    let limiter = governor_conf.limiter().clone();
    pruners.push(Box::new(move || limiter.retain_recent()));
    let limit = GovernorLayer::new(Arc::new(governor_conf))
        .error_handler(|error| rate_limit_error_response(StatusCode::TOO_MANY_REQUESTS, error));
    let hooks = OpenApiRouter::new()
        .routes(routes!(hooks::app_hook).layer(limit.clone()))
        .layer(DefaultBodyLimit::max(MAX_HOOK_BODY));
    let oauth = OpenApiRouter::new().routes(routes!(oauth::git_callback).layer(limit));
    Ok(OpenApiRouter::new()
        .nest("/hooks", hooks)
        .nest("/oauth", oauth))
}

/// The Prometheus metrics route. It accepts an admin session or an MCP Bearer token.
fn metrics_routes(state: &AppState) -> OpenApiRouter<AppState> {
    let verify = middleware::from_fn_with_state(state.clone(), metrics::verify_metrics);
    OpenApiRouter::new().nest(
        "/api/metrics",
        OpenApiRouter::new()
            .routes(routes!(metrics::metrics).layer(verify.clone()))
            .routes(routes!(metrics::grafana_dashboard).layer(verify)),
    )
}

/// Unauthenticated orchestrator liveness and readiness probe routes.
fn health_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(health::healthz))
        .routes(routes!(health::readyz))
}

fn resource_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .merge(session_routes())
        .merge(traffic_routes())
        .merge(cert_routes())
        .merge(info_routes())
        .merge(platform_routes())
        .nest(
            "/mcp",
            OpenApiRouter::new()
                .routes(routes!(oauth2::list_mcp_sessions))
                .routes(routes!(oauth2::revoke_mcp_session)),
        )
        .nest(
            "/upgrade",
            OpenApiRouter::new().routes(routes!(upgrade::upgrade, upgrade::status)),
        )
}

/// The targets and the apps of the deployment platform.
fn platform_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .nest(
            "/platform",
            OpenApiRouter::new()
                .routes(routes!(platform::rotate_platform_key))
                .routes(routes!(
                    platform::get_prune_policy,
                    platform::update_prune_policy
                ))
                .routes(routes!(platform::run_prune))
                .routes(routes!(platform::vacuum_platform_logs))
                .routes(routes!(
                    platform::get_node_alerts,
                    platform::update_node_alerts
                )),
        )
        .nest(
            "/compose",
            OpenApiRouter::new().routes(routes!(platform::resolve_compose_env)),
        )
        .nest(
            "/targets",
            OpenApiRouter::new()
                .routes(routes!(platform::list_targets, platform::add_target))
                .routes(routes!(platform::upgrade_all_targets))
                .routes(routes!(platform::get_target, platform::delete_target))
                .routes(routes!(platform::new_target_token))
                .routes(routes!(platform::upgrade_target))
                .routes(routes!(platform::drain_target))
                .routes(routes!(platform::undrain_target))
                .routes(routes!(platform::set_target_region)),
        )
        .nest(
            "/registries",
            OpenApiRouter::new()
                .routes(routes!(platform::list_registries, platform::add_registry))
                .routes(routes!(
                    platform::update_registry,
                    platform::delete_registry
                )),
        )
        .nest(
            "/env-groups",
            OpenApiRouter::new()
                .routes(routes!(
                    platform::list_env_groups,
                    platform::create_env_group
                ))
                .routes(routes!(
                    platform::get_env_group,
                    platform::update_env_group,
                    platform::delete_env_group
                )),
        )
        .nest(
            "/webhooks",
            OpenApiRouter::new()
                .routes(routes!(webhooks::list_webhooks, webhooks::create_webhook))
                .routes(routes!(webhooks::test_webhook))
                .routes(routes!(
                    webhooks::get_webhook,
                    webhooks::update_webhook,
                    webhooks::delete_webhook
                )),
        )
        .nest(
            "/projects",
            OpenApiRouter::new()
                .routes(routes!(platform::list_projects, platform::create_project))
                .routes(routes!(
                    platform::get_project,
                    platform::update_project,
                    platform::delete_project
                ))
                .routes(routes!(platform::create_environment))
                .routes(routes!(
                    platform::get_environment,
                    platform::update_environment,
                    platform::delete_environment
                ))
                .routes(routes!(
                    platform::get_environment_env,
                    platform::put_environment_env
                ))
                .routes(routes!(platform::diff_environments))
                .routes(routes!(platform::sync_environment_env)),
        )
        .nest(
            "/apps",
            OpenApiRouter::new()
                .routes(routes!(platform::list_apps, platform::add_app))
                .routes(routes!(
                    platform::get_app,
                    platform::update_app,
                    platform::delete_app
                ))
                .routes(routes!(platform::get_app_hooks, platform::update_app_hooks))
                .routes(routes!(
                    platform::get_env,
                    platform::put_env,
                    platform::generate_app_env
                ))
                .routes(routes!(platform::put_git_token, platform::delete_git_token))
                .routes(routes!(
                    platform::new_webhook_secret,
                    platform::delete_webhook_secret
                ))
                .routes(routes!(platform::install_hook))
                .routes(routes!(platform::list_deployments))
                .routes(routes!(platform::get_app_dashboard))
                .routes(routes!(platform::get_app_metrics))
                .routes(routes!(platform::get_app_resource_diagnostics))
                .routes(routes!(platform::get_logs))
                .routes(routes!(platform::get_log_size))
                .routes(routes!(platform::vacuum_app_logs))
                .routes(routes!(platform::logs_live))
                .routes(routes!(platform::get_services))
                .routes(routes!(platform::get_topology))
                .routes(routes!(platform::deploy_app))
                .routes(routes!(platform::stop_app))
                .routes(routes!(platform::start_app))
                .routes(routes!(platform::restart_app))
                .routes(routes!(platform::check_app_update))
                .routes(routes!(platform::upgrade_app_catalog))
                .routes(routes!(
                    platform::get_app_scheduled_commands,
                    platform::create_app_scheduled_command
                ))
                .routes(routes!(
                    platform::update_app_scheduled_command,
                    platform::delete_app_scheduled_command
                ))
                .routes(routes!(platform::run_app_scheduled_command))
                .routes(routes!(platform::terminal))
                .routes(routes!(app_files::list))
                .routes(routes!(app_files::download))
                .routes(routes!(app_files::upload))
                .routes(routes!(app_files::delete))
                .routes(routes!(
                    app_files::list_volume_backups,
                    app_files::create_volume_backup
                ))
                .routes(routes!(
                    app_files::download_volume_backup,
                    app_files::restore_volume_backup,
                    app_files::delete_volume_backup
                ))
                .routes(routes!(app_files::export_volume_archive))
                .routes(
                    routes!(app_files::import_volume_archive)
                        .layer(DefaultBodyLimit::max(MAX_ARCHIVE_BODY)),
                ),
        )
        .nest(
            "/deployments",
            OpenApiRouter::new()
                .routes(routes!(platform::get_deployment))
                .routes(routes!(platform::rollback_deployment))
                .routes(routes!(platform::approve_deployment))
                .routes(routes!(platform::reject_deployment))
                .routes(routes!(platform::cancel_deployment)),
        )
        .nest(
            "/databases",
            OpenApiRouter::new()
                .routes(routes!(databases::engines, databases::refresh_engines))
                .routes(routes!(databases::list, databases::create))
                .routes(routes!(backups::list_s3))
                .routes(routes!(backups::download_s3))
                .routes(routes!(backups::restore_s3))
                .routes(routes!(databases::delete))
                .routes(routes!(databases::clone))
                .routes(routes!(databases::list_replicas, databases::create_replica))
                .routes(routes!(databases::credentials))
                .routes(routes!(databases::tenants))
                .routes(routes!(databases::reset_password))
                .routes(routes!(databases::delete_tenant))
                .routes(routes!(backups::list, backups::create))
                .routes(routes!(backups::download))
                .routes(routes!(backups::delete))
                .routes(routes!(backups::restore))
                .routes(routes!(backups::test_backup))
                .routes(routes!(backups::get_pitr_range, backups::restore_pitr))
                .routes(routes!(backups::archive_wal, backups::list_wal_segments)),
        )
        .nest(
            "/backup-config",
            OpenApiRouter::new().routes(routes!(backups::get_config, backups::put_config)),
        )
        .nest(
            "/backups",
            OpenApiRouter::new()
                .routes(routes!(backups::list_all))
                .routes(routes!(backups::overview))
                .routes(routes!(backups::run_backup_now)),
        )
        .nest(
            "/disaster-recovery",
            OpenApiRouter::new()
                .routes(routes!(disaster_recovery::list, disaster_recovery::create))
                .routes(routes!(disaster_recovery::download))
                .routes(routes!(disaster_recovery::delete))
                .routes(routes!(disaster_recovery::restore))
                .routes(routes!(disaster_recovery::restore_upload))
                .routes(routes!(disaster_recovery::list_s3))
                .routes(routes!(disaster_recovery::download_s3))
                .routes(routes!(disaster_recovery::restore_s3))
                .routes(routes!(disaster_recovery::delete_s3)),
        )
        .nest(
            "/git/connections",
            OpenApiRouter::new()
                .routes(routes!(git::list_connections, git::add_connection))
                .routes(routes!(
                    git::get_connection,
                    git::update_connection,
                    git::delete_connection
                ))
                .routes(routes!(git::authorize_connection))
                .routes(routes!(git::install_github_app))
                .routes(routes!(git::list_repositories))
                .routes(routes!(git::list_branches)),
        )
        .nest(
            "/git/github_apps",
            OpenApiRouter::new().routes(routes!(git::create_github_app)),
        )
}

/// The event stream, the session and the accounts of the caller.
fn session_routes() -> OpenApiRouter<AppState> {
    let session_only = middleware::from_fn(auth::require_session);
    let edit_credential = middleware::from_fn(auth::require_edit_credential);
    OpenApiRouter::new()
        .nest("/events", OpenApiRouter::new().routes(routes!(events)))
        .nest(
            "/session",
            OpenApiRouter::new().routes(routes!(auth::session)),
        )
        .nest(
            "/auth",
            OpenApiRouter::new()
                .routes(routes!(auth::register_passkey).layer(session_only.clone()))
                .routes(routes!(auth::delete_passkey).layer(session_only))
                .routes(routes!(auth::list_tokens))
                .routes(routes!(auth::create_token).layer(edit_credential.clone()))
                .routes(routes!(auth::delete_token).layer(edit_credential)),
        )
        .nest(
            "/accounts",
            OpenApiRouter::new()
                .routes(routes!(accounts::list, accounts::add))
                .routes(routes!(accounts::put, accounts::delete)),
        )
        .nest(
            "/banned-ips",
            OpenApiRouter::new()
                .routes(routes!(ban::list_banned_ips))
                .routes(routes!(ban::unban_ip)),
        )
}

/// The ports, the proxies and the access lists that carry the traffic.
fn traffic_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .nest("/ports", port_routes())
        .nest("/proxies", proxy_routes())
        .nest("/access_lists", access_list_routes())
        .nest("/error-page-themes", error_page_theme_routes())
        .nest(
            "/traffic",
            OpenApiRouter::new()
                .routes(routes!(traffic::get))
                .routes(routes!(traffic::live))
                .routes(routes!(traffic::geo))
                .routes(routes!(traffic::replay))
                .routes(routes!(traffic::get_entry))
                .routes(routes!(traffic::list_connections))
                .routes(routes!(traffic::terminate_connection))
                .routes(routes!(traffic::priority_stats)),
        )
        .nest(
            "/grpc",
            OpenApiRouter::new()
                .routes(routes!(grpc::reflect_standalone))
                .routes(routes!(grpc::invoke_standalone))
                .routes(routes!(grpc::health_standalone)),
        )
        .nest(
            "/system/anomalies",
            OpenApiRouter::new()
                .routes(routes!(anomaly::get_snapshot))
                .routes(routes!(anomaly::get_rules, anomaly::update_rules))
                .routes(routes!(anomaly::dismiss)),
        )
        .nest(
            "/security/quarantine",
            OpenApiRouter::new()
                .routes(routes!(quarantine::get_config, quarantine::update_config))
                .routes(routes!(quarantine::list, quarantine::add))
                .routes(routes!(quarantine::delete)),
        )
        .nest(
            "/security/geoip",
            OpenApiRouter::new()
                .routes(routes!(geoip::status))
                .routes(routes!(geoip::update_config))
                .routes(routes!(geoip::update_database)),
        )
        .nest(
            "/security/headers",
            OpenApiRouter::new()
                .routes(routes!(security_headers::list_profiles))
                .routes(routes!(security_headers::analyze_headers)),
        )
}

fn port_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(ports::list, ports::add))
        .routes(routes!(ports::get, ports::put, ports::delete))
        .routes(routes!(ports::status))
        .routes(routes!(ports::reset))
        .routes(routes!(ports::update_early_data))
        .routes(routes!(ports::update_transparent))
        .routes(routes!(ports::interfaces))
}

fn proxy_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(proxies::list, proxies::add))
        .routes(routes!(proxies::dry_run))
        .routes(routes!(grpc::reflect_proxy))
        .routes(routes!(grpc::invoke_proxy))
        .routes(routes!(grpc::health_proxy))
        .routes(routes!(security_headers::get_proxy_security_headers))
        .routes(routes!(
            security_headers::apply_proxy_security_header_profile
        ))
        .routes(routes!(proxies::get, proxies::put, proxies::delete))
        .routes(routes!(proxies::get_priority, proxies::put_priority))
        .routes(routes!(
            proxies::list_dictionaries,
            proxies::create_dictionary
        ))
        .routes(routes!(proxies::get_dictionary, proxies::delete_dictionary))
        .routes(routes!(proxies::status))
        .routes(routes!(proxies::purge_cache, proxies::purge_cache_post))
}

fn access_list_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(access_lists::list, access_lists::add))
        .routes(routes!(
            access_lists::get,
            access_lists::put,
            access_lists::delete
        ))
}

fn error_page_theme_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(error_page_themes::list, error_page_themes::add))
        .routes(routes!(error_page_themes::reset_defaults))
        .routes(routes!(
            error_page_themes::get,
            error_page_themes::put,
            error_page_themes::delete
        ))
}

/// The certificates, the ACME accounts and the named DNS credentials.
fn cert_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .nest("/certs", cert_file_routes())
        .nest("/acme", acme_routes())
        .nest("/dns_credentials", dns_credential_routes())
}

/// The named DNS credentials that the ACME entries reference.
fn dns_credential_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(dns_credentials::list, dns_credentials::add))
        .routes(routes!(
            dns_credentials::get,
            dns_credentials::put,
            dns_credentials::delete
        ))
}

fn cert_file_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(certs::list))
        .routes(routes!(certs::self_sign))
        .routes(routes!(certs::upload).layer(DefaultBodyLimit::max(MAX_CONFIG_BODY)))
        .routes(routes!(certs::delete_many))
        .routes(routes!(certs::check_coverage))
        .routes(routes!(certs::verify_cname))
        .routes(routes!(certs::get_ct_config, certs::put_ct_config))
        .routes(routes!(certs::get_ct_status))
        .routes(routes!(certs::list_ct_entries))
        .routes(routes!(certs::check_ct_now))
        .routes(routes!(certs::dismiss_ct_alert))
        .routes(routes!(certs::get, certs::delete))
        .routes(routes!(certs::download))
}

fn acme_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(acme::list, acme::add))
        .routes(routes!(acme::get, acme::put, acme::delete))
        .routes(routes!(acme::order, acme::cname_instructions))
}

/// The read-only views of the server plus the settings and the audit log.
fn info_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .nest("/audit", OpenApiRouter::new().routes(routes!(audit::list)))
        .nest("/config", config_routes())
        .nest("/logs", OpenApiRouter::new().routes(routes!(logs::get)))
        .merge(state_routes())
}

fn config_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(config::get, config::put))
        .routes(routes!(config::test_notification))
        .routes(routes!(config::backup))
        .routes(routes!(config::restore).layer(DefaultBodyLimit::max(MAX_CONFIG_BODY)))
}

/// The views of the running server: build info, CDN ranges, discovery and cluster state.
fn state_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .nest(
            "/app_info",
            OpenApiRouter::new().routes(routes!(app_info::get)),
        )
        .nest(
            "/dashboard",
            OpenApiRouter::new().routes(routes!(dashboard::get)),
        )
        .nest(
            "/cdn",
            OpenApiRouter::new()
                .routes(routes!(cdn::get))
                .routes(routes!(cdn::refresh)),
        )
        .nest(
            "/store",
            OpenApiRouter::new()
                .routes(routes!(store::get))
                .routes(routes!(store::refresh)),
        )
        .nest(
            "/discovery",
            OpenApiRouter::new().routes(routes!(discovery::list)),
        )
        .nest(
            "/workers",
            OpenApiRouter::new().routes(routes!(workers::list)),
        )
        .nest(
            "/firewall",
            OpenApiRouter::new().routes(routes!(firewall::status)),
        )
}

/// Streams the server events as Server-Sent Events. Each event carries one JSON `ServerEvent`.
#[utoipa::path(
    get,
    path = "/",
    tag = "events",
    operation_id = "subscribe_events",
    responses(
        (status = 200, description = "The event stream.", content_type = "text/event-stream", body = ServerEvent),
        ErrorResponses
    )
)]
async fn events(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    Extension(sign_in): Extension<auth::SignIn>,
) -> Sse<impl Stream<Item = Result<Event, axum::Error>>> {
    let stream = StreamWrapper::new(&state, caller, sign_in);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// The server events that the account of the stream sees. The stream ends when the account
/// changes or is removed, or when the session or the token that opened it ends.
struct StreamWrapper {
    inner: ReceiverStream<Result<Event, axum::Error>>,
    counter: Arc<AtomicUsize>,
    sender: Sender<ServerCommand>,
}

fn send_broadcast_toggle(sender: Sender<ServerCommand>, enabled: bool) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = sender
                .send(ServerCommand::SetBroadcastEvents { enabled })
                .await;
        });
    }
}

impl StreamWrapper {
    fn new(state: &AppState, caller: Caller, sign_in: auth::SignIn) -> Self {
        let counter = state.event_listener_counter.clone();
        let sender = state.sender.clone();
        if counter.fetch_add(1, Ordering::Relaxed) == 0 {
            send_broadcast_toggle(sender.clone(), true);
        }
        let initial_account = state.accounts.borrow().get(&caller.username).cloned();
        let (tx, rx) = mpsc::channel(32);
        let state_clone = state.clone();

        tokio::spawn(async move {
            run_event_stream(state_clone, caller, initial_account, sign_in, tx).await;
        });

        Self {
            inner: ReceiverStream::new(rx),
            counter,
            sender,
        }
    }
}

async fn handle_broadcast_event(
    state: &AppState,
    caller: &Caller,
    sign_in: &auth::SignIn,
    event: ServerEvent,
    tx: &mpsc::Sender<Result<Event, axum::Error>>,
) -> bool {
    if !sign_in.holds(state).await {
        return false;
    }
    if let Some(event) = caller.visible_event(event) {
        return tx.send(Event::default().json_data(event)).await.is_ok();
    }
    true
}

async fn run_event_stream(
    state: AppState,
    caller: Caller,
    initial_account: Option<AccountEntry>,
    sign_in: auth::SignIn,
    tx: mpsc::Sender<Result<Event, axum::Error>>,
) {
    let mut broadcast = state.event.subscribe();
    let mut accounts_stream = WatchStream::new(state.accounts.clone());
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                if !sign_in.holds(&state).await {
                    break;
                }
            }
            account = accounts_stream.next() => {
                let Some(directory) = account else { break; };
                if directory.get(&caller.username) != initial_account.as_ref() {
                    break;
                }
            }
            event = broadcast.recv() => {
                match event {
                    Ok(event) => {
                        if !handle_broadcast_event(
                            &state,
                            &caller,
                            &sign_in,
                            event,
                            &tx,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!("event stream lagged, skipped {n} events");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

impl Stream for StreamWrapper {
    type Item = Result<Event, axum::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.inner.poll_next_unpin(cx)
    }
}

impl Drop for StreamWrapper {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::Release) == 1 {
            send_broadcast_toggle(self.sender.clone(), false);
        }
    }
}

pub enum AppError {
    NotFound,
    BadRequest(String),
    Anyhow(anyhow::Error),
    R3v3rs3(r3v3rs3_api::error::Error),
    /// An API error whose answer names, as `Retry-After`, when the client may try again.
    RetryAfter(r3v3rs3_api::error::Error, std::time::Duration),
}

impl From<anyhow::Error> for AppError {
    fn from(err: anyhow::Error) -> Self {
        AppError::Anyhow(err)
    }
}

impl From<r3v3rs3_api::error::Error> for AppError {
    fn from(err: r3v3rs3_api::error::Error) -> Self {
        AppError::R3v3rs3(err)
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "not found"),
            Self::BadRequest(err) => write!(f, "{err}"),
            Self::Anyhow(err) => write!(f, "{err}"),
            Self::R3v3rs3(err) | Self::RetryAfter(err, _) => write!(f, "{err}"),
        }
    }
}

/// The answer of an API error. A ban of the address knows its own end.
fn api_error_response(err: Error, wait: Option<std::time::Duration>) -> Response {
    let seconds = match (&err, wait) {
        (_, Some(wait)) => Some(retry_after_seconds(wait)),
        (Error::IpBanned { seconds }, None) => Some((*seconds).max(1)),
        _ => None,
    };
    let code = StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorMessage {
        message: err.to_string(),
        error: Some(err),
        request_id: None,
    };
    let mut res = (code, Json(body)).into_response();
    if let Some(seconds) = seconds {
        res.headers_mut().insert(RETRY_AFTER, seconds.into());
    }
    res
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (code, message) = match self {
            AppError::NotFound => (StatusCode::NOT_FOUND, "NOT_FOUND".to_string()),
            AppError::BadRequest(err) => (StatusCode::BAD_REQUEST, err),
            AppError::Anyhow(err) => {
                error!(%err, "internal server error");
                let message = "Internal server error".to_string();
                (StatusCode::INTERNAL_SERVER_ERROR, message)
            }
            AppError::R3v3rs3(err) => return api_error_response(err, None),
            AppError::RetryAfter(err, wait) => return api_error_response(err, Some(wait)),
        };
        (
            code,
            Json(ErrorMessage {
                message,
                error: None,
                request_id: None,
            }),
        )
            .into_response()
    }
}

fn is_safe_filename_char(c: char) -> bool {
    c != '"' && c != ';' && c != '\\' && !c.is_control()
}

/// Builds a sanitized Content-Disposition attachment header value, stripping quotes, semicolons,
/// backslashes, and control characters to prevent header and parameter injection.
pub fn content_disposition_attachment(filename: &str, default_fallback: &str) -> String {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(default_fallback);
    let sanitized: String = base.chars().filter(|&c| is_safe_filename_char(c)).collect();
    let trimmed = sanitized.trim();
    let safe_name = if trimmed.is_empty() {
        default_fallback
    } else {
        trimmed
    };
    format!("attachment; filename=\"{safe_name}\"")
}

#[derive(Clone)]
pub struct AppState {
    pub sender: mpsc::Sender<ServerCommand>,
    pub event: broadcast::Sender<ServerEvent>,
    pub event_listener_counter: Arc<AtomicUsize>,
    /// The accounts that the sessions belong to.
    pub accounts: watch::Receiver<Arc<AccountDirectory>>,
    /// Asks the server process for an upgrade or a restart. The channel closes when the process
    /// stops.
    pub process: mpsc::Sender<ProcessRequest>,
    /// The step of the upgrade that runs at the moment, for the status endpoint.
    pub upgrade_stage: Arc<std::sync::Mutex<Option<UpgradeStage>>>,
    pub data: Arc<Mutex<Data>>,
}

impl AppState {
    /// Runs an RPC method for the account of a request. It fails after [`SERVER_TIMEOUT`]. A
    /// method that the server already took can still run after that.
    pub async fn call<T>(&self, caller: &Caller, method: T) -> Result<Box<T::Output>, Error>
    where
        T: RpcMethod,
    {
        tokio::time::timeout(SERVER_TIMEOUT, self.wait_for_answer(caller, method))
            .await
            .unwrap_or(Err(Error::FailedToInvokeRpc))
    }

    /// Sends a command that has no answer to the server.
    pub async fn send(&self, command: ServerCommand) -> Result<(), Error> {
        self.sender
            .send_timeout(command, SERVER_TIMEOUT)
            .await
            .map_err(|_| Error::FailedToInvokeRpc)
    }

    async fn wait_for_answer<T>(&self, caller: &Caller, method: T) -> Result<Box<T::Output>, Error>
    where
        T: RpcMethod,
    {
        let mut data = self.data.lock().await;
        // The calls that timed out or whose client left wait for no answer any more.
        data.rpc_callbacks.retain(|_, tx| !tx.is_closed());
        let id = data.rpc_counter;
        data.rpc_counter += 1;

        let (tx, rx) = oneshot::channel();
        data.rpc_callbacks.insert(id, tx);
        std::mem::drop(data);

        let arg = Box::new(RpcWrapper::new(method)) as Box<dyn ErasedRpcMethod>;
        let command = ServerCommand::CallMethod {
            id,
            arg,
            caller: caller.clone(),
        };
        if self.sender.send(command).await.is_err() {
            // The server stopped, so no answer comes and `rx` must not wait for one.
            self.data.lock().await.rpc_callbacks.remove(&id);
        }

        match rx.await {
            Ok(v) => match v {
                Ok(value) => value.downcast().map_err(|_| Error::FailedToInvokeRpc),
                Err(err) => Err(err),
            },
            Err(_) => Err(Error::FailedToInvokeRpc),
        }
    }

    /// Runs an RPC method for the admin API itself, outside the request of an account.
    pub async fn call_system<T>(&self, method: T) -> Result<Box<T::Output>, Error>
    where
        T: RpcMethod,
    {
        self.call(&Caller::system(), method).await
    }

    /// Sends an event to the outbound webhooks of the platform that runs now. A platform that is
    /// off has no webhooks.
    async fn dispatch_webhook_event(
        &self,
        event: r3v3rs3_api::webhook::WebhookEvent,
        summary: String,
        data: serde_json::Value,
    ) {
        match self.call_system(GetPlatform).await {
            Ok(platform) => platform.dispatch_webhook_event(event, summary, data).await,
            Err(err) => error!(%event, %err, "no webhook got the event"),
        }
    }

    /// Records a change that the admin API makes outside the RPC methods, for example a sign-in.
    pub async fn record_audit(&self, username: &str, client: Option<IpAddr>, record: AuditRecord) {
        let audit = self.data.lock().await.audit.clone();
        if let Some(audit) = audit {
            audit.record(username, client, record);
        }
    }
}

pub type CallbackData = Result<Box<dyn Any + Send + Sync>, Error>;

pub struct Data {
    pub app_info: AppInfo,
    pub config: AppConfig,
    /// The server replaces these sessions with its own sessions at the start of the admin API.
    pub sessions: Arc<dyn SessionBackend>,
    /// The failed sign-ins and the wrong TOTP codes. The server replaces these counters with the
    /// ones of its proxies at the start of the admin API, and removes their expired entries.
    pub login_attempts: SharedLoginAttempts,
    pub passkey_challenges: auth::PasskeyChallenges,
    /// The server replaces these bans with the ones of its proxies at the start of the admin API.
    pub ip_bans: SharedIpBans,
    pub log: Arc<LogReader>,
    /// The audit log of the server. The admin API reads it at its start.
    pub audit: Option<Arc<AuditLog>>,

    pub rpc_counter: usize,
    pub rpc_callbacks: HashMap<usize, oneshot::Sender<CallbackData>>,
    /// The authorization codes and tokens of the MCP clients.
    pub mcp: oauth2::McpAuthorizations,
}

impl Data {
    pub async fn new(app_info: AppInfo) -> anyhow::Result<Self> {
        let log = app_info.log_path.join("log.db");
        Ok(Self {
            app_info,
            config: AppConfig::default(),
            sessions: Arc::new(LocalSessions::default()),
            login_attempts: Default::default(),
            passkey_challenges: Default::default(),
            ip_bans: Default::default(),
            log: Arc::new(LogReader::new(&log).await?),
            audit: None,
            rpc_counter: 0,
            rpc_callbacks: HashMap::new(),
            mcp: oauth2::McpAuthorizations::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use axum::http::{HeaderMap, Request};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tower_governor::key_extractor::KeyExtractor;

    #[tokio::test]
    async fn resolved_client_ip_extractor_uses_forwarded_header_behind_proxy() {
        let temp_dir = std::env::temp_dir().join(format!(
            "r3-webhook-rate-{}",
            r3v3rs3_api::id::ShortId::new()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let _ = crate::log::open_database(&temp_dir.join("log.db"))
            .await
            .unwrap();
        let app_info = crate::config::app_info("0.0.0-test", &temp_dir, &temp_dir);
        let data = Arc::new(Mutex::new(Data::new(app_info).await.unwrap()));
        let (sender, _) = mpsc::channel(1);
        let (event, _) = broadcast::channel(1);
        let (_, accounts) = watch::channel(Arc::new(Default::default()));
        let (process, _) = mpsc::channel(1);
        let state = AppState {
            sender,
            event,
            event_listener_counter: Arc::new(AtomicUsize::new(0)),
            accounts,
            process,
            upgrade_stage: Arc::new(std::sync::Mutex::new(None)),
            data,
        };

        let extractor = ResolvedClientIpKeyExtractor {
            state: state.clone(),
        };
        let loopback = || ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));

        // A loopback peer is not a trusted proxy on its own.
        let req = Request::builder()
            .header("x-forwarded-for", "203.0.113.195")
            .extension(loopback())
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, IpAddr::V4(Ipv4Addr::LOCALHOST));

        // A request that the proxy of this process handed over counts for the peer of the proxy
        // connection. A header that the client wrote there names no other address.
        let attacker = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let mut forged = HeaderMap::new();
        forged.insert("x-forwarded-for", "198.51.100.99".parse().unwrap());
        let req = Request::builder()
            .header("x-forwarded-for", "198.51.100.99")
            .extension(ConnectInfo(SocketAddr::new(attacker, 0)))
            .extension(crate::proxy::http::client_ip::ProxiedClient {
                peer: attacker,
                remote: attacker,
                forwarded: forged,
                secure: true,
                host: None,
            })
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, attacker);

        state.data.lock().await.config.admin.trusted_proxies =
            vec!["127.0.0.1/32".parse().unwrap()];
        // The client wrote 203.0.113.195 itself; the trusted proxy appended the real client.
        let req = Request::builder()
            .header("x-forwarded-for", "203.0.113.195, 198.51.100.20")
            .extension(loopback())
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20)));

        // X-Real-IP is never read, because a proxy that does not write it passes the client's on.
        let req = Request::builder()
            .header("x-real-ip", "198.51.100.5")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, IpAddr::V4(Ipv4Addr::LOCALHOST));

        let req = Request::builder()
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));

        let req = Request::builder()
            .header("x-forwarded-for", "1.2.3.4")
            .extension(ConnectInfo(SocketAddr::from(([198, 51, 100, 10], 12345))))
            .body(())
            .unwrap();
        let key = extractor.extract(&req).unwrap();
        assert_eq!(key, IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    /// The state of an admin API whose server reads the other end of `sender`, and its directory.
    async fn state_with(
        sender: mpsc::Sender<ServerCommand>,
    ) -> anyhow::Result<(AppState, std::path::PathBuf)> {
        let dir = std::env::temp_dir().join(format!(
            "r3-admin-state-{}",
            r3v3rs3_api::id::ShortId::new()
        ));
        std::fs::create_dir_all(&dir)?;
        crate::log::open_database(&dir.join("log.db")).await?;
        let app_info = crate::config::app_info("0.0.0-test", &dir, &dir);
        let state = AppState {
            sender,
            event: broadcast::channel(1).0,
            event_listener_counter: Arc::new(AtomicUsize::new(0)),
            accounts: watch::channel(Arc::new(Default::default())).1,
            process: mpsc::channel(1).0,
            upgrade_stage: Arc::new(std::sync::Mutex::new(None)),
            data: Arc::new(Mutex::new(Data::new(app_info).await?)),
        };
        Ok((state, dir))
    }

    /// The longest time that a request to a stopped server may wait for its error.
    const STOPPED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// The requirement: a request that reaches the panel after the server stopped gets an error.
    #[tokio::test]
    async fn a_call_to_a_stopped_server_fails() -> anyhow::Result<()> {
        let (sender, commands) = mpsc::channel(1);
        drop(commands);
        let (state, dir) = state_with(sender).await?;
        let call = state.call_system(GetConfig);
        let result = tokio::time::timeout(STOPPED_TIMEOUT, call).await;
        std::fs::remove_dir_all(&dir)?;
        assert!(matches!(result?, Err(Error::FailedToInvokeRpc)));
        Ok(())
    }

    /// The requirement: anyone can call the readiness probe, so it tells only that the server is
    /// not ready. The name of the failed part and its error are for the server log.
    #[tokio::test]
    async fn the_readiness_probe_hides_why_the_server_is_not_ready() -> anyhow::Result<()> {
        use anyhow::Context as _;
        let (sender, commands) = mpsc::channel(1);
        drop(commands);
        let (state, dir) = state_with(sender).await?;
        let answer = health::readyz(State(state)).await;
        std::fs::remove_dir_all(&dir)?;
        let (status, Json(body)) = answer.err().context("the server is ready")?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let expected =
            serde_json::json!({"status": "not_ready", "message": "The server is not ready."});
        assert_eq!(serde_json::to_value(body)?, expected);
        Ok(())
    }

    /// The requirement: a request whose command the server took but did not answer before it
    /// stopped gets an error.
    #[tokio::test]
    async fn a_call_that_the_stopping_server_drops_fails() -> anyhow::Result<()> {
        let (sender, mut commands) = mpsc::channel(1);
        let (answers, callback) = mpsc::channel(1);
        let (state, dir) = state_with(sender).await?;
        spawn_rpc_callbacks(callback, state.data.clone());
        let server = async {
            let command = commands.recv().await;
            drop(answers);
            command
        };
        let calls = async { tokio::join!(state.call_system(GetConfig), server) };
        let ended = tokio::time::timeout(STOPPED_TIMEOUT, calls).await;
        std::fs::remove_dir_all(&dir)?;
        let (result, command) = ended?;
        assert!(matches!(command, Some(ServerCommand::CallMethod { .. })));
        assert!(matches!(result, Err(Error::FailedToInvokeRpc)));
        Ok(())
    }

    /// Longer than any request may wait for a server that does not answer.
    const STALLED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    /// The requirement: a server loop that hangs must not hold an admin request for ever. The
    /// first call fills the command channel, so the second one waits for a free place.
    #[tokio::test]
    async fn calls_to_a_stalled_server_fail() -> anyhow::Result<()> {
        let (sender, commands) = mpsc::channel(1);
        let (state, dir) = state_with(sender).await?;
        tokio::time::pause();
        let calls =
            async { tokio::join!(state.call_system(GetConfig), state.call_system(GetConfig)) };
        let ended = tokio::time::timeout(STALLED_TIMEOUT, calls).await;
        drop(commands);
        std::fs::remove_dir_all(&dir)?;
        let (sent, waiting) = ended?;
        assert!(matches!(sent, Err(Error::FailedToInvokeRpc)));
        assert!(matches!(waiting, Err(Error::FailedToInvokeRpc)));
        Ok(())
    }

    /// The requirement: clients that leave while a server loop hangs must not fill the memory
    /// with calls that nobody waits for.
    #[tokio::test]
    async fn abandoned_calls_do_not_pile_up() -> anyhow::Result<()> {
        let (sender, commands) = mpsc::channel(1);
        let (state, dir) = state_with(sender).await?;
        tokio::time::pause();
        for _ in 0..10 {
            let call = state.call_system(GetConfig);
            let left = tokio::time::timeout(std::time::Duration::from_secs(1), call).await;
            assert!(left.is_err());
        }
        let waiting = state.data.lock().await.rpc_callbacks.len();
        drop(commands);
        std::fs::remove_dir_all(&dir)?;
        assert!(waiting <= 1, "{waiting} abandoned calls are left");
        Ok(())
    }

    #[tokio::test]
    async fn app_error_anyhow_masks_internal_details_in_500_response() {
        let sensitive_err =
            anyhow::anyhow!("sqlite3 /var/data/r3v3rs3.db disk I/O error table users");
        let response = AppError::Anyhow(sensitive_err).into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(!body_str.contains("disk I/O error"));
        assert!(!body_str.contains("/var/data/r3v3rs3.db"));
        assert!(body_str.contains("Internal server error"));
    }

    #[test]
    fn content_disposition_attachment_sanitizes_injected_parameters() {
        assert_eq!(
            content_disposition_attachment("/path/to/test.txt", "file"),
            "attachment; filename=\"test.txt\""
        );
        assert_eq!(
            content_disposition_attachment("test.txt\"; filename*=\"evil.sh", "file"),
            "attachment; filename=\"test.txt filename*=evil.sh\""
        );
        assert_eq!(
            content_disposition_attachment("evil\r\nname.txt", "file"),
            "attachment; filename=\"evilname.txt\""
        );
        assert_eq!(
            content_disposition_attachment(";;;\"\"\"", "fallback.txt"),
            "attachment; filename=\"fallback.txt\""
        );
    }

    #[tokio::test]
    async fn send_broadcast_toggle_delivers_reliably_even_when_channel_is_full() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(ServerCommand::SetBroadcastEvents { enabled: true })
            .unwrap();
        send_broadcast_toggle(tx, false);

        let first = rx.recv().await.unwrap();
        assert!(matches!(
            first,
            ServerCommand::SetBroadcastEvents { enabled: true }
        ));

        let second = rx.recv().await.unwrap();
        assert!(matches!(
            second,
            ServerCommand::SetBroadcastEvents { enabled: false }
        ));
    }

    #[test]
    fn rate_limit_error_response_includes_retry_after_and_governor_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-after", HeaderValue::from_static("42"));
        let error = GovernorError::TooManyRequests {
            wait_time: 42,
            headers: Some(headers),
        };
        let response = rate_limit_error_response(StatusCode::TOO_MANY_REQUESTS, error);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "42");
        assert_eq!(response.headers().get("x-ratelimit-after").unwrap(), "42");

        let bare_error = GovernorError::TooManyRequests {
            wait_time: 15,
            headers: None,
        };
        let bare_response = rate_limit_error_response(StatusCode::TOO_MANY_REQUESTS, bare_error);
        assert_eq!(bare_response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(bare_response.headers().get(RETRY_AFTER).unwrap(), "15");
    }

    /// A refusal that ends by itself tells the client when to try again (RFC 6585 section 4):
    /// `Retry-After` holds whole seconds (RFC 9110 section 10.2.3), rounded up so the client
    /// does not come back before the limit ends. An error that waiting does not fix has none.
    #[test]
    fn a_limit_answer_names_the_seconds_to_wait() {
        let wait = std::time::Duration::from_millis(41_200);
        let blocked = AppError::RetryAfter(Error::TooManyLoginAttempts, wait).into_response();
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(blocked.headers().get(RETRY_AFTER).unwrap(), "42");

        let banned = AppError::R3v3rs3(Error::IpBanned { seconds: 300 }).into_response();
        assert_eq!(banned.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(banned.headers().get(RETRY_AFTER).unwrap(), "300");

        let wrong = AppError::R3v3rs3(Error::InvalidLoginCredentials).into_response();
        assert!(wrong.headers().get(RETRY_AFTER).is_none());
    }

    /// An attacker with many addresses must not fill the memory of a rate limiter, so the pruner
    /// forgets an address whose limit ended. An address that is still limited stays limited.
    #[tokio::test]
    async fn the_pruner_forgets_only_addresses_whose_limit_ended() {
        let governor_conf = GovernorConfigBuilder::default()
            .per_second(1)
            .burst_size(1)
            .finish()
            .unwrap();
        let limiter = governor_conf.limiter().clone();
        let [ended, limited] = [1, 2].map(|last| std::net::IpAddr::from([192, 0, 2, last]));
        assert!(limiter.check_key(&ended).is_ok());
        // The limiter keeps an address for one more period after its limit ended.
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        assert!(limiter.check_key(&limited).is_ok());
        assert_eq!(limiter.len(), 2);

        let pruned = limiter.clone();
        spawn_rate_limiter_pruner(vec![Box::new(move || pruned.retain_recent())]);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(limiter.len(), 1);
        assert!(limiter.check_key(&limited).is_err());
    }
}
