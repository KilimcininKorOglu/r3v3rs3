//! The proxy hands a request for the address of a registered panel to the panel router in
//! process. No server listens on that address, so every answer below proves the in-process path.

use axum::{
    Router,
    extract::{ConnectInfo, WebSocketUpgrade, ws::WebSocket},
    http::HeaderMap,
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{any, get},
};
use futures::{SinkExt, StreamExt};
use hyper::Uri;
use r3v3rs3::proxy::{http::client_ip::ProxiedClient, panel};
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::proxy::HttpProxy;
use std::net::SocketAddr;
use std::time::Duration;
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::common;
use common::process::{ServerDir, ServerProcess, panel_proxy};
use common::{TestStorage, alloc_tcp_port, http_port_entry, http_proxy_entry, http_route};

/// Answers with the peer address, the `Host`, and the connection that the proxy saw: the panel
/// resolves its client address for bans, rate limits and audit records from the last one.
async fn whoami(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    proxied: Option<axum::Extension<ProxiedClient>>,
    headers: HeaderMap,
) -> String {
    let host = headers
        .get("host")
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default();
    let client = proxied.map_or_else(
        || "none".to_string(),
        |axum::Extension(client)| {
            let forwarded = client
                .forwarded
                .get("x-forwarded-for")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("none");
            format!(
                "{} {} forwarded={forwarded} secure={}",
                client.peer, client.remote, client.secure
            )
        },
    );
    format!("{} {host} {client}", peer.ip())
}

async fn echo(ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(|mut socket: WebSocket| async move {
        while let Some(Ok(message)) = socket.recv().await {
            if socket.send(message).await.is_err() {
                return;
            }
        }
    })
}

/// Sends one event and keeps the stream open, as the event stream of the panel does.
async fn events() -> impl IntoResponse {
    let first =
        futures::stream::once(async { Ok::<_, axum::Error>(Event::default().data("ready")) });
    Sse::new(first.chain(futures::stream::pending())).keep_alive(KeepAlive::default())
}

#[tokio::test]
async fn the_proxy_serves_a_registered_panel_in_process() -> anyhow::Result<()> {
    let panel_addr = alloc_tcp_port().await?.socket_addr();
    let proxy_port = alloc_tcp_port().await?;
    let router = Router::new()
        .route("/whoami", get(whoami))
        .route("/ws", any(echo))
        .route("/events", get(events));
    panel::install(panel_addr, router);

    let config = TestStorage::builder()
        .ports(vec![http_port_entry("pnl-prt", &proxy_port)])
        .proxies(vec![http_proxy_entry(
            "pnl-prx",
            "pnl-prt",
            HttpProxy {
                vhosts: vec!["localhost".parse().unwrap()],
                routes: vec![http_route("/", &format!("http://{panel_addr}/"), None)],
                ..Default::default()
            },
        )])
        .build();

    let port = proxy_port.socket_addr().port();
    let result = common::with_server(config, |_| async move {
        check_whoami(port).await?;
        check_websocket_echo(port).await?;
        check_event_stream(port).await
    })
    .await;
    panel::clear(panel_addr);
    result
}

/// Answers after three seconds, like a backup or a restore of the panel that takes longer than
/// the request timeout of the proxy.
async fn slow() -> &'static str {
    tokio::time::sleep(Duration::from_secs(3)).await;
    "done"
}

/// The panel is part of this process, and its long jobs carry limits of their own: a request
/// to it must get the answer of the panel, not a gateway timeout of the proxy after the
/// request timeout of the panel route, which the CLI and the WebUI would report as a failure
/// of a job that went on running.
#[tokio::test]
async fn a_slow_panel_answer_outlasts_the_request_timeout() -> anyhow::Result<()> {
    let panel_addr = alloc_tcp_port().await?.socket_addr();
    panel::install(panel_addr, Router::new().route("/slow", get(slow)));
    let result = ask_the_slow_panel(panel_addr).await;
    panel::clear(panel_addr);
    result
}

/// The same requirement for a worker process, which reaches the panel of the master over TCP
/// (`worker_mode = "workers"`): a download or a restore of a backup from S3 that lasts longer than
/// the request timeout gets the answer of the panel, not a gateway timeout.
#[tokio::test]
async fn a_slow_panel_of_the_master_outlasts_the_request_timeout() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let panel_addr = listener.local_addr()?;
    let router = Router::new().route("/slow", get(slow));
    let master = tokio::spawn(async move { axum::serve(listener, router).await });
    panel::announce(vec![panel_addr]);
    let result = ask_the_slow_panel(panel_addr).await;
    panel::announce(Vec::new());
    master.abort();
    result
}

/// Sends a request to `/slow` of the panel through a proxy with a request timeout of 1 second.
async fn ask_the_slow_panel(panel_addr: SocketAddr) -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let timeouts = r3v3rs3_api::upstream::UpstreamTimeouts {
        request: Duration::from_secs(1),
        ..Default::default()
    };
    let config = TestStorage::builder()
        .ports(vec![http_port_entry("slw-prt", &proxy_port)])
        .proxies(vec![http_proxy_entry(
            "slw-prx",
            "slw-prt",
            HttpProxy {
                vhosts: vec!["localhost".parse().unwrap()],
                routes: vec![http_route("/", &format!("http://{panel_addr}/"), None)],
                timeouts,
                ..Default::default()
            },
        )])
        .build();
    let port = proxy_port.socket_addr().port();
    common::with_server(config, |_| async move {
        let response = reqwest::get(format!("http://localhost:{port}/slow")).await?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.text().await?, "done");
        Ok(())
    })
    .await
}

/// Connects as soon as the starting server listens, sends one request and returns the status line.
async fn first_answer(port: &common::TestPort) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut client = loop {
        match tokio::net::TcpStream::connect(port.socket_addr()).await {
            Ok(client) => break client,
            Err(err) if tokio::time::Instant::now() > deadline => return Err(err.into()),
            Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    };
    client
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut answer = String::new();
    client.read_to_string(&mut answer).await?;
    Ok(answer.lines().next().unwrap_or_default().to_string())
}

/// The requirement: a server that accepts a connection answers its request. After an upgrade the
/// new process accepts the connections of the inherited port at once, so a request for the panel
/// that comes before the admin API is ready must wait for it, not get a 502.
#[tokio::test]
async fn the_first_request_of_a_starting_server_reaches_the_panel() -> anyhow::Result<()> {
    let panel = alloc_tcp_port().await?.socket_addr();
    let port = alloc_tcp_port().await?;
    let dir = ServerDir::new("panel-start", &AppConfig::default()).await?;
    dir.save_http_proxy(&port, panel_proxy("http", panel))
        .await?;
    let _process = ServerProcess::start(&dir.0, panel, false)?;
    assert_eq!(first_answer(&port).await?, "HTTP/1.1 200 OK");
    Ok(())
}

/// Checks that the panel gets the `Host` of the client and the connection as the proxy saw it:
/// the address of the peer, the client address header as the client sent it (the panel decides
/// with its own trusted proxy list whether to believe it), and a plain HTTP connection that is
/// not secure, whatever `X-Forwarded-Proto` the client sent.
async fn check_whoami(port: u16) -> anyhow::Result<()> {
    let whoami = reqwest::Client::new()
        .get(format!("http://localhost:{port}/whoami"))
        .header("x-forwarded-for", "203.0.113.9")
        .header("forwarded", "for=203.0.113.9;proto=https")
        .header("x-forwarded-proto", "https")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert_eq!(
        whoami,
        format!(
            "127.0.0.1 localhost:{port} 127.0.0.1 127.0.0.1 forwarded=203.0.113.9 secure=false"
        )
    );
    Ok(())
}

/// Checks that a WebSocket message comes back from the panel through the proxy.
async fn check_websocket_echo(port: u16) -> anyhow::Result<()> {
    let url = Uri::try_from(format!("ws://localhost:{port}/ws"))?;
    let (mut socket, _) = connect_async(url).await?;
    socket.send(Message::Text("over the proxy".into())).await?;
    let echoed = socket
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("the socket closed"))??;
    assert_eq!(echoed.into_text()?.as_str(), "over the proxy");
    Ok(())
}

/// Checks that the first event of an open event stream arrives through the proxy.
async fn check_event_stream(port: u16) -> anyhow::Result<()> {
    let mut events = reqwest::get(format!("http://localhost:{port}/events"))
        .await?
        .error_for_status()?
        .bytes_stream();
    let first = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await?
        .ok_or_else(|| anyhow::anyhow!("the event stream ended"))??;
    assert!(
        String::from_utf8_lossy(&first).contains("data: ready"),
        "the first event must arrive while the stream stays open"
    );
    Ok(())
}
