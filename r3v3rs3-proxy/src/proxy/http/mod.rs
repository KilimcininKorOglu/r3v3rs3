use self::{
    auth::{AuthContext, AuthRejection},
    cache::CacheRequest,
    compression::ResponseCompression,
    error::ProxyError,
    header_rules::HeaderVariables,
    page::PagePreferences,
    pool::{Upstream, UpstreamClients, UpstreamH2c},
    route::{FilteredRoute, Router},
};
use super::{
    PortContextEvent, ProxyRegistries,
    proxy_protocol::{self, Client},
    spawn_connection,
    tls::{
        CertResolver, ClientCertInfo, Handshake, PortTls, TlsTermination, port_acceptor, port_tls,
        server_cert_resolver,
    },
};
use crate::certs::cert_list::CertList;
use crate::log::logged_request_id;
use anyhow::Context as _;
use arc_swap::{ArcSwap, Cache};
use bytes::{Buf, Bytes};
use futures::{Stream, StreamExt};
use h3::{
    quic::{BidiStream, SendStream as _},
    server::RequestStream,
};
use http_body_util::{BodyExt, BodyStream, Full, StreamBody, combinators::BoxBody};
use hyper::{
    Method, Request, Response, StatusCode, Uri, Version,
    body::{Body, Frame, Incoming},
    header::{
        AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, DATE, ETAG, HOST,
        HeaderName, LOCATION,
    },
    http::{
        HeaderValue,
        uri::{Authority, Parts, PathAndQuery, Scheme},
    },
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use quinn::{
    crypto::rustls::QuicServerConfig,
    rustls::{ServerConfig, pki_types::CertificateDer, server::WebPkiClientVerifier},
};
use r3v3rs3_api::app::{Http2Limits, Http3Limits};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::port::{PortStatus, SocketState};
use r3v3rs3_api::priority::StreamPriorityConfig;
use r3v3rs3_api::vhost::VirtualHost;
use r3v3rs3_api::{port::PortEntry, proxy::ProxyEntry, proxy_protocol::ProxyProtocolReceive};
use rewriter::{RequestRewriter, ResponseRewriter, ResponseRewriterBuilder};
use std::{net::SocketAddr, ops::ControlFlow, sync::Arc, time::SystemTime};
use tokio::{io::AsyncWriteExt, net::TcpStream, task::JoinHandle};
use tokio::{
    io::{AsyncRead, AsyncWrite, BufStream},
    sync::Notify,
};
use tokio_rustls::{TlsAcceptor, rustls::pki_types::ServerName};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Level, Span, debug, error, info, span};

pub mod affinity;
pub mod auth;
mod body_limit;
mod body_progress;
mod byte_count;
use byte_count::ByteCountBody;
pub(crate) mod bot;
pub(crate) mod cache;
pub mod client_ip;
mod compression;
pub(crate) mod concurrency_limit;
mod cookie;
mod drain;
mod error;
pub mod filter;
mod fixed;
pub(crate) mod grpc_web;
pub mod header_rules;
mod max_forwards;
mod mirror;
pub mod page;
pub mod pool;
pub(crate) mod rate_limit;
pub(crate) mod redact;
pub mod redirect;
pub mod rewrite;
mod rewriter;
mod route;
mod target;
pub(crate) mod trace;

pub use auth::SessionService;
pub use drain::is_event_stream;

const MAX_BUFFER_SIZE: usize = 4096;
const HTTP2_MAX_FRAME_SIZE: usize = 16384;
/// Builds the server-side connection builder with the HTTP/2 flood limits. The limits come from
/// the global config or from the options of the port. Every server-side connection of the admin
/// API, the challenge handler and the proxies uses this builder.
pub fn http_server_builder(
    limits: &r3v3rs3_api::app::Http2Limits,
) -> hyper_util::server::conn::auto::Builder<TokioExecutor> {
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(std::time::Duration::from_secs(30));
    builder
        .http2()
        .timer(hyper_util::rt::TokioTimer::new())
        .max_header_list_size(limits.max_header_list_size)
        .max_pending_accept_reset_streams(limits.max_pending_accept_reset_streams);
    builder
}

/// Starts a client connection of an HTTP port.
pub struct HttpStarter {
    /// `None` when the TLS config of the port is invalid.
    tls_acceptor: Option<Option<TlsAcceptor>>,
    proxy_protocol: Option<Arc<ProxyProtocolReceive>>,
    http2: Http2Limits,
    shared: Arc<ArcSwap<SharedContext>>,
    stop_notifier: Arc<Notify>,
    draining: CancellationToken,
    span: Span,
}

impl HttpStarter {
    /// `challenge` is the TLS config of the active TLS-ALPN-01 challenges.
    pub fn start(self, stream: BufStream<TcpStream>, challenge: Option<Arc<ServerConfig>>) {
        let Some(tls) = port_tls(self.tls_acceptor, challenge) else {
            return;
        };
        let (shared, stop_notifier) = (Cache::new(self.shared), self.stop_notifier);
        let (proxy_protocol, span) = (self.proxy_protocol, self.span.clone());
        let (http2, draining) = (self.http2, self.draining);
        let peer = stream.get_ref().peer_addr().ok();
        let task = async move {
            let client = proxy_protocol::accept(stream, proxy_protocol.as_deref())
                .await
                .context("proxy protocol")?;
            let pipe = start(client, tls, http2, shared, stop_notifier, draining, span).await?;
            if let Some(pipe) = pipe {
                drain::finish_pipe(pipe).await;
            }
            Ok(())
        };
        spawn_connection(self.span, peer, task);
    }
}

#[derive(Debug)]
pub struct HttpPortContext {
    pub listen: SocketAddr,
    status: PortStatus,
    span: Span,
    tls_termination: Option<TlsTermination>,
    proxy_protocol: Option<Arc<ProxyProtocolReceive>>,
    /// The effective HTTP/2 flood limits: the port override or the global config.
    http2_limits: Http2Limits,
    /// The effective HTTP/3 stream limits: the port override or the global config.
    http3_limits: Http3Limits,
    /// The stream priority of the proxies and routes that did not turn on their own.
    stream_priority: Option<StreamPriorityConfig>,
    h3_server_config: Option<Arc<quinn::ServerConfig>>,
    shared: Arc<ArcSwap<SharedContext>>,
    stop_notifier: Arc<Notify>,
    /// Cancelled when the server stops, so the connections take no further request.
    draining: CancellationToken,
}

impl HttpPortContext {
    pub fn new(
        entry: &PortEntry,
        global_http2: &Http2Limits,
        global_http3: &Http3Limits,
    ) -> Result<Self, Error> {
        let span = span!(
            Level::INFO,
            "proxy",
            resource_id = entry.id.to_string(),
            listen = %entry.port.listen
        );
        let enter = span.clone();
        let _enter = enter.enter();

        info!("initializing http proxy");
        let listen = entry.port.listen.socket_addr()?;

        let tls_termination = if let Some(tls) = &entry.port.opts.tls_termination {
            let alpn = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Some(TlsTermination::new(tls, alpn)?)
        } else if entry.port.listen.is_tls() {
            return Err(Error::TlsTerminationConfigMissing);
        } else {
            None
        };

        Ok(Self {
            listen,
            status: Default::default(),
            span,
            tls_termination,
            proxy_protocol: entry.port.opts.proxy_protocol.clone().map(Arc::new),
            http2_limits: entry.port.opts.http2_limits.unwrap_or(*global_http2),
            http3_limits: entry.port.opts.http3_limits.unwrap_or(*global_http3),
            stream_priority: entry.port.opts.stream_priority.clone(),
            h3_server_config: None,
            shared: Arc::new(ArcSwap::from_pointee(SharedContext {
                router: Default::default(),
                header_rewriter: Default::default(),
                geoip: Arc::new(crate::proxy::geoip::GeoIpResolver::empty()),
                quarantine: Arc::new(crate::security::AutoQuarantineTracker::default()),
                certs: Default::default(),
            })),
            stop_notifier: Arc::new(Notify::new()),
            draining: CancellationToken::new(),
        })
    }

    /// The effective HTTP/2 flood limits of this port.
    pub fn http2_limits(&self) -> &Http2Limits {
        &self.http2_limits
    }

    pub async fn setup(
        &mut self,
        ports: &[PortEntry],
        certs: &CertList,
        proxies: Vec<ProxyEntry>,
        sessions: &Arc<SessionService>,
        registries: &ProxyRegistries,
    ) -> Result<(), Error> {
        let https_ports = ports
            .iter()
            .filter(|entry| entry.port.listen.is_http() && entry.port.listen.is_tls())
            .filter(|entry| {
                proxies
                    .iter()
                    .any(|proxy| proxy.proxy.ports.contains(&entry.id))
            })
            .collect::<Vec<_>>();
        let https_port = if self.listen.is_ipv4() {
            https_ports.iter().find(|entry| {
                entry
                    .port
                    .listen
                    .ip_addr()
                    .map(|ip| ip.is_ipv4())
                    .unwrap_or_default()
            })
        } else {
            https_ports.iter().find(|entry| {
                entry
                    .port
                    .listen
                    .ip_addr()
                    .map(|ip| ip.is_ipv6())
                    .unwrap_or_default()
            })
        }
        .or(https_ports.first())
        .and_then(|entry| entry.port.listen.port().ok());

        let quic_ports = ports
            .iter()
            .filter(|entry| entry.port.listen.is_http() && entry.port.listen.is_udp())
            .filter(|entry| {
                proxies
                    .iter()
                    .any(|proxy| proxy.proxy.ports.contains(&entry.id))
            })
            .collect::<Vec<_>>();

        let quic_port = if self.listen.is_ipv4() {
            quic_ports.iter().find(|entry| {
                entry
                    .port
                    .listen
                    .ip_addr()
                    .map(|ip| ip.is_ipv4())
                    .unwrap_or_default()
            })
        } else {
            quic_ports.iter().find(|entry| {
                entry
                    .port
                    .listen
                    .ip_addr()
                    .map(|ip| ip.is_ipv6())
                    .unwrap_or_default()
            })
        }
        .or(quic_ports.first())
        .and_then(|entry| entry.port.listen.port().ok());

        let mut upstream = UpstreamClients::new(certs, registries.dns.clone())?;
        self.shared.store(Arc::new(SharedContext {
            router: Router::new(
                proxies,
                https_port,
                quic_port,
                &mut upstream,
                sessions,
                registries,
                self.stream_priority.as_ref(),
            ),
            header_rewriter: RequestRewriter::builder()
                .set_via(HeaderValue::from_static("r3v3rs3"))
                .build(),
            geoip: registries.geoip.clone(),
            quarantine: registries.quarantine.clone(),
            certs: server_cert_resolver(certs, vec![]),
        }));

        if let Some(tls) = &mut self.tls_termination {
            self.status.state.tls = Some(tls.setup(certs).await);
        }

        self.h3_server_config =
            h3_server_config(certs, self.tls_termination.as_ref(), &self.http3_limits);
        Ok(())
    }

    pub fn apply(&mut self, new: Self) {
        *self = Self {
            stop_notifier: self.stop_notifier.clone(),
            draining: self.draining.clone(),
            ..new
        };
    }

    pub fn event(&mut self, event: PortContextEvent) {
        match event {
            PortContextEvent::SocketStateUpdated(state) => {
                if self.status.state.socket != state {
                    self.status.started_at = if state == SocketState::Listening {
                        Some(SystemTime::now())
                    } else {
                        None
                    };
                }
                self.status.state.socket = state;
            }
        }
    }

    pub fn status(&self) -> &PortStatus {
        &self.status
    }

    pub fn reset(&mut self) {
        self.stop_notifier.notify_waiters();
    }

    /// Lets the running requests finish and closes every connection without one.
    pub fn drain(&self) {
        self.draining.cancel();
    }

    pub fn starter(&self) -> HttpStarter {
        HttpStarter {
            tls_acceptor: port_acceptor(self.tls_termination.as_ref()),
            proxy_protocol: self.proxy_protocol.clone(),
            http2: self.http2_limits,
            shared: Arc::clone(&self.shared),
            stop_notifier: self.stop_notifier.clone(),
            draining: self.draining.clone(),
            span: self.span.clone(),
        }
    }

    pub fn start_quic_proxy(&mut self, conn: quinn::Incoming) {
        let Some(server_config) = self.h3_server_config.clone() else {
            return;
        };
        let peer = conn.remote_address();
        let shared_cache = Cache::new(Arc::clone(&self.shared));
        // Created before the task, so it also gets a reset that comes before the task runs.
        let reset = Arc::clone(&self.stop_notifier).notified_owned();
        let draining = self.draining.clone();
        let task = async move {
            let served = async {
                let (conn, h3) = tokio::select! {
                    () = draining.cancelled() => return Ok(()),
                    accepted = accept_quic(conn, server_config) => accepted?,
                };
                serve_quic(conn, h3, shared_cache, draining).await
            };
            tokio::select! {
                // The drop of the connection closes it, and its requests end with it.
                () = reset => Ok(()),
                served = served => served,
            }
        };
        spawn_connection(self.span.clone(), Some(peer), task);
    }
}

type H3Connection = h3::server::Connection<h3_quinn::Connection, Bytes>;

async fn accept_quic(
    conn: quinn::Incoming,
    server_config: Arc<quinn::ServerConfig>,
) -> anyhow::Result<(quinn::Connection, H3Connection)> {
    let conn = conn.accept_with(server_config)?.await?;
    let h3 = H3Connection::new(h3_quinn::Connection::new(conn.clone())).await?;
    Ok((conn, h3))
}

/// Answers the requests of an HTTP/3 connection until the client or the port ends it. The
/// connection closes after the client got the answers of all requests.
async fn serve_quic(
    conn: quinn::Connection,
    mut h3: H3Connection,
    shared_cache: Cache<Arc<ArcSwap<SharedContext>>, Arc<SharedContext>>,
    draining: CancellationToken,
) -> anyhow::Result<()> {
    let ctx = QuickContext {
        local: conn.local_ip(),
        remote: conn.remote_address(),
        client_cert: quic_client_cert(&conn),
        draining: draining.clone(),
    };
    // Every request holds a clone while it runs.
    let running = Arc::new(());
    while let Some(resolver) = tokio::select! {
        // The client first, so a request that already arrived gets its answer.
        biased;
        accepted = h3.accept() => accepted?,
        () = draining.cancelled() => None,
    } {
        let (running, ctx, conn) = (Arc::clone(&running), ctx.clone(), conn.clone());
        let shared_cache = shared_cache.clone();
        tokio::spawn(
            async move {
                let _running = running;
                tokio::select! {
                    answered = answer_quic(resolver, shared_cache, ctx) => {
                        if let Err(err) = answered {
                            error!("{err}");
                        }
                    },
                    // No client takes the answer, so the request to the upstream server ends too.
                    reason = conn.closed() => debug!(%reason, "the connection of the request closed"),
                }
            }
            .in_current_span(),
        );
    }
    // The GOAWAY frame names the request after the last accepted one (RFC 9114 section 5.2).
    h3.shutdown(1).await?;
    reject_requests(&mut h3, drain::answers_sent(&running, &conn)).await
}

/// Rejects every further request of the connection until `finished` ends, so the client can send
/// it again on another connection (RFC 9114 section 5.2).
async fn reject_requests(
    h3: &mut H3Connection,
    finished: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    tokio::pin!(finished);
    loop {
        let accepted = tokio::select! {
            () = &mut finished => return Ok(()),
            accepted = h3.accept() => accepted?,
        };
        let Some(mut rejected) = accepted else {
            finished.await;
            return Ok(());
        };
        rejected
            .frame_stream
            .reset(h3::error::Code::H3_REQUEST_REJECTED.value());
    }
}

/// Reads the headers of a request, which h3 0.0.8 does not do in `accept`, and answers it.
async fn answer_quic(
    resolver: h3::server::RequestResolver<h3_quinn::Connection, Bytes>,
    shared_cache: Cache<Arc<ArcSwap<SharedContext>>, Arc<SharedContext>>,
    ctx: QuickContext,
) -> anyhow::Result<()> {
    let (req, stream) = resolver.resolve_request().await?;
    start_quic(req, stream, shared_cache, ctx).await
}

/// The unidirectional streams that a client must be able to create: the control stream and the two
/// QPACK streams (RFC 9114 section 6.2). HTTP/3 does not start with fewer.
const H3_MIN_UNI_STREAMS: u32 = 3;

/// The QUIC transport of an HTTP/3 connection with the stream limits.
fn h3_transport(limits: &Http3Limits) -> quinn::TransportConfig {
    let uni_streams = limits.max_concurrent_uni_streams.max(H3_MIN_UNI_STREAMS);
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(limits.max_concurrent_bidi_streams.into());
    transport.max_concurrent_uni_streams(uni_streams.into());
    transport
}

/// Builds the HTTP/3 server config with the client authentication and the stream limits of the
/// port. Every connection is accepted with this config, so the config of the endpoint does not
/// apply. `None` means that the client authentication config is invalid, so the port refuses QUIC
/// connections.
///
/// The config takes no 0-RTT data, whatever the `early_data` setting of the port says. The HTTP/3
/// stack does not report which requests arrived early, so an unsafe or replayed one could not be
/// refused (RFC 8470 section 5.2).
fn h3_server_config(
    certs: &CertList,
    tls: Option<&TlsTermination>,
    limits: &Http3Limits,
) -> Option<Arc<quinn::ServerConfig>> {
    let verifier = match tls {
        Some(tls) => tls.client_verifier(certs).ok()?,
        None => WebPkiClientVerifier::no_client_auth(),
    };
    let mut tls_config = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(server_cert_resolver(certs, vec![]));
    tls_config.alpn_protocols = vec!["h3".into()];

    let crypto = QuicServerConfig::try_from(tls_config).ok()?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(h3_transport(limits)));
    Some(Arc::new(config))
}

/// Reads the verified client certificate of a QUIC connection.
fn quic_client_cert(conn: &quinn::Connection) -> Option<Arc<ClientCertInfo>> {
    let chain = conn
        .peer_identity()?
        .downcast::<Vec<CertificateDer<'static>>>()
        .ok()?;
    ClientCertInfo::from_chain(Some(chain.as_slice())).map(Arc::new)
}

/// Serves the connection until its last answer. Returns the task that copies the bytes to the
/// client, or `None` when the port stopped before the client sent a byte.
async fn start(
    client: Client,
    tls: Option<PortTls>,
    http2: Http2Limits,
    mut shared_cache: Cache<Arc<ArcSwap<SharedContext>>, Arc<SharedContext>>,
    stop_notifier: Arc<Notify>,
    draining: CancellationToken,
    span: Span,
) -> anyhow::Result<Option<JoinHandle<()>>> {
    let Client {
        mut stream,
        remote,
        peer,
    } = client;
    let local = stream.get_ref().local_addr()?;
    let (mut client_stream, server_stream) = tokio::io::duplex(MAX_BUFFER_SIZE);

    let first_byte = drain::first_byte(&mut stream, &draining).await;
    let Some(first_byte) = first_byte.context("read initial byte")? else {
        return Ok(None);
    };
    client_stream.write_u8(first_byte).await?;

    let pipe = spawn_pipe(stream, client_stream, stop_notifier, span.clone());

    if tls.is_some() && local.port() != 80 && first_byte != 0x16 {
        let shared = shared_cache.load().clone();
        let service = service_fn(move |req| {
            let shared = shared.clone();
            // Answers a plain HTTP request on a TLS port with a redirect to the secure address.
            async move { redirect(req, &shared.router, local).await }
        });
        let last_request = drain::last_request(None, draining);
        serve_http(server_stream, service, false, http2, last_request).await;
        return Ok(Some(pipe));
    }

    let forwarded_proto = if tls.is_some() { "https" } else { "http" };
    let Some((stream, tls_info)) = handshake(tls, Box::new(server_stream), remote)
        .await
        .context("tls handshake")?
    else {
        return Ok(Some(pipe));
    };
    let TlsInfo {
        http2: server_http2,
        sni,
        client_cert,
        early_data,
    } = tls_info;

    // A connection that carried early data closes after its first response, so only the requests
    // in the early data count as early and every later request comes after a full handshake.
    let answered = early_data.then(|| Arc::new(Notify::new()));
    let answered_cloned = answered.clone();
    let last_request = drain::last_request(answered, draining.clone());
    let service = hyper::service::service_fn(move |mut req: Request<Incoming>| {
        let mut shared_cache = shared_cache.clone();
        let span = span.clone();
        let enter = span.clone();
        let _enter = enter.enter();

        let shared = shared_cache.load().clone();
        let sni = sni.clone();
        let client_cert = client_cert.clone();
        let answered = answered_cloned.clone();
        let draining = draining.clone();

        async move {
            let request_id = trace::resolve_request_id(req.headers());
            let valid_host = target::normalize_host(&mut req).is_ok();
            ignore_http10_upgrade(&mut req);
            let info = RequestInfo {
                valid_host,
                remote,
                peer,
                local: local.to_string(),
                sni: sni.as_deref(),
                proto: forwarded_proto,
                client_cert: client_cert.as_deref(),
                early_data,
                log_id: logged_request_id(&request_id),
                request_id,
            };
            let fronting = is_domain_fronting(&req, &info, &shared.certs);
            let is_get = req.method() == Method::GET;
            let response = proxied_response(&shared, req, &info, fronting).await;
            answered.inspect(|answered| answered.notify_one());
            response.map(|res| drain::end_event_stream(is_get, res, &draining))
        }
        .instrument(span)
    });

    serve_http(stream, service, server_http2, http2, last_request).await;

    Ok(Some(pipe))
}

/// A server ignores `Upgrade` in an HTTP/1.0 request (RFC 9110 section 7.8).
fn ignore_http10_upgrade<B>(req: &mut Request<B>) {
    if req.version() < Version::HTTP_11 {
        req.headers_mut().remove(hyper::header::UPGRADE);
    }
}

/// Serves the connection with the HTTP service. `http2_only` skips the protocol detection, because
/// the TLS handshake already selected HTTP/2 through ALPN. When `last_request` ends, the requests
/// already received finish and the connection closes instead of waiting for more.
async fn serve_http<I, S, B>(
    stream: I,
    service: S,
    http2_only: bool,
    limits: Http2Limits,
    last_request: impl Future<Output = ()>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: hyper::service::Service<Request<Incoming>, Response = Response<B>> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let stream = TokioIo::new(stream);
    let builder = http_server_builder(&limits);
    let builder = if http2_only {
        builder.http2_only()
    } else {
        builder
    };
    let http = builder.serve_connection_with_upgrades(stream, service);
    tokio::pin!(http);
    tokio::select! {
        // The connection first, so a request that already arrived counts as running.
        biased;
        result = http.as_mut() => return log_http_close(result),
        () = last_request => http.as_mut().graceful_shutdown(),
    }
    log_http_close(http.await);
}

fn log_http_close<E: std::fmt::Display>(result: Result<(), E>) {
    if let Err(err) = result {
        debug!(%err, "client HTTP connection closed");
    }
}

/// Copies the bytes of the client connection into the duplex stream of the proxy until one side
/// closes or the port stops.
fn spawn_pipe(
    mut stream: BufStream<TcpStream>,
    mut client_stream: tokio::io::DuplexStream,
    stop_notifier: Arc<Notify>,
    span: Span,
) -> JoinHandle<()> {
    tokio::spawn(
        async move {
            tokio::select! {
                result = tokio::io::copy_bidirectional(&mut stream, &mut client_stream) => {
                    if let Err(err) = result {
                        if super::is_client_io_error(&err) {
                            debug!(%err, "client pipe closed");
                        } else {
                            error!(%err, "pipe error");
                        }
                    }
                },
                _ = stop_notifier.notified() => {
                    debug!("stop");
                },
            }
        }
        .instrument(span),
    )
}

/// Routes one request and rewrites its response. A domain fronting request gets no route. A
/// request whose small body fails goes through its route, which answers with the failure instead
/// of sending the request.
async fn proxied_response(
    shared: &SharedContext,
    req: Request<Incoming>,
    info: &RequestInfo<'_>,
    fronting: bool,
) -> Result<Response<BoxBody<Bytes, anyhow::Error>>, anyhow::Error> {
    let start = std::time::Instant::now();
    let is_head = req.method() == Method::HEAD;
    let method = req.method().to_string();
    let uri = req.uri().to_string();
    let host = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let proto = info.proto.to_string();
    let request_headers = extract_headers(req.headers());
    let is_websocket = req
        .headers()
        .get(hyper::header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let content_type = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let (req, request_body, body_failure) =
        buffer_request_body(shared, req, info, is_websocket).await;

    let routed = if fronting {
        unrouted(ProxyError::DomainFrontingDetected, info)
    } else {
        route_request(shared, req, info).await
    };
    let (req, response_rewriter, resource_id, route_path, client_ip) =
        fail_body(routed, body_failure);
    let proxy_id = resource_id.map(|id| id.to_string());
    crate::stats::count_http_request(proxy_id.as_deref(), route_path.as_deref());
    if shared.quarantine.is_quarantined(&client_ip) {
        return Err(anyhow::anyhow!("Quarantined IP connection dropped"));
    }
    let own_response = answered_by_r3v3rs3(&req);
    let res = upstream_response(req).await;
    let mapped = response_rewriter
        .request_id(info.request_id.clone())
        .build()
        .map_response(res)
        .map(|res| without_head_content(is_head, res));
    let duration = start.elapsed();
    crate::stats::record_request_duration(duration, proxy_id.as_deref(), route_path.as_deref());

    let country = shared.geoip.lookup_country(client_ip);
    check_and_record_quarantine(&shared.quarantine, client_ip, &uri, own_response, &mapped);
    let line = record_access_log(
        AccessLogMeta {
            resource_id,
            client_ip,
            country,
            method,
            host,
            uri,
            proto,
            request_headers,
            request_body,
            content_type,
            is_websocket,
            log_id: info.log_id.clone(),
        },
        duration,
        &mapped,
    );

    mapped.map(|res| res.map(|body| BoxBody::new(counted_body(body, line))))
}

/// Removes the content from the answer to a `HEAD` request (RFC 9110 section 9.3.2). A page that
/// r3v3rs3 wrote keeps its length in `Content-Length`. An empty body tells nothing about the length
/// of the `GET` response, so it adds no header.
fn without_head_content(
    is_head: bool,
    mut res: Response<BoxBody<Bytes, anyhow::Error>>,
) -> Response<BoxBody<Bytes, anyhow::Error>> {
    if !is_head {
        return res;
    }
    let length = res.body().size_hint().exact().filter(|length| *length > 0);
    if let Some(length) = length {
        res.headers_mut()
            .entry(CONTENT_LENGTH)
            .or_insert(HeaderValue::from(length));
    }
    res.map(|_| BoxBody::new(Full::new(Bytes::new()).map_err(Into::into)))
}

/// The headers as the traffic log shows them. Headers such as `Referer` and `Location` hold a URI,
/// so the secret fields of a URI are hidden in every value.
fn extract_headers(headers: &hyper::HeaderMap) -> Vec<r3v3rs3_api::traffic::HeaderEntry> {
    headers
        .iter()
        .map(|(k, v)| {
            let value = if redact::is_sensitive_header(k.as_str()) {
                redact::REDACTED.to_string()
            } else {
                redact::redact_uri(v.to_str().unwrap_or_default())
            };
            r3v3rs3_api::traffic::HeaderEntry {
                name: k.to_string(),
                value,
            }
        })
        .collect()
}

#[derive(thiserror::Error, Debug)]
#[error("{0}")]
struct BodyStreamError(String);

/// The answer to a request that r3v3rs3 ends before it picks a route.
fn unrouted<R>(
    err: ProxyError,
    info: &RequestInfo<'_>,
) -> (
    ProxiedRequest<R>,
    ResponseRewriterBuilder,
    Option<ShortId>,
    Option<String>,
    std::net::IpAddr,
) {
    (
        ProxiedRequest::Err(err),
        ResponseRewriter::builder(),
        None,
        None,
        info.remote.ip(),
    )
}

/// Replaces a request that its route would send to the upstream server with the failure of its
/// small body. A refusal of the route answers first, as it does for a body that streams.
fn fail_body<R>(
    routed: (
        ProxiedRequest<R>,
        ResponseRewriterBuilder,
        Option<ShortId>,
        Option<String>,
        std::net::IpAddr,
    ),
    failure: Option<ProxyError>,
) -> (
    ProxiedRequest<R>,
    ResponseRewriterBuilder,
    Option<ShortId>,
    Option<String>,
    std::net::IpAddr,
) {
    match (routed, failure) {
        ((ProxiedRequest::Ok(_), rewriter, resource_id, route_path, client_ip), Some(err)) => (
            ProxiedRequest::Err(err),
            rewriter,
            resource_id,
            route_path,
            client_ip,
        ),
        (routed, _) => routed,
    }
}

/// Reads a body of up to 16 KiB whole, so the traffic log can show it, and returns the request,
/// the preview of its body and the failure of its body. The read fails with
/// [`ProxyError::RequestTimeout`] when no part of the body arrives for the request timeout of
/// the route, and with [`ProxyError::InvalidRequestBody`] when the body fails; the request then
/// keeps its head with an empty body, so its route can answer. A larger body and a WebSocket
/// request stream to the upstream server.
async fn buffer_request_body(
    shared: &SharedContext,
    mut req: Request<Incoming>,
    info: &RequestInfo<'_>,
    is_websocket: bool,
) -> (
    Request<BoxBody<Bytes, BodyStreamError>>,
    Option<String>,
    Option<ProxyError>,
) {
    if is_websocket || !is_small_body(req.headers()) {
        let (parts, incoming) = req.into_parts();
        let tracked = ByteCountBody::rx(incoming).map_err(|e| BodyStreamError(e.to_string()));
        return (
            Request::from_parts(parts, BoxBody::new(tracked)),
            None,
            None,
        );
    }
    normalize_request_path(&mut req);
    let limit = body_read_limit(shared, &req, info);
    let (parts, incoming) = req.into_parts();
    let failure = match body_progress::read_whole(ByteCountBody::rx(incoming), limit).await {
        Ok(Ok(bytes)) => {
            let content_type = parts.headers.get(CONTENT_TYPE);
            let preview = redact::body_preview(content_type.and_then(|v| v.to_str().ok()), &bytes);
            return (Request::from_parts(parts, full_body(bytes)), preview, None);
        }
        // The body is malformed or ended early, so the request must not reach the upstream
        // server without it.
        Ok(Err(_)) => ProxyError::InvalidRequestBody,
        Err(err) => err,
    };
    (
        Request::from_parts(parts, full_body(Bytes::new())),
        None,
        Some(failure),
    )
}

/// True when the request announces a body of 1 byte to 16 KiB.
fn is_small_body(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > 0 && len <= 16384)
}

/// The request timeout of the route that the request goes to, or the default request timeout
/// when no route matches.
fn body_read_limit<B>(
    shared: &SharedContext,
    req: &Request<B>,
    info: &RequestInfo<'_>,
) -> std::time::Duration {
    let host = request_host(req, header_host(req).map(str::to_string), info.sni);
    shared
        .router
        .get_route(req, host.as_deref())
        .and_then(|(_, route)| route.upstream.as_ref())
        .map_or(r3v3rs3_api::upstream::DEFAULT_REQUEST_TIMEOUT, |upstream| {
            upstream.request_timeout
        })
}

fn full_body(bytes: Bytes) -> BoxBody<Bytes, BodyStreamError> {
    BoxBody::new(
        Full::new(bytes).map_err(|e: std::convert::Infallible| -> BodyStreamError { match e {} }),
    )
}

struct AccessLogMeta {
    resource_id: Option<ShortId>,
    client_ip: std::net::IpAddr,
    country: Option<String>,
    method: String,
    host: String,
    uri: String,
    proto: String,
    request_headers: Vec<r3v3rs3_api::traffic::HeaderEntry>,
    request_body: Option<String>,
    content_type: Option<String>,
    is_websocket: bool,
    log_id: String,
}

/// The access log line of one request, written when its response body ends, because the bytes
/// of a chunked response are known only then.
struct CompletedLine {
    resource_id: Option<ShortId>,
    client_ip: std::net::IpAddr,
    method: String,
    host: String,
    uri: String,
    status: u16,
    latency_ms: f64,
    log_id: String,
}

impl CompletedLine {
    fn emit(&self, bytes_sent: u64, error: Option<&str>) {
        let Some(err) = error else {
            info!(
                target: "r3v3rs3::access_log",
                resource_id = ?self.resource_id,
                request_id = %self.log_id,
                client = %self.client_ip,
                method = %self.method,
                host = %self.host,
                uri = %self.uri,
                status = self.status,
                latency_ms = self.latency_ms,
                bytes_sent,
                "request completed"
            );
            return;
        };
        info!(
            target: "r3v3rs3::access_log",
            resource_id = ?self.resource_id,
            request_id = %self.log_id,
            client = %self.client_ip,
            method = %self.method,
            host = %self.host,
            uri = %self.uri,
            status = self.status,
            latency_ms = self.latency_ms,
            bytes_sent,
            error = %err,
            "request completed with error"
        );
    }
}

/// Counts the bytes of a response body for the stats and writes the access log line of the
/// request with them when the body ends.
fn counted_body<B>(body: B, line: Option<CompletedLine>) -> ByteCountBody<B> {
    let body = ByteCountBody::tx(body);
    match line {
        Some(line) => body.on_end(move |sent| line.emit(sent, None)),
        None => body,
    }
}

/// Records the request in the access log and returns its log line, which the caller writes when
/// the response body ends. A failed request has no body, so its line is written at once.
fn record_access_log<B>(
    meta: AccessLogMeta,
    duration: std::time::Duration,
    mapped: &Result<Response<B>, anyhow::Error>,
) -> Option<CompletedLine> {
    let meta = AccessLogMeta {
        uri: redact::redact_uri(&meta.uri),
        ..meta
    };
    let (status, error, response_headers) = match mapped {
        Ok(res) => (res.status().as_u16(), None, extract_headers(res.headers())),
        Err(err) => (502, Some(err.to_string()), Vec::new()),
    };
    crate::stats::record_http_response(status);
    let latency_ms = duration.as_secs_f64() * 1000.0;
    let line = CompletedLine {
        resource_id: meta.resource_id,
        client_ip: meta.client_ip,
        method: meta.method.clone(),
        host: meta.host.clone(),
        uri: meta.uri.clone(),
        status,
        latency_ms,
        log_id: meta.log_id,
    };
    let line = match error.as_deref() {
        Some(err) => {
            line.emit(0, Some(err));
            None
        }
        None => Some(line),
    };

    crate::proxy::access_log::record(r3v3rs3_api::traffic::AccessLogEntry {
        id: 0,
        timestamp: time::OffsetDateTime::now_utc(),
        resource_id: meta.resource_id,
        client_ip: meta.client_ip.to_string(),
        country: meta.country,
        method: meta.method,
        host: meta.host,
        uri: meta.uri,
        status,
        latency_ms,
        proto: meta.proto,
        error,
        request_headers: meta.request_headers,
        response_headers,
        request_body: meta.request_body,
        response_body: None,
        content_type: meta.content_type,
        is_websocket: Some(meta.is_websocket),
    });
    line
}

/// Whether r3v3rs3 answers the request itself, without an upstream server: no route, a refused
/// request or a response of a route policy.
fn answered_by_r3v3rs3<R>(req: &ProxiedRequest<R>) -> bool {
    !matches!(req, ProxiedRequest::Ok(_))
}

/// Records a quarantine violation for a scanner path, or for a blocked status code of a response
/// that r3v3rs3 created itself. The status of an upstream response never counts, because a 403
/// or 404 of the application is no sign of a hostile client.
fn check_and_record_quarantine<B>(
    quarantine: &crate::security::AutoQuarantineTracker,
    client_ip: std::net::IpAddr,
    uri: &str,
    own_response: bool,
    mapped: &Result<Response<B>, anyhow::Error>,
) {
    if client_ip.is_loopback() {
        return;
    }
    let config = quarantine.get_config();
    if !config.enabled {
        return;
    }

    if let Some(pattern) = quarantine.check_scanner_uri(uri) {
        let reason = format!("Scanner pattern probe: {pattern}");
        let _ = quarantine.record_violation(client_ip, reason, 1);
        return;
    }

    if !own_response {
        return;
    }

    let status_code = match mapped {
        Ok(res) => res.status().as_u16(),
        Err(_) => 500,
    };

    if quarantine.is_violating_status(status_code) {
        let reason = format!("Repeated HTTP {status_code} error");
        let _ = quarantine.record_violation(client_ip, reason, 1);
    }
}

/// The details of the TLS connection of a client.
#[derive(Default)]
struct TlsInfo {
    http2: bool,
    sni: Option<String>,
    client_cert: Option<Arc<ClientCertInfo>>,
    early_data: bool,
}

/// Runs the TLS handshake when the port terminates TLS. `None` when the connection served a
/// TLS-ALPN-01 challenge.
async fn handshake(
    tls: Option<PortTls>,
    stream: Box<dyn IoStream>,
    remote: SocketAddr,
) -> anyhow::Result<Option<(Box<dyn IoStream>, TlsInfo)>> {
    let Some(tls) = tls else {
        return Ok(Some((stream, TlsInfo::default())));
    };
    debug!(%remote, "server: tls handshake");
    let start = std::time::Instant::now();
    let mut accepted = match tls.accept(stream).await {
        Ok(Handshake::Established(accepted)) => {
            crate::stats::record_tls_handshake(start.elapsed());
            accepted
        }
        Ok(Handshake::ChallengeServed) => return Ok(None),
        Err(err) => {
            crate::stats::count_tls_handshake_error();
            return Err(err.into());
        }
    };
    let early = read_early_data(accepted.get_mut().1)?;
    let conn = &accepted.get_ref().1;
    let info = TlsInfo {
        http2: conn.alpn_protocol() == Some(b"h2"),
        sni: conn.server_name().map(str::to_string),
        client_cert: ClientCertInfo::from_chain(conn.peer_certificates()).map(Arc::new),
        early_data: !early.is_empty(),
    };
    if early.is_empty() {
        return Ok(Some((accepted, info)));
    }
    // rustls hands the 0-RTT bytes out only through `early_data()`, never through the normal
    // reader, so they go in front of the stream for the HTTP parser.
    let stream = crate::kv::http::PrefixedIo::new(Bytes::from(early), accepted);
    Ok(Some((Box::new(stream), info)))
}

/// Takes the 0-RTT bytes that the client sent during the handshake. An accepted early data
/// extension without bytes gives an empty buffer, because no request arrived in early data.
fn read_early_data(conn: &mut tokio_rustls::rustls::ServerConnection) -> std::io::Result<Vec<u8>> {
    let mut early = Vec::new();
    if let Some(mut reader) = conn.early_data() {
        std::io::Read::read_to_end(&mut reader, &mut early)?;
    }
    Ok(early)
}

/// A request for the upstream server with the upstream connections of the route, and its
/// cache state when the proxy has a cache.
struct UpstreamCall<R> {
    req: R,
    upstream: Upstream,
    span: Span,
    cache_request: Option<CacheRequest>,
    guard: Option<concurrency_limit::ConcurrencyGuard>,
    stream_permit: Option<r3v3rs3_api::priority::StreamPermit>,
}

enum ProxiedRequest<R> {
    /// Boxed, because the call is much larger than the other variants.
    Ok(Box<UpstreamCall<R>>),
    /// A response that r3v3rs3 sends without contacting the upstream server.
    Respond(Response<Full<Bytes>>),
    Err(ProxyError),
}

#[derive(Debug)]
struct SharedContext {
    pub router: Router,
    pub header_rewriter: RequestRewriter,
    pub geoip: Arc<crate::proxy::geoip::GeoIpResolver>,
    pub quarantine: Arc<crate::security::AutoQuarantineTracker>,
    /// Selects the same certificate as the TLS handshake of the port.
    pub certs: Arc<CertResolver>,
}

pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<S> IoStream for S where S: AsyncRead + AsyncWrite + Unpin + Send {}

#[derive(Debug, Clone)]
pub struct Connection {
    pub name: ServerName<'static>,
    pub port: u16,
    pub tls: bool,
}

async fn redirect(
    mut req: hyper::Request<Incoming>,
    router: &Router,
    local: SocketAddr,
) -> Result<Response<String>, hyper::http::Error> {
    let valid_host = target::normalize_host(&mut req).is_ok();
    if valid_host && let Ok(uri) = get_secure_uri(&req, router, local) {
        Response::builder()
            .header("Location", uri.to_string())
            .status(StatusCode::PERMANENT_REDIRECT)
            .body(String::new())
    } else {
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(String::from("TLS required\r\n"))
    }
}

fn is_valid_secure_redirect_host(host_clean: &str, router: &Router, local: SocketAddr) -> bool {
    if host_clean.is_empty() {
        return false;
    }
    if is_local_or_ip(host_clean) || host_clean == local.ip().to_string() {
        return true;
    }
    router.has_matching_vhost(host_clean)
}

fn is_local_or_ip(host: &str) -> bool {
    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host.parse::<std::net::IpAddr>().is_ok()
}

fn get_secure_uri<B>(
    req: &hyper::Request<B>,
    router: &Router,
    local: SocketAddr,
) -> anyhow::Result<Uri> {
    let mut parts = req.uri().clone().into_parts();
    let host_str = req
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()))
        .unwrap_or_default();
    // A client reads the part after `@` as the host, so the checked name would not be the
    // target of the redirect.
    if host_str.contains('@') {
        anyhow::bail!("userinfo in the host of the request");
    }
    let host_only = split_host_port(host_str).unwrap_or_default();
    let host_clean = host_name(host_str);
    if !is_valid_secure_redirect_host(host_clean, router, local) {
        anyhow::bail!("unrecognized host for secure redirect");
    }
    // Another virtual host of a proxy with a main domain goes to the main domain in one redirect.
    let authority = match router.canonical_domain_of(host_clean) {
        Some(canonical) => format!("{canonical}{}", &host_str[host_only.len()..]),
        None => host_str.to_string(),
    };
    parts.authority = Some(authority.parse()?);
    parts.scheme = Some(Scheme::HTTPS);
    parts.path_and_query = Some(target::location_path(req.uri()));
    Ok(Uri::from_parts(parts)?)
}

#[derive(Clone)]
struct QuickContext {
    local: Option<std::net::IpAddr>,
    remote: SocketAddr,
    client_cert: Option<Arc<ClientCertInfo>>,
    draining: CancellationToken,
}

/// Connection details that the TCP and QUIC paths pass to [`route_request`].
struct RequestInfo<'a> {
    /// The result of [`target::normalize_host`].
    valid_host: bool,
    /// The client address from the PROXY protocol header, or the peer address.
    remote: SocketAddr,
    /// The address of the connected peer.
    peer: SocketAddr,
    local: String,
    sni: Option<&'a str>,
    proto: &'static str,
    /// The verified client certificate of the TLS connection.
    client_cert: Option<&'a ClientCertInfo>,
    early_data: bool,
    /// The id that the upstream server and the error page get.
    request_id: String,
    /// The same id as the log lines of the request show it.
    log_id: String,
}

fn split_host_port(host: &str) -> Option<&str> {
    if host.is_empty() {
        return None;
    }
    if host.starts_with('[') {
        let closing = host.find(']')?;
        Some(&host[..=closing])
    } else {
        host.split(':').next()
    }
}

/// The host of an authority without its port and without the brackets of an IPv6 address
/// (RFC 3986 section 3.2.2). Any other name in brackets keeps them, so it is no valid host. An
/// authority with an open bracket gives an empty name.
fn host_name(host: &str) -> &str {
    let host = split_host_port(host).unwrap_or_default();
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .filter(|host| host.parse::<std::net::Ipv6Addr>().is_ok())
        .unwrap_or(host)
}

fn header_host<B>(req: &Request<B>) -> Option<&str> {
    req.headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(split_host_port)
}

/// The answer to a request that must not reach a route: `400` for an invalid `Host` header
/// (RFC 9112 section 3.2), or the refusal of its early data.
fn refuse_early<B>(req: &mut Request<B>, info: &RequestInfo<'_>) -> Option<Response<Full<Bytes>>> {
    if !info.valid_host {
        let mut response = Response::new(Full::new(Bytes::from("Bad Request\n")));
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return Some(response);
    }
    validate_early_data(req, info)
}

/// True when a request asks for another host than the TLS handshake. A browser may reuse an HTTP/2
/// connection for every host of its certificate (RFC 9113 section 9.1.1), so only a host outside
/// the certificate counts there. An invalid host gets its own answer.
fn is_domain_fronting<B>(req: &Request<B>, info: &RequestInfo<'_>, certs: &CertResolver) -> bool {
    let (Some(sni), Some(host)) = (info.sni, header_host(req)) else {
        return false;
    };
    let may_reuse = || req.version() == Version::HTTP_2 && certs.covers(sni, host);
    info.valid_host && !sni.eq_ignore_ascii_case(host) && !may_reuse()
}

fn validate_early_data<B>(
    req: &mut Request<B>,
    info: &RequestInfo<'_>,
) -> Option<Response<Full<Bytes>>> {
    // RFC 8470 section 5.1: an intermediary must not remove an Early-Data header that is present;
    // a forged one only makes the upstream more careful.
    if !info.early_data {
        return None;
    }

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("");
    if !r3v3rs3_api::early_data::GLOBAL_ANTI_REPLAY.check_and_record(
        info.remote.ip(),
        req.method().as_str(),
        path_and_query,
    ) {
        return Some(too_early_response("425 Too Early (Possible Replay)\n"));
    }

    if !r3v3rs3_api::early_data::is_safe_http_method(req.method().as_str()) {
        return Some(too_early_response(
            "425 Too Early (Unsafe Method in Early Data)\n",
        ));
    }

    if let (Ok(hname), Ok(hval)) = (
        HeaderName::from_bytes(r3v3rs3_api::early_data::EARLY_DATA_HEADER.as_bytes()),
        HeaderValue::from_str(r3v3rs3_api::early_data::EARLY_DATA_VALUE),
    ) {
        req.headers_mut().insert(hname, hval);
    }

    None
}

fn too_early_response(body: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::TOO_EARLY)
        .header(hyper::header::RETRY_AFTER, "0")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_default()
}

fn no_route_fallback<B>(
    shared: &SharedContext,
    info: &RequestInfo<'_>,
    request_host: Option<String>,
    response_rewriter: ResponseRewriterBuilder,
) -> (
    ProxiedRequest<Request<B>>,
    ResponseRewriterBuilder,
    Option<ShortId>,
    Option<String>,
    std::net::IpAddr,
) {
    let error_pages = shared.router.find_error_pages(request_host.as_deref());
    let hide_branding = shared.router.is_branding_hidden(request_host.as_deref());
    let client_cert = info.client_cert.cloned().unwrap_or_default();
    let fallback_vars = header_rules::HeaderVariables {
        client_ip: info.remote.ip(),
        host: request_host.unwrap_or_default(),
        scheme: request_scheme(info.proto),
        request_id: info.request_id.clone(),
        route: String::new(),
        client_cert_subject: client_cert.subject,
        client_cert_fingerprint: client_cert.fingerprint,
    };
    (
        ProxiedRequest::Err(ProxyError::NoRouteFound),
        response_rewriter
            .error_pages(error_pages)
            .hide_branding(hide_branding)
            .variables(fallback_vars),
        None,
        None,
        info.remote.ip(),
    )
}

fn normalize_request_path<B>(req: &mut Request<B>) {
    if target::is_whole_server(req) {
        return;
    }
    let uri = req.uri();
    let path = uri.path();
    let normalized = filter::normalize_path(path);
    if normalized == path {
        return;
    }
    let new_path_and_query = match uri.query() {
        Some(query) => format!("{normalized}?{query}"),
        None => normalized,
    };
    if let Ok(pq) = new_path_and_query.parse::<PathAndQuery>() {
        let mut parts = req.uri().clone().into_parts();
        parts.path_and_query = Some(pq);
        if let Ok(new_uri) = Uri::from_parts(parts) {
            *req.uri_mut() = new_uri;
        }
    }
}

fn is_authorized_request_headers(headers: &hyper::HeaderMap, has_auth: bool) -> bool {
    headers.contains_key(AUTHORIZATION) || headers.contains_key(COOKIE) || has_auth
}

fn is_request_authorized<B>(req: &Request<B>, route: &FilteredRoute) -> bool {
    is_authorized_request_headers(req.headers(), route.auth.is_some())
}

/// Matches the request to a route, applies the route policies and prepares
/// the request for the upstream server.
async fn route_request<B>(
    shared: &SharedContext,
    mut req: Request<B>,
    info: &RequestInfo<'_>,
) -> (
    ProxiedRequest<Request<B>>,
    ResponseRewriterBuilder,
    Option<ShortId>,
    Option<String>,
    std::net::IpAddr,
)
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    normalize_request_path(&mut req);
    cookie::join_cookie_headers(req.headers_mut());
    if let Some(early_resp) = refuse_early(&mut req, info) {
        return (
            ProxiedRequest::Respond(early_resp),
            ResponseRewriter::builder(),
            None,
            None,
            info.remote.ip(),
        );
    }

    let preferences = PagePreferences::from_headers(req.headers());
    let response_rewriter = ResponseRewriter::builder().preferences(preferences);
    let header_host = header_host(&req).map(str::to_string);
    let request_host = request_host(&req, header_host.clone(), info.sni);
    let Some((res, route)) = shared.router.get_route(&req, request_host.as_deref()) else {
        return no_route_fallback(shared, info, request_host, response_rewriter);
    };
    let secure = info.proto != "http";
    let response_rewriter = configure_response_rewriter(response_rewriter, route, &req, secure);

    let resource_id = route.resource_id;
    let route_path = route.route_path.clone();
    if let Some(key) = &route.metric_key {
        crate::stats::count_resource_request(key);
    }
    let client = route
        .client_ip
        .resolve(info.remote.ip(), req.headers(), &crate::cdn::table());
    let action = format!(
        "{} {}",
        req.method().as_str(),
        redact::redact_uri(&req.uri().to_string())
    );

    let upstream = match check_route_access(
        route,
        &req,
        &client,
        info,
        header_host.as_deref(),
        request_host.as_deref(),
    ) {
        Ok(upstream) => upstream,
        Err(EarlyExit::Err(err)) => {
            info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %err);
            return (
                ProxiedRequest::Err(err),
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
        Err(EarlyExit::Respond(response)) => {
            let mut response_rewriter = response_rewriter;
            if route.maintenance.enabled {
                info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, status = route.maintenance.status);
                // The maintenance page is a response of the site, so its header rules apply.
                response_rewriter = apply_header_rules(
                    route,
                    req.headers_mut(),
                    client.ip,
                    request_host,
                    info,
                    response_rewriter,
                );
            }
            return (
                ProxiedRequest::Respond(*response),
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
    };

    // Authentication removes the credentials, so the cache reads them before. The cache key uses
    // the request scheme, host and path, so the selected upstream server does not split the cache
    // and HTTP/HTTPS requests do not share cached responses.
    let authorized = is_request_authorized(&req, route);
    let cache_key = format!(
        "{} {} {}",
        info.proto,
        request_host.as_deref().unwrap_or_default(),
        req.uri().path_and_query().map_or("/", |path| path.as_str())
    );
    let auth_ctx = AuthContext {
        client: client.ip,
        peer: client.peer,
        host: request_host.as_deref(),
        port: client_port(&req).flatten(),
        proto: info.proto,
        base_path: &route.base_path,
        path_segments: &res.path_segments,
        preferences,
        vhosts: &route.filter.vhosts,
    };
    let mut req = match authenticate_request(route, req, &auth_ctx, info, &client, &action).await {
        Ok(req) => req,
        Err(proxied) => {
            return (
                *proxied,
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
    };
    if let Some(response) = check_post_auth_early_response(
        route,
        &mut req,
        request_host.as_deref(),
        info,
        &client,
        &action,
    ) {
        return (
            ProxiedRequest::Respond(response),
            response_rewriter,
            Some(resource_id),
            Some(route_path),
            client.ip,
        );
    }
    if upstream.servers.is_empty() {
        let err = ProxyError::NoUpstreamServers;
        info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %err);
        return (
            ProxiedRequest::Err(err),
            response_rewriter,
            Some(resource_id),
            Some(route_path),
            client.ip,
        );
    }

    let concurrency_guard = match acquire_concurrency(route, req.headers(), client.ip) {
        Ok(guard) => guard,
        Err(err) => {
            info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %err);
            return (
                ProxiedRequest::Err(err),
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
    };

    let prepared = PreparedRequest {
        route,
        res,
        info,
        client: &client,
        action,
        request_host,
        cache_key,
        authorized,
        concurrency_guard,
    };
    prepare_upstream_request(shared, req, upstream, prepared, response_rewriter)
}

enum EarlyExit {
    Respond(Box<Response<Full<Bytes>>>),
    Err(ProxyError),
}

fn is_bot_request(headers: &hyper::HeaderMap) -> bool {
    if let Some(user_agent) = headers.get(hyper::header::USER_AGENT)
        && let Ok(ua_str) = user_agent.to_str()
    {
        return bot::is_bot_or_ai_scraper(ua_str);
    }
    false
}

fn check_route_access<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    client: &client_ip::ClientAddr,
    info: &RequestInfo<'_>,
    header_host: Option<&str>,
    request_host: Option<&str>,
) -> Result<Upstream, EarlyExit> {
    if route.maintenance.enabled {
        return Err(maintenance_exit(&route.maintenance));
    }
    if route.bot_blocker && is_bot_request(req.headers()) {
        return Err(EarlyExit::Err(ProxyError::BotBlocked));
    }
    let upstream = check_policies(route, client.ip, info.client_cert).map_err(EarlyExit::Err)?;
    if let Some(redirect) = redirect_of(route, req, header_host, request_host, info.proto) {
        return Err(EarlyExit::Respond(Box::new(redirect)));
    }
    if body_limit::declared_too_large(req.headers(), upstream.max_body_size) {
        return Err(EarlyExit::Err(ProxyError::PayloadTooLarge));
    }
    Ok(upstream)
}

fn acquire_concurrency(
    route: &FilteredRoute,
    headers: &hyper::HeaderMap,
    client_ip: std::net::IpAddr,
) -> Result<Option<concurrency_limit::ConcurrencyGuard>, ProxyError> {
    match &route.concurrency_limiter {
        Some(limiter) => limiter.acquire(headers, client_ip).map(Some),
        None => Ok(None),
    }
}

/// The host of the request: the `Host` header, then the host of the URI, then the SNI name.
fn request_host<B>(
    req: &Request<B>,
    header_host: Option<String>,
    sni: Option<&str>,
) -> Option<String> {
    header_host
        .or_else(|| req.uri().host().map(str::to_string))
        .or_else(|| sni.map(str::to_string))
}

/// The redirect response of the request: the redirect to the main domain first, then the HTTPS
/// upgrade, then the redirect rules.
fn redirect_of<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    header_host: Option<&str>,
    request_host: Option<&str>,
    proto: &str,
) -> Option<Response<Full<Bytes>>> {
    canonical_redirect(route, req, request_host, proto)
        .or_else(|| upgrade_redirect(route, req, header_host, proto))
        .or_else(|| redirect::redirect_rule(&route.redirects, request_host, req))
}

/// Answers a request for another virtual host of the proxy with `301` to the same path and query
/// on the main domain. A plain HTTP request that the route upgrades goes straight to the HTTPS
/// port, so the client follows one redirect. Any other request keeps its scheme and the port that
/// the client used, which the same listener serves.
fn canonical_redirect<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    request_host: Option<&str>,
    proto: &str,
) -> Option<Response<Full<Bytes>>> {
    let canonical = route.canonical_domain.as_deref()?;
    // The router picked the route by `request_host`, and a proxy with a main domain has virtual
    // hosts, so the host is one of them.
    if request_host?.eq_ignore_ascii_case(canonical) {
        return None;
    }
    let path = req
        .uri()
        .path_and_query()
        .filter(|path| path.as_str().starts_with('/'))?;
    let origin = canonical_origin(route, req, canonical, proto)?;
    Response::builder()
        .status(301)
        .header(LOCATION, format!("{origin}{path}"))
        .body(Full::new(Bytes::new()))
        .ok()
}

/// The scheme and the authority of the redirect to the main domain, or `None` when the port that
/// the client sent is not a port number.
fn canonical_origin<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    canonical: &str,
    proto: &str,
) -> Option<String> {
    let upgrades = proto == "http" && route.upgrade_insecure;
    if let (true, Some(port)) = (upgrades, route.https_port) {
        return Some(origin("https", canonical, Some(port)));
    }
    Some(origin(request_scheme(proto), canonical, client_port(req)?))
}

/// The URI scheme of a request with the protocol name of [`RequestInfo`]. HTTP/3 serves `https`
/// addresses (RFC 9114 3.1).
fn request_scheme(proto: &str) -> &'static str {
    if proto == "http" { "http" } else { "https" }
}

/// The port that the client sent in `Host`, or in the URI authority of a request without `Host`:
/// `Some(None)` without a port or with an empty port (RFC 3986 3.2.3), `None` for a port that is
/// not a port number from 1 to 65535.
fn client_port<B>(req: &Request<B>) -> Option<Option<u16>> {
    let authority = request_authority(req)?;
    let port = authority.as_str()[authority.host().len()..]
        .get(1..)
        .unwrap_or_default();
    if port.is_empty() {
        return Some(None);
    }
    port.parse::<u16>().ok().filter(|port| *port != 0).map(Some)
}

/// The authority of `Host`, or the URI authority of a request without `Host` (HTTP/2 and HTTP/3).
fn request_authority<B>(req: &Request<B>) -> Option<Authority> {
    match req.headers().get(HOST) {
        Some(value) => value.to_str().ok()?.parse::<Authority>().ok(),
        None => req.uri().authority().cloned(),
    }
}

/// `scheme://host`, with the port unless it is the default port of the scheme.
fn origin(scheme: &str, host: &str, port: Option<u16>) -> String {
    let default = if scheme == "http" { 80 } else { 443 };
    match port {
        Some(port) if port != default => format!("{scheme}://{host}:{port}"),
        _ => format!("{scheme}://{host}"),
    }
}

/// Authenticates the request. A sign-in page, a redirect or a rejection ends the routing, and a
/// rejection also writes an access log entry. The error is boxed, because `ProxiedRequest` is
/// large and this function never returns its largest variant.
async fn authenticate_request<B>(
    route: &FilteredRoute,
    req: Request<B>,
    auth_ctx: &AuthContext<'_>,
    info: &RequestInfo<'_>,
    client: &client_ip::ClientAddr,
    action: &str,
) -> Result<Request<B>, Box<ProxiedRequest<Request<B>>>>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    match authenticate(route, req, auth_ctx).await {
        Authenticated::Pass(req) => Ok(req),
        Authenticated::Respond(response) => Err(Box::new(ProxiedRequest::Respond(response))),
        Authenticated::Rejected(rejection) => {
            let resource_id = route.resource_id;
            info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %rejection);
            Err(Box::new(rejected(rejection)))
        }
    }
}

/// What `prepare_upstream_request` needs about the matched route and the client.
struct PreparedRequest<'a> {
    route: &'a FilteredRoute,
    res: filter::FilterResult,
    info: &'a RequestInfo<'a>,
    client: &'a client_ip::ClientAddr,
    action: String,
    request_host: Option<String>,
    cache_key: String,
    authorized: bool,
    concurrency_guard: Option<concurrency_limit::ConcurrencyGuard>,
}

/// The connection of the request with the client IP headers and the `Host` that it sent, an
/// HTTP/2 client in the URI authority. The caller takes it before the header rules run.
fn proxied_client<B>(
    req: &Request<B>,
    info: &RequestInfo<'_>,
    secure: bool,
) -> client_ip::ProxiedClient {
    let host = req.headers().get(hyper::header::HOST).cloned().or_else(|| {
        req.uri()
            .authority()
            .and_then(|authority| hyper::header::HeaderValue::from_str(authority.as_str()).ok())
    });
    client_ip::ProxiedClient {
        peer: info.peer.ip().to_canonical(),
        remote: info.remote.ip().to_canonical(),
        forwarded: client_ip::client_ip_headers(req.headers()),
        secure,
        host,
    }
}

/// Selects the upstream server, applies the header rules and builds the cache request. The route
/// accepted the request already.
fn prepare_upstream_request<B>(
    shared: &SharedContext,
    mut req: Request<B>,
    upstream: Upstream,
    prepared: PreparedRequest<'_>,
    response_rewriter: ResponseRewriterBuilder,
) -> (
    ProxiedRequest<Request<B>>,
    ResponseRewriterBuilder,
    Option<ShortId>,
    Option<String>,
    std::net::IpAddr,
)
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let PreparedRequest {
        route,
        res,
        info,
        client,
        action,
        request_host,
        cache_key,
        authorized,
        concurrency_guard,
    } = prepared;
    let resource_id = route.resource_id;
    let route_path = route.route_path.clone();
    let secure = info.proto != "http";
    let proxied = proxied_client(&req, info, secure);
    req.extensions_mut().insert(proxied);
    let sticky_cookie = match upstream.select(&mut req, res.path_segments, client.ip, secure) {
        Ok(sticky_cookie) => sticky_cookie,
        Err(err) => {
            info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %err);
            return (
                ProxiedRequest::Err(err),
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
    };
    let response_rewriter = response_rewriter.sticky_cookie(sticky_cookie);
    if route.h2c || route.grpc_web {
        req.extensions_mut().insert(UpstreamH2c);
    }
    let response_rewriter = if route.grpc_web && grpc_web::is_grpc_web_request(req.headers()) {
        let origin = req
            .headers()
            .get(hyper::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .filter(|o| {
                grpc_web::is_allowed_origin(o, &route.filter.vhosts, request_host.as_deref())
            })
            .map(String::from);
        grpc_web::prepare_grpc_request(req.headers_mut());
        response_rewriter.grpc_web(origin)
    } else {
        response_rewriter
    };

    let target = redact::redact_uri(&req.uri().to_string());
    info!(target: "r3v3rs3::access_log", remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, target = %target);
    let span: Span = span!(Level::INFO, "http", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, target = %target);

    let stream_permit = match apply_stream_priority(route, &mut req, client.ip) {
        Ok(permit) => permit,
        Err(err) => {
            info!(target: "r3v3rs3::access_log", %resource_id, remote = %info.remote, peer = %info.peer, client = %client.ip, local = %info.local, request_id = %info.log_id, action, error = %err);
            return (
                ProxiedRequest::Err(err),
                response_rewriter,
                Some(resource_id),
                Some(route_path),
                client.ip,
            );
        }
    };

    auth::remove_auth_cookies(req.headers_mut());
    let method = req.method().clone();
    rewriter::remove_hop_by_hop_headers(req.headers_mut(), &method);
    shared.header_rewriter.pre_process(
        req.headers_mut(),
        client,
        request_host.clone(),
        request_scheme(info.proto),
    );
    let version = req.version();
    shared
        .header_rewriter
        .post_process(req.headers_mut(), version);
    let response_rewriter = apply_header_rules(
        route,
        req.headers_mut(),
        client.ip,
        request_host,
        info,
        response_rewriter,
    );
    let cache_request = route
        .cache
        .as_ref()
        .and_then(|cache| CacheRequest::new(cache, &mut req, cache_key, authorized));
    if route.cache.is_some() && cache_request.as_ref().is_none_or(|c| c.is_unsafe()) {
        crate::stats::count_cache_bypass();
    }
    (
        ProxiedRequest::Ok(Box::new(UpstreamCall {
            req,
            upstream,
            span,
            cache_request,
            guard: concurrency_guard,
            stream_permit,
        })),
        response_rewriter,
        Some(resource_id),
        Some(route_path),
        client.ip,
    )
}

/// `client` is the resolved client address, so the clients behind a trusted proxy each get
/// their own background stream limit.
fn apply_stream_priority<B>(
    route: &FilteredRoute,
    req: &mut Request<B>,
    client: std::net::IpAddr,
) -> Result<Option<r3v3rs3_api::priority::StreamPermit>, ProxyError> {
    if !route.stream_priority.enabled {
        return Ok(None);
    }
    let client_priority = req.headers().get("priority").and_then(|v| v.to_str().ok());
    let path_and_query = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let content_type = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let priority = r3v3rs3_api::priority::resolve_stream_priority(
        client_priority,
        path_and_query,
        content_type,
        &route.stream_priority,
    );
    let controller = &r3v3rs3_api::priority::GLOBAL_STREAM_CONTROLLER;
    controller.record_request(&priority);
    let limit = route
        .stream_priority
        .adaptive_concurrency
        .then_some(r3v3rs3_api::priority::DEFAULT_MAX_BACKGROUND_CONCURRENCY);
    let permit = controller
        .try_acquire(priority, client, limit)
        .ok_or(ProxyError::TooManyConcurrentRequests)?;

    if route.stream_priority.inject_header
        && let (Ok(hname), Ok(hval)) = (
            hyper::header::HeaderName::from_bytes(b"priority"),
            hyper::header::HeaderValue::from_str(&priority.to_header_value()),
        )
    {
        req.headers_mut().insert(hname, hval);
    }
    Ok(Some(permit))
}

/// Applies the request header rules of the route and hands the response header rules to the
/// response rewriter. Request rules run after the forwarded headers, so they can replace them.
fn apply_header_rules(
    route: &FilteredRoute,
    headers: &mut hyper::HeaderMap,
    client: std::net::IpAddr,
    host: Option<String>,
    info: &RequestInfo<'_>,
    response_rewriter: ResponseRewriterBuilder,
) -> ResponseRewriterBuilder {
    trace::propagate_trace_context(headers, &info.request_id);
    let client_cert = info.client_cert.cloned().unwrap_or_default();
    let variables = HeaderVariables {
        client_ip: client,
        host: host.unwrap_or_default(),
        scheme: request_scheme(info.proto),
        request_id: info.request_id.clone(),
        route: if route.base_path.is_empty() {
            "/".to_string()
        } else {
            route.base_path.clone()
        },
        client_cert_subject: client_cert.subject,
        client_cert_fingerprint: client_cert.fingerprint,
    };
    if route.header_rules.is_empty() {
        return response_rewriter.variables(variables);
    }
    route.header_rules.apply_request(headers, &variables);
    response_rewriter.header_rules(route.header_rules.clone(), variables)
}

/// Applies the client IP filter, client certificate requirement and the rate limit of the route,
/// and returns the upstream connections of the route.
fn check_policies(
    route: &FilteredRoute,
    client: std::net::IpAddr,
    client_cert: Option<&ClientCertInfo>,
) -> Result<Upstream, ProxyError> {
    let country = (!route.ip_filter.allow_countries.is_empty()
        || !route.ip_filter.deny_countries.is_empty())
    .then(|| route.geoip.lookup_country(client))
    .flatten();
    if !route
        .ip_filter
        .allows_with_country(client, country.as_deref())
    {
        return Err(ProxyError::IpNotAllowed);
    }
    if route.require_client_cert && client_cert.is_none() {
        return Err(ProxyError::ClientCertRequired);
    }
    if let Some(retry_after) = route
        .rate_limiter
        .as_ref()
        .and_then(|limiter| limiter.check(client).err())
    {
        return Err(ProxyError::TooManyRequests { retry_after });
    }
    route
        .upstream
        .clone()
        .ok_or(ProxyError::UpstreamClientCertInvalid)
}

enum Authenticated<B> {
    Pass(Request<B>),
    /// A response of the authenticator itself, like the sign-in page.
    Respond(Response<Full<Bytes>>),
    Rejected(AuthRejection),
}

/// Authenticates the request when the route requires authentication. The HTTPS redirect runs
/// first, so a browser sends the credentials on the secure connection.
async fn authenticate<B>(
    route: &FilteredRoute,
    req: Request<B>,
    ctx: &AuthContext<'_>,
) -> Authenticated<B>
where
    B: Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let Some(auth) = &route.auth else {
        return Authenticated::Pass(req);
    };
    let mut req = match auth.serve(req, ctx).await {
        ControlFlow::Continue(req) => req,
        ControlFlow::Break(response) => return Authenticated::Respond(response),
    };
    match auth.authorize(&mut req, ctx).await {
        Ok(()) => Authenticated::Pass(req),
        Err(rejection) => Authenticated::Rejected(rejection),
    }
}

/// Converts a failed authentication into the response for the client.
fn rejected<R>(rejection: AuthRejection) -> ProxiedRequest<R> {
    match rejection {
        AuthRejection::Error(err) => ProxiedRequest::Err(err),
        AuthRejection::Response(res) => ProxiedRequest::Respond(*res),
    }
}

fn is_valid_vhost_target(host_str: &str, vhosts: &[VirtualHost]) -> bool {
    let host_clean = host_name(host_str);
    if host_clean.is_empty() {
        return false;
    }
    if !vhosts.is_empty() {
        return vhosts.iter().any(|vhost| vhost.test(host_clean));
    }
    is_local_or_ip(host_clean)
}

/// Builds the HTTPS redirect for a plain HTTP request when the route upgrades insecure requests.
fn upgrade_redirect<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    header_host: Option<&str>,
    proto: &str,
) -> Option<Response<Full<Bytes>>> {
    if proto != "http" || !route.upgrade_insecure {
        return None;
    }
    let host_str = header_host?;
    if !is_valid_vhost_target(host_str, &route.filter.vhosts) {
        return None;
    }
    let port = route.https_port?;
    let mut parts = Parts::from(host_str.parse::<Uri>().ok()?);
    parts.scheme = Some(Scheme::HTTPS);
    if let Some(authority) = parts.authority {
        parts.authority = format!("{}:{}", authority.host(), port).parse().ok();
    }
    parts.path_and_query = Some(target::location_path(req.uri()));
    let uri = Uri::from_parts(parts).ok()?;
    Response::builder()
        .status(301)
        .header(LOCATION, uri.to_string())
        .body(Full::new(Bytes::new()))
        .ok()
}

/// Answers a request. The stream ends regularly only after a complete response, because the client
/// takes a regular end for the end of the response (RFC 9114 section 4.1).
async fn start_quic<T>(
    req: Request<()>,
    stream: RequestStream<T, Bytes>,
    shared_cache: Cache<Arc<ArcSwap<SharedContext>>, Arc<SharedContext>>,
    ctx: QuickContext,
) -> anyhow::Result<()>
where
    T: BidiStream<Bytes> + Send + 'static,
    <T as BidiStream<Bytes>>::RecvStream: Send + Sync,
    <T as BidiStream<Bytes>>::SendStream: Send + 'static,
{
    let (mut send, mut recv) = stream.split();
    if rewriter::has_connection_headers(req.headers()) {
        // A malformed request is a stream error, and the connection goes on (RFC 9114 section
        // 4.1.2).
        send.stop_stream(h3::error::Code::H3_MESSAGE_ERROR);
        recv.stop_sending(h3::error::Code::H3_MESSAGE_ERROR);
        return Ok(());
    }
    let sent = send_answer::<T>(req, recv, &mut send, shared_cache, ctx).await;
    if sent.is_err() {
        // The code of an abandoned response (RFC 9114 section 4.1.1).
        send.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
        return sent;
    }
    Ok(send.finish().await?)
}

/// Routes a request and sends the response, except for the end of the stream.
async fn send_answer<T>(
    mut req: Request<()>,
    recv: RequestStream<T::RecvStream, Bytes>,
    send: &mut RequestStream<T::SendStream, Bytes>,
    mut shared_cache: Cache<Arc<ArcSwap<SharedContext>>, Arc<SharedContext>>,
    ctx: QuickContext,
) -> anyhow::Result<()>
where
    T: BidiStream<Bytes> + Send + 'static,
    <T as BidiStream<Bytes>>::RecvStream: Send + Sync,
    <T as BidiStream<Bytes>>::SendStream: Send + 'static,
{
    let shared = shared_cache.load();
    let request_id = trace::resolve_request_id(req.headers());
    let info = RequestInfo {
        valid_host: target::normalize_host(&mut req).is_ok(),
        remote: ctx.remote,
        peer: ctx.remote,
        local: ctx.local.map(|ip| ip.to_string()).unwrap_or_default(),
        sni: None,
        proto: "h3",
        client_cert: ctx.client_cert.as_deref(),
        early_data: false,
        log_id: logged_request_id(&request_id),
        request_id,
    };
    let start = std::time::Instant::now();
    let is_get = req.method() == Method::GET;
    let is_head = req.method() == Method::HEAD;
    let method = req.method().to_string();
    let uri = req.uri().to_string();
    let host = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let request_headers = extract_headers(req.headers());
    let content_type = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    // The body is attached before routing, so an authenticator can read a form submission.
    let body = BoxBody::new(ByteCountBody::rx(StreamBody::new(StreamWrapper::<T> {
        stream: recv,
    })));
    let (req, response_rewriter, resource_id, route_path, client_ip) =
        route_request(shared, req.map(|()| body), &info).await;
    let proxy_id = resource_id.map(|id| id.to_string());
    crate::stats::count_h3_request(proxy_id.as_deref(), route_path.as_deref());
    if shared.quarantine.is_quarantined(&client_ip) {
        return Err(anyhow::anyhow!("Quarantined IP connection dropped"));
    }

    let own_response = answered_by_r3v3rs3(&req);
    let res = upstream_response(req).await;
    let mapped = response_rewriter
        .request_id(info.request_id.clone())
        .build()
        .map_response(res)
        .map(|res| without_head_content(is_head, res));
    let duration = start.elapsed();
    crate::stats::record_request_duration(duration, proxy_id.as_deref(), route_path.as_deref());
    let country = shared.geoip.lookup_country(client_ip);
    check_and_record_quarantine(&shared.quarantine, client_ip, &uri, own_response, &mapped);
    let line = record_access_log(
        AccessLogMeta {
            resource_id,
            client_ip,
            country,
            method,
            host,
            uri,
            proto: "h3".to_string(),
            request_headers,
            request_body: None,
            content_type,
            is_websocket: false,
            log_id: info.log_id.clone(),
        },
        duration,
        &mapped,
    );
    let (parts, body) = drain::end_event_stream(is_get, mapped?, &ctx.draining).into_parts();
    let body = counted_body(body, line);
    let mut res = Response::from_parts(parts, ());
    rewriter::drop_connection_headers(res.headers_mut());
    add_date(res.headers_mut())?;
    let mut res_stream = BodyStream::new(body);

    send.send_response(res).await?;

    while let Some(frame) = res_stream.next().await {
        send_frame(send, frame?).await?;
    }
    Ok(())
}

/// Adds `Date` to a response that has none (RFC 9110 section 6.6.1). hyper does it for HTTP/1.1 and
/// HTTP/2.
fn add_date(headers: &mut hyper::HeaderMap) -> anyhow::Result<()> {
    if !headers.contains_key(DATE) {
        let now = httpdate::fmt_http_date(SystemTime::now());
        headers.insert(DATE, HeaderValue::from_str(&now)?);
    }
    Ok(())
}

/// Sends one body frame of the response.
async fn send_frame<T>(
    send: &mut RequestStream<T, Bytes>,
    frame: Frame<Bytes>,
) -> anyhow::Result<()>
where
    T: h3::quic::SendStream<Bytes>,
{
    match frame.into_data() {
        Ok(data) => send.send_data(data).await?,
        Err(frame) => {
            if let Ok(trailers) = frame.into_trailers() {
                send.send_trailers(trailers).await?;
            }
        }
    }
    Ok(())
}

/// Runs the routed request against its upstream server, or returns the response the router built.
async fn upstream_response<B>(
    req: ProxiedRequest<Request<B>>,
) -> Result<Response<BoxBody<Bytes, anyhow::Error>>, anyhow::Error>
where
    B: Body<Data = Bytes> + Send + Sync + 'static,
    B::Error: Into<anyhow::Error>,
{
    match req {
        ProxiedRequest::Ok(call) => {
            let UpstreamCall {
                req,
                upstream,
                span,
                cache_request,
                guard,
                stream_permit,
            } = *call;
            let req = req.map(|b| BoxBody::new(b.map_err(Into::into)));
            let res = cache::fetch(&upstream, req, cache_request)
                .instrument(span)
                .await;
            match res {
                Ok(mut resp) => {
                    let route_guard = (guard, stream_permit);
                    if let Some(sender) = resp
                        .extensions_mut()
                        .remove::<pool::UpgradeRouteGuardSender>()
                    {
                        if let Ok(mut lock) = sender.0.lock()
                            && let Some(tx) = lock.take()
                        {
                            let _ = tx.send(Box::new(route_guard));
                        }
                        let (parts, body) = resp.into_parts();
                        let guarded = concurrency_limit::GuardedBody::new(body, None, None);
                        Ok(Response::from_parts(parts, BoxBody::new(guarded)))
                    } else {
                        let (parts, body) = resp.into_parts();
                        let guarded =
                            concurrency_limit::GuardedBody::new(body, route_guard.0, route_guard.1);
                        Ok(Response::from_parts(parts, BoxBody::new(guarded)))
                    }
                }
                Err(err) => {
                    drop(guard);
                    drop(stream_permit);
                    Err(err)
                }
            }
        }
        ProxiedRequest::Respond(resp) => Ok(resp.map(|b| BoxBody::new(b.map_err(Into::into)))),
        ProxiedRequest::Err(err) => {
            // A failure of the client is not an upstream error.
            if !err.is_client_failure() {
                crate::stats::count_upstream_error_kind(classify_proxy_error(&err));
            }
            Err(err.into())
        }
    }
}

fn classify_proxy_error(err: &ProxyError) -> crate::stats::UpstreamErrorKind {
    use crate::stats::UpstreamErrorKind;
    match err {
        ProxyError::UpstreamTimeout => UpstreamErrorKind::Timeout,
        ProxyError::NoUpstreamAvailable => UpstreamErrorKind::CircuitOpen,
        ProxyError::NoRouteFound | ProxyError::NoUpstreamServers => UpstreamErrorKind::NoRoute,
        _ => UpstreamErrorKind::Other,
    }
}

struct StreamWrapper<T: BidiStream<Bytes>> {
    stream: RequestStream<T::RecvStream, Bytes>,
}

impl<T: BidiStream<Bytes>> Stream for StreamWrapper<T> {
    type Item = Result<Frame<Bytes>, anyhow::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.stream.poll_recv_data(cx) {
            std::task::Poll::Ready(Ok(Some(mut data))) => {
                std::task::Poll::Ready(Some(Ok(Frame::data(data.copy_to_bytes(data.remaining())))))
            }
            std::task::Poll::Ready(Ok(None)) => std::task::Poll::Ready(None),
            std::task::Poll::Ready(Err(err)) => std::task::Poll::Ready(Some(Err(err.into()))),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

fn configure_response_rewriter<B>(
    builder: ResponseRewriterBuilder,
    route: &FilteredRoute,
    req: &Request<B>,
    secure: bool,
) -> ResponseRewriterBuilder {
    builder
        .https_port(route.https_port)
        .quic_port(route.quic_port)
        .error_pages(route.error_pages.clone())
        .hide_branding(route.hide_branding)
        .compression(route.compression.clone().map(|config| {
            let path = req.uri().path();
            ResponseCompression::new(config, req.method(), path, req.headers(), secure)
        }))
}

const DEFAULT_MAINTENANCE_BODY: &str = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n  <title>Under Maintenance</title>\n  <style>\n    body { font-family: -apple-system, BlinkMacSystemFont, \"Segoe UI\", Roboto, sans-serif; background: #0f172a; color: #f8fafc; display: flex; align-items: center; justify-content: center; height: 100vh; margin: 0; padding: 1rem; box-sizing: border-box; }\n    .card { background: #1e293b; border: 1px solid #334155; border-radius: 0.75rem; padding: 2.5rem; max-width: 32rem; text-align: center; box-shadow: 0 10px 25px rgba(0,0,0,0.5); }\n    h1 { font-size: 1.5rem; margin-top: 0; margin-bottom: 0.75rem; color: #f1f5f9; }\n    p { font-size: 0.95rem; line-height: 1.5; color: #94a3b8; margin: 0; }\n  </style>\n</head>\n<body>\n  <div class=\"card\">\n    <h1>Under Maintenance</h1>\n    <p>This service is temporarily undergoing scheduled maintenance. Please check back shortly.</p>\n  </div>\n</body>\n</html>\n";

fn is_html_body(body: &[u8], body_str: &str) -> bool {
    body.starts_with(b"<!DOCTYPE") || body.starts_with(b"<html") || body_str.contains("</html>")
}

/// The answer of a route in maintenance: the error page of the theme for `error_page`, else the
/// configured or the default maintenance page.
fn maintenance_exit(maintenance: &r3v3rs3_api::proxy::MaintenanceConfig) -> EarlyExit {
    if maintenance.error_page {
        return EarlyExit::Err(ProxyError::Maintenance {
            status: StatusCode::from_u16(maintenance.status)
                .unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            retry_after: maintenance.retry_after,
        });
    }
    EarlyExit::Respond(Box::new(maintenance_response(maintenance)))
}

fn maintenance_response(
    maintenance: &r3v3rs3_api::proxy::MaintenanceConfig,
) -> Response<Full<Bytes>> {
    let status =
        StatusCode::from_u16(maintenance.status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
    let body = if maintenance.body.is_empty() {
        DEFAULT_MAINTENANCE_BODY.as_bytes().to_vec()
    } else {
        maintenance.body.as_bytes().to_vec()
    };
    let content_type = if is_html_body(&body, &maintenance.body) {
        HeaderValue::from_static("text/html; charset=utf-8")
    } else {
        HeaderValue::from_static("text/plain; charset=utf-8")
    };
    let mut res = Response::new(Full::new(Bytes::from(body)));
    *res.status_mut() = status;
    res.headers_mut()
        .insert(hyper::header::CONTENT_TYPE, content_type);
    // Another site must not show the page in a frame. A response header rule can replace both.
    res.headers_mut().insert(
        hyper::header::X_FRAME_OPTIONS,
        HeaderValue::from_static("DENY"),
    );
    res.headers_mut().insert(
        hyper::header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    if let Some(retry_after) = maintenance.retry_after
        && let Ok(val) = HeaderValue::from_str(&retry_after.to_string())
    {
        res.headers_mut().insert(hyper::header::RETRY_AFTER, val);
    }
    res
}

fn check_dictionary_request<B>(
    route: &FilteredRoute,
    req: &Request<B>,
) -> Option<Response<Full<Bytes>>> {
    let compression = route.compression.as_ref()?;
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return None;
    }
    let path = req.uri().path();
    let dict = compression.dictionaries.iter().find(|d| d.path == path)?;
    Some(dictionary_response(dict, req.method()))
}

fn dictionary_response(
    dict: &r3v3rs3_api::compression_dictionary::CompressionDictionary,
    method: &Method,
) -> Response<Full<Bytes>> {
    let raw_bytes = dict.raw_data.as_bytes();
    let body = if method == Method::HEAD {
        Full::new(Bytes::new())
    } else {
        Full::new(Bytes::copy_from_slice(raw_bytes))
    };
    let mut res = Response::new(body);
    *res.status_mut() = StatusCode::OK;
    let headers = res.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    // `private`: the client passed the access checks of the route for this answer, so no shared
    // cache may store it and give it to another client (RFC 9111 section 5.2.2.7).
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    headers.insert(CONTENT_LENGTH, HeaderValue::from(raw_bytes.len()));
    let use_as_dict = format!("match=\"{}\", id=\"{}\"", dict.match_pattern, dict.id);
    if let Ok(val) = HeaderValue::from_str(&use_as_dict) {
        headers.insert(HeaderName::from_static("use-as-dictionary"), val);
    }
    let clean_hash = dict.sha256_sf.trim_matches(':');
    let etag_val = format!("\"{clean_hash}\"");
    if let Ok(val) = HeaderValue::from_str(&etag_val) {
        headers.insert(ETAG, val);
    }
    res
}

/// A cache purge needs the authentication of the route or a client on this host. A trusted peer
/// forwards the requests of every internet client, so neither the peer nor its trust counts.
fn is_purge_authorized(has_auth: bool, client: &client_ip::ClientAddr) -> bool {
    client.ip.is_loopback() || has_auth
}

fn handle_purge_request<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    client: &client_ip::ClientAddr,
) -> (StatusCode, String) {
    if !is_purge_authorized(route.auth.is_some(), client) {
        return (
            StatusCode::FORBIDDEN,
            "Forbidden: cache purge requires authentication or trusted client IP\n".to_string(),
        );
    }
    if let Some(cache) = &route.cache {
        let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
        let count = cache.purge_path(path);
        (
            StatusCode::OK,
            format!("Purged {} entries matching {}\n", count, req.uri()),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            "Cache is not enabled for this proxy\n".to_string(),
        )
    }
}

fn build_purge_response(status: StatusCode, msg: String) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(msg)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn check_post_auth_early_response<B>(
    route: &FilteredRoute,
    req: &mut Request<B>,
    request_host: Option<&str>,
    info: &RequestInfo<'_>,
    client: &client_ip::ClientAddr,
    action: &str,
) -> Option<Response<Full<Bytes>>> {
    // A dictionary holds content of the site, so it is served only to a client that passed the
    // access policies and the authentication of the route.
    if let Some(response) = check_dictionary_request(route, req) {
        return Some(response);
    }
    if route.grpc_web && grpc_web::is_grpc_web_preflight(req) {
        return Some(grpc_web::cors_preflight_response(
            req.headers(),
            &route.filter.vhosts,
            request_host,
        ));
    }
    handle_purge_or_fixed(route, req, info, client, action).or_else(|| max_forwards::count_hop(req))
}

fn handle_purge_or_fixed<B>(
    route: &FilteredRoute,
    req: &Request<B>,
    info: &RequestInfo<'_>,
    client: &client_ip::ClientAddr,
    action: &str,
) -> Option<Response<Full<Bytes>>> {
    if route.cache.is_some() && req.method().as_str() == "PURGE" {
        let (status, msg) = handle_purge_request(route, req, client);
        let resource_id = route.resource_id;
        info!(
            target: "r3v3rs3::access_log",
            %resource_id,
            remote = %info.remote,
            peer = %info.peer,
            client = %client.ip,
            local = %info.local,
            action,
            status = status.as_u16(),
        );
        Some(build_purge_response(status, msg))
    } else {
        route
            .response
            .as_ref()
            .map(|resp| fixed::respond(resp, req))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::HeaderMap;
    use hyper::header::{AUTHORIZATION, COOKIE, HeaderValue, SET_COOKIE, USER_AGENT};

    /// RFC 8470 section 5.1: an intermediary must not remove an Early-Data header that is
    /// present, also on a connection without early data.
    #[test]
    fn an_early_data_header_of_the_client_is_kept() {
        let remote: SocketAddr = "198.51.100.4:40000".parse().unwrap();
        let info = RequestInfo {
            valid_host: true,
            remote,
            peer: remote,
            local: String::new(),
            sni: None,
            proto: "https",
            client_cert: None,
            early_data: false,
            request_id: String::new(),
            log_id: String::new(),
        };
        let mut req = Request::builder()
            .header(r3v3rs3_api::early_data::EARLY_DATA_HEADER, "1")
            .body(())
            .unwrap();
        assert!(validate_early_data(&mut req, &info).is_none());
        assert_eq!(
            req.headers()
                .get(r3v3rs3_api::early_data::EARLY_DATA_HEADER)
                .unwrap(),
            "1"
        );
    }

    #[test]
    fn one_scanner_probe_counts_as_one_violation() {
        let quarantine = crate::security::AutoQuarantineTracker::default();
        let ip: std::net::IpAddr = "203.0.113.9".parse().unwrap();
        let ok: Result<Response<()>, anyhow::Error> = Ok(Response::new(()));
        let max = quarantine.get_config().max_violations;
        for _ in 1..max {
            check_and_record_quarantine(&quarantine, ip, "/.env", false, &ok);
            assert!(!quarantine.is_quarantined(&ip));
        }
        check_and_record_quarantine(&quarantine, ip, "/.env", false, &ok);
        assert!(quarantine.is_quarantined(&ip));
    }

    #[test]
    fn test_extract_headers_redaction() {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-token-xyz"),
        );
        headers.insert(COOKIE, HeaderValue::from_static("session_id=abcdef123456"));
        headers.insert(
            SET_COOKIE,
            HeaderValue::from_static("jwt=header.payload.sig"),
        );
        headers.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("key-999"),
        );
        headers.insert(USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));

        let extracted = extract_headers(&headers);
        for entry in extracted {
            match entry.name.to_ascii_lowercase().as_str() {
                "authorization" | "cookie" | "set-cookie" | "x-api-key" => {
                    assert_eq!(entry.value, "[REDACTED]");
                }
                "user-agent" => {
                    assert_eq!(entry.value, "Mozilla/5.0");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn test_purge_authorization() {
        let loopback_addr = client_ip::ClientAddr {
            peer: "127.0.0.1".parse().unwrap(),
            ip: "127.0.0.1".parse().unwrap(),
            trusted_peer: false,
        };
        assert!(is_purge_authorized(false, &loopback_addr));
        assert!(is_purge_authorized(true, &loopback_addr));

        let ipv6_loopback = client_ip::ClientAddr {
            peer: "::1".parse().unwrap(),
            ip: "::1".parse().unwrap(),
            trusted_peer: false,
        };
        assert!(is_purge_authorized(false, &ipv6_loopback));

        // A trusted CDN or proxy forwards every internet client; the client behind it is not
        // trusted, so it purges only with authentication.
        let behind_trusted_peer = client_ip::ClientAddr {
            peer: "198.51.100.10".parse().unwrap(),
            ip: "203.0.113.5".parse().unwrap(),
            trusted_peer: true,
        };
        assert!(!is_purge_authorized(false, &behind_trusted_peer));
        assert!(is_purge_authorized(true, &behind_trusted_peer));

        // The same holds for a trusted proxy on the same host.
        let behind_local_proxy = client_ip::ClientAddr {
            peer: "127.0.0.1".parse().unwrap(),
            ip: "203.0.113.5".parse().unwrap(),
            trusted_peer: true,
        };
        assert!(!is_purge_authorized(false, &behind_local_proxy));

        let remote_addr = client_ip::ClientAddr {
            peer: "198.51.100.1".parse().unwrap(),
            ip: "198.51.100.1".parse().unwrap(),
            trusted_peer: false,
        };
        assert!(!is_purge_authorized(false, &remote_addr));
        assert!(is_purge_authorized(true, &remote_addr));
    }

    #[test]
    fn test_authorized_request_headers() {
        let empty = HeaderMap::new();
        assert!(!is_authorized_request_headers(&empty, false));
        assert!(is_authorized_request_headers(&empty, true));

        let mut cookie_headers = HeaderMap::new();
        cookie_headers.insert(COOKIE, HeaderValue::from_static("session_id=abc123456"));
        assert!(is_authorized_request_headers(&cookie_headers, false));

        let mut auth_headers = HeaderMap::new();
        auth_headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer token123"));
        assert!(is_authorized_request_headers(&auth_headers, false));
    }

    #[test]
    fn test_is_valid_vhost_target() {
        let vhost: VirtualHost = "example.com".parse().unwrap();
        let vhosts = vec![vhost];

        assert!(is_valid_vhost_target("example.com", &vhosts));
        assert!(is_valid_vhost_target("example.com:8080", &vhosts));
        assert!(!is_valid_vhost_target("evil.com", &vhosts));
        assert!(!is_valid_vhost_target("evil.com:8080", &vhosts));

        let empty_vhosts: Vec<VirtualHost> = vec![];
        assert!(is_valid_vhost_target("localhost", &empty_vhosts));
        assert!(is_valid_vhost_target("127.0.0.1", &empty_vhosts));
        assert!(is_valid_vhost_target("192.168.1.1:8080", &empty_vhosts));
        assert!(!is_valid_vhost_target("evil.com", &empty_vhosts));
    }

    #[test]
    fn test_is_valid_secure_redirect_host() {
        let router = Router::default();
        let local: SocketAddr = "127.0.0.1:443".parse().unwrap();

        assert!(is_valid_secure_redirect_host("localhost", &router, local));
        assert!(is_valid_secure_redirect_host("127.0.0.1", &router, local));
        assert!(!is_valid_secure_redirect_host("evil.com", &router, local));
    }

    /// RFC 3986 section 3.2.2: an IPv6 host is in brackets, so its colons are not the port. A
    /// redirect to HTTPS must keep the host and the port that the client asked for.
    #[test]
    fn an_ipv6_host_is_redirected_to_https() {
        let router = Router::default();
        let local: SocketAddr = "[::1]:8443".parse().unwrap();
        let secure = |host: &str| {
            let req = Request::builder()
                .uri("/a?b=1")
                .header(HOST, host)
                .body(())
                .unwrap();
            get_secure_uri(&req, &router, local)
                .ok()
                .map(|uri| uri.to_string())
        };
        assert_eq!(
            secure("[2001:db8::1]:8443").as_deref(),
            Some("https://[2001:db8::1]:8443/a?b=1")
        );
        assert_eq!(
            secure("[2001:db8::1]").as_deref(),
            Some("https://[2001:db8::1]/a?b=1")
        );
        assert_eq!(secure("[2001:db8::1"), None);
        assert_eq!(secure("[10.0.0.1]"), None);

        let names: Vec<VirtualHost> = vec!["example.com".parse().unwrap()];
        assert!(!is_valid_vhost_target("[example.com]", &names));
        let vhosts: Vec<VirtualHost> = vec!["2001:db8::1".parse().unwrap()];
        assert!(is_valid_vhost_target("[2001:db8::1]", &vhosts));
        assert!(is_valid_vhost_target("[2001:db8::1]:8080", &vhosts));
        assert!(!is_valid_vhost_target("[2001:db8::2]", &vhosts));
        assert!(is_valid_vhost_target("[2001:db8::1]", &[]));
    }

    #[test]
    fn test_header_host_ipv6_literal() {
        let req = Request::builder()
            .header(HOST, "[::1]:8080")
            .body(())
            .unwrap();
        assert_eq!(header_host(&req), Some("[::1]"));

        let req = Request::builder().header(HOST, "[::1]").body(()).unwrap();
        assert_eq!(header_host(&req), Some("[::1]"));

        let req = Request::builder()
            .header(HOST, "example.com:8080")
            .body(())
            .unwrap();
        assert_eq!(header_host(&req), Some("example.com"));

        let req = Request::builder()
            .header(HOST, "example.com")
            .body(())
            .unwrap();
        assert_eq!(header_host(&req), Some("example.com"));
    }
}
