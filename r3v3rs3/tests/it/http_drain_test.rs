//! The stop of a server with open HTTP connections. The requirement is the graceful shutdown of
//! RFC 9112 section 9.6 (HTTP/1.1) and RFC 9113 section 6.8 (HTTP/2): the server takes no new
//! request, answers every request that runs, and closes the connection.

use crate::common;
use anyhow::Context as _;
use axum::{
    Router,
    extract::{WebSocketUpgrade, ws::WebSocket},
    response::sse::{Event, Sse},
    routing::get,
};
use common::{
    TestPort, TestStorage, alloc_tcp_port, http_port_entry, http_proxy_entry, http_route,
    serve_http_upstream, wait_for_listener, wait_until,
};
use futures::{SinkExt, StreamExt, stream};
use r3v3rs3::config::new_appinfo;
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3_api::{app::AppConfig, proxy::HttpProxy};
use reqwest::StatusCode;
use std::{convert::Infallible, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Notify,
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::Message;
use url::Url;

/// The longest time that a stop may take when no request runs. The graceful timeout of these
/// tests is the default of 30 seconds, so a stop that waits for its end fails.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// Holds the answer of `/slow` back until the test releases it.
#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
}

async fn slow(gate: Arc<Gate>) -> &'static str {
    gate.started.notify_one();
    gate.release.notified().await;
    "finished"
}

/// Sends one event and then nothing, as the stream of a quiet application does.
async fn events() -> Sse<impl stream::Stream<Item = Result<Event, Infallible>>> {
    let first = stream::once(async { Ok(Event::default().data("first")) });
    Sse::new(first.chain(stream::pending()))
}

/// Sends one event, and the last one when the test releases it, as a call that streams its answer.
async fn answer_events(
    gate: Arc<Gate>,
) -> Sse<impl stream::Stream<Item = Result<Event, Infallible>>> {
    let first = stream::once(async { Ok(Event::default().data("first")) });
    let last = stream::once(async move {
        gate.release.notified().await;
        Ok(Event::default().data("last"))
    });
    Sse::new(first.chain(last))
}

async fn echo(mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        if socket.send(message).await.is_err() {
            break;
        }
    }
}

async fn start_upstream(gate: Arc<Gate>) -> anyhow::Result<Url> {
    let answer_gate = gate.clone();
    let app = Router::new()
        .route("/fast", get(|| async { "ok" }))
        .route("/slow", get(move || slow(gate.clone())))
        .route(
            "/events",
            get(events).post(move || answer_events(answer_gate.clone())),
        )
        .route(
            "/ws",
            get(|upgrade: WebSocketUpgrade| async { upgrade.on_upgrade(echo) }),
        );
    serve_http_upstream(app).await
}

/// A server with one HTTP port in front of the upstream.
struct ProxyServer {
    channels: ServerChannels,
    task: JoinHandle<anyhow::Result<()>>,
    port: TestPort,
}

impl ProxyServer {
    async fn start(gate: Arc<Gate>) -> anyhow::Result<Self> {
        Self::start_with(gate, AppConfig::default()).await
    }

    async fn start_with(gate: Arc<Gate>, config: AppConfig) -> anyhow::Result<Self> {
        let upstream = start_upstream(gate).await?;
        let port = alloc_tcp_port().await?;
        let proxy = HttpProxy {
            vhosts: vec!["localhost".parse()?],
            routes: vec![http_route("/", upstream.as_str(), None)],
            ..Default::default()
        };
        let storage = TestStorage::builder()
            .config(config)
            .ports(vec![http_port_entry("http", &port)])
            .proxies(vec![http_proxy_entry("proxy", "http", proxy)])
            .build();
        let log_dir =
            std::env::temp_dir().join(format!("r3v3rs3-test-logs-{}", std::process::id()));
        std::fs::create_dir_all(&log_dir)?;
        let (server, channels) = Server::new(new_appinfo(Path::new("."), &log_dir), storage).await;
        let task = tokio::spawn(server.start());
        wait_for_listener(port.socket_addr()).await?;
        Ok(Self {
            channels,
            task,
            port,
        })
    }

    /// Stops the server and waits until it refuses a new connection.
    async fn stop(&self) -> anyhow::Result<()> {
        let addr = self.port.socket_addr();
        self.channels.shutdown();
        wait_until(
            || async move { Ok(TcpStream::connect(addr).await.is_err()) },
            "the listener still accepts connections after the stop",
        )
        .await
    }

    /// Waits until the server ended.
    async fn ended(self) -> anyhow::Result<()> {
        tokio::time::timeout(STOP_LIMIT, self.task)
            .await
            .context("a connection without a running request delayed the stop")??
    }
}

fn http1_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder().http1_only().build()?)
}

fn http2_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder().http2_prior_knowledge().build()?)
}

/// Builds the client after the start of the server, which installs the TLS provider of the process.
type NewClient = fn() -> anyhow::Result<reqwest::Client>;

async fn check_running_request(client: NewClient) -> anyhow::Result<()> {
    let gate = Arc::new(Gate::default());
    let server = ProxyServer::start(gate.clone()).await?;
    let request = client()?.get(server.port.http_url("/slow")).send();
    let answer = tokio::spawn(async move {
        let response = request.await?;
        let status = response.status();
        anyhow::Ok((status, response.text().await?))
    });
    tokio::time::timeout(STOP_LIMIT, gate.started.notified())
        .await
        .context("the request did not reach the upstream server")?;

    server.stop().await?;
    gate.release.notify_one();
    let answer = answer.await?.context("the stop cut the running request")?;
    assert_eq!(answer, (StatusCode::OK, "finished".to_string()));
    server.ended().await
}

#[tokio::test]
async fn a_stop_answers_the_running_http1_request() -> anyhow::Result<()> {
    check_running_request(http1_client).await
}

#[tokio::test]
async fn a_stop_answers_the_running_http2_request() -> anyhow::Result<()> {
    check_running_request(http2_client).await
}

/// `shutdown_graceful_timeout` is the longest time that a stop waits, also for an upstream server
/// that never answers.
#[tokio::test]
async fn a_request_that_does_not_end_delays_the_stop_for_one_timeout() -> anyhow::Result<()> {
    const TIMEOUT: Duration = Duration::from_secs(2);
    let gate = Arc::new(Gate::default());
    let config = AppConfig {
        shutdown_graceful_timeout: TIMEOUT,
        ..Default::default()
    };
    let server = ProxyServer::start_with(gate.clone(), config).await?;
    let request = tokio::spawn(reqwest::get(server.port.http_url("/slow")));
    tokio::time::timeout(STOP_LIMIT, gate.started.notified())
        .await
        .context("the request did not reach the upstream server")?;

    let started = std::time::Instant::now();
    server.stop().await?;
    server.ended().await?;
    let took = started.elapsed();
    assert!(took >= TIMEOUT, "the stop did not wait: {took:?}");
    assert!(
        request.await?.is_err(),
        "the request got an answer that the upstream server never sent"
    );
    Ok(())
}

async fn check_idle_connection(client: NewClient) -> anyhow::Result<()> {
    let server = ProxyServer::start(Arc::default()).await?;
    let client = client()?;
    // The client keeps the connection of this request in its pool.
    let response = client.get(server.port.http_url("/fast")).send().await?;
    assert_eq!(response.text().await?, "ok");

    server.stop().await?;
    server.ended().await?;
    drop(client);
    Ok(())
}

#[tokio::test]
async fn an_idle_http1_connection_does_not_delay_the_stop() -> anyhow::Result<()> {
    check_idle_connection(http1_client).await
}

#[tokio::test]
async fn an_idle_http2_connection_does_not_delay_the_stop() -> anyhow::Result<()> {
    check_idle_connection(http2_client).await
}

/// A browser opens connections in advance, and a client can hold one open to delay the stop.
#[tokio::test]
async fn a_connection_that_sent_nothing_does_not_delay_the_stop() -> anyhow::Result<()> {
    let server = ProxyServer::start(Arc::default()).await?;
    let mut silent = TcpStream::connect(server.port.socket_addr()).await?;
    // The kernel hands the connections over in order, so this answer proves that the server
    // already serves the silent connection.
    let response = reqwest::get(server.port.http_url("/fast")).await?;
    assert_eq!(response.status(), StatusCode::OK);

    server.stop().await?;
    server.ended().await?;
    assert_eq!(silent.read(&mut [0; 1]).await?, 0);
    Ok(())
}

/// The client never closes its side after the answer, so only the server can end the connection.
#[tokio::test]
async fn a_client_that_does_not_close_does_not_delay_the_stop() -> anyhow::Result<()> {
    let server = ProxyServer::start(Arc::default()).await?;
    let mut client = TcpStream::connect(server.port.socket_addr()).await?;
    let request = b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n";
    client.write_all(request).await?;
    let mut answer = Vec::new();
    while !answer.ends_with(b"ok") {
        anyhow::ensure!(client.read_buf(&mut answer).await? > 0, "no answer");
    }

    server.stop().await?;
    server.ended().await?;
    assert_eq!(client.read(&mut [0; 1]).await?, 0);
    Ok(())
}

/// An event stream has no end of its own. Its client connects again after the end (WHATWG HTML,
/// server-sent events), so the stop ends the stream instead of waiting for it.
#[tokio::test]
async fn a_stop_ends_an_event_stream() -> anyhow::Result<()> {
    let server = ProxyServer::start(Arc::default()).await?;
    let mut response = reqwest::get(server.port.http_url("/events")).await?;
    let first = response.chunk().await?.context("no event")?;
    assert_eq!(first, "data: first\n\n");

    server.stop().await?;
    let end = tokio::time::timeout(STOP_LIMIT, response.chunk())
        .await
        .context("the stop did not end the event stream")?;
    assert_eq!(end.context("the stop cut the event stream")?, None);
    server.ended().await
}

/// An event stream that answers a `POST` request is the answer of a call, for example of an MCP
/// tool. It has an end, and the client cannot send the request again, so the stop waits for it.
#[tokio::test]
async fn a_stop_waits_for_an_event_stream_that_answers_a_post() -> anyhow::Result<()> {
    let gate = Arc::new(Gate::default());
    let server = ProxyServer::start(gate.clone()).await?;
    let request = http1_client()?.post(server.port.http_url("/events"));
    let mut response = request.send().await?;
    let first = response.chunk().await?.context("no event")?;
    assert_eq!(first, "data: first\n\n");

    server.stop().await?;
    gate.release.notify_one();
    let rest = response.text().await.context("the stop cut the answer")?;
    assert_eq!(rest, "data: last\n\n");
    server.ended().await
}

/// A WebSocket has no end of its own either.
#[tokio::test]
async fn a_websocket_does_not_delay_the_stop() -> anyhow::Result<()> {
    let server = ProxyServer::start(Arc::default()).await?;
    let mut url = server.port.http_url("/ws");
    url.set_scheme("ws")
        .map_err(|()| anyhow::anyhow!("no ws scheme"))?;
    let (mut socket, _) = tokio_tungstenite::connect_async(url.as_str()).await?;
    socket.send(Message::text("before")).await?;
    let answer = socket.next().await.context("the WebSocket ended")??;
    assert_eq!(answer, Message::text("before"));

    server.stop().await?;
    server.ended().await?;
    drop(socket);
    Ok(())
}
