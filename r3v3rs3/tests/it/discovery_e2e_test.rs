//! Service discovery against real services: etcd from
//! `tests/discovery/docker-compose.yml`, and the local Docker engine.
//!
//! `make test-discovery-e2e` starts the containers, runs the tests and removes them. The Docker
//! test needs a host that reaches the container addresses, for example Linux or OrbStack.

use axum::{Router, routing::get};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use r3v3rs3::server::ServerChannels;
use r3v3rs3::server::rpc::config::SetConfig;
use r3v3rs3::server::rpc::discovery::GetDiscoveryStatus;
use r3v3rs3_api::{
    app::AppConfig,
    discovery::{DiscoveryProvider, DiscoveryState},
    port::PortEntry,
};
use serde_json::json;
use std::net::Ipv4Addr;
use std::process::Command;
use std::time::Duration;

use crate::common;
use common::e2e::{ETCD, ETCD_PASSWORD, etcd_post, etcd_token};
use common::{
    TestStorage, alloc_tcp_port, call, http_port_entry, wait_for_host_body, wait_for_host_status,
    with_server,
};

const WHOAMI: &str = "r3v3rs3-e2e-whoami";
/// The copy of the image in the mirror of this repository, so the test stays below the pull
/// limit of Docker Hub.
const WHOAMI_IMAGE: &str = "ghcr.io/kilimcininkoroglu/r3v3rs3/whoami:v1.10.3";

/// Serves `body` on the IPv4 address and returns the port.
async fn serve_ipv4(ip: Ipv4Addr, body: &'static str) -> anyhow::Result<u16> {
    let listener = tokio::net::TcpListener::bind((ip, 0)).await?;
    let port = listener.local_addr()?.port();
    let app = Router::new().route("/", get(move || async move { body }));
    tokio::spawn(std::future::IntoFuture::into_future(axum::serve(
        listener, app,
    )));
    Ok(port)
}

/// A proxy port with the name `web`, and its URL.
async fn web_port() -> anyhow::Result<(PortEntry, String)> {
    let proxy_port = alloc_tcp_port().await?;
    let mut port = http_port_entry("web", &proxy_port);
    port.port.name = "web".into();
    Ok((port, proxy_port.http_url("/").to_string()))
}

/// Waits until the provider runs with `proxies` proxies. A real service needs more time than a
/// mock, so the wait is longer than `wait_for_discovery`.
async fn wait_for_proxies(
    channels: &mut ServerChannels,
    provider: DiscoveryProvider,
    proxies: usize,
) -> anyhow::Result<()> {
    let mut statuses = Vec::new();
    for _ in 0..600 {
        statuses = call(channels, GetDiscoveryStatus).await??;
        let running = statuses.iter().any(|status| {
            status.provider == provider
                && status.state == DiscoveryState::Running
                && status.proxies == proxies
        });
        if running {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("{provider} did not add {proxies} proxies: {statuses:?}")
}

async fn etcd_put(token: &str, key: &str, value: &str) -> anyhow::Result<()> {
    let body = json!({"key": BASE64_STANDARD.encode(key), "value": BASE64_STANDARD.encode(value)});
    etcd_post("/v3/kv/put", body, Some(token)).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "needs the discovery containers, run it with make test-discovery-e2e"]
async fn etcd_keys_define_proxies_that_follow_changes() -> anyhow::Result<()> {
    let first = serve_local_url("first").await?;
    let second = serve_local_url("second").await?;
    let token = etcd_token().await?;
    etcd_put(&token, "r3v3rs3/http/etcd/ports", "web").await?;
    etcd_put(&token, "r3v3rs3/http/etcd/vhosts", "etcd.e2e.test").await?;
    etcd_put(&token, ETCD_URL_KEY, &first).await?;

    let (port, url) = web_port().await?;
    let mut config = AppConfig::default();
    config.discovery.etcd.enabled = true;
    config.discovery.etcd.endpoints = vec![ETCD.into()];
    config.discovery.etcd.username = "root".into();
    config.discovery.etcd.password = Some(ETCD_PASSWORD.into());
    let storage = TestStorage::builder().ports(vec![port]).build();
    with_server(storage, |channels| {
        check_etcd_proxy(channels, config, url, token, second)
    })
    .await
}

/// The etcd key of the upstream URL of the first server of the first route.
const ETCD_URL_KEY: &str = "r3v3rs3/http/etcd/routes/0/servers/0/url";

/// Serves `body` on 127.0.0.1 and returns its URL.
async fn serve_local_url(body: &'static str) -> anyhow::Result<String> {
    Ok(format!(
        "http://127.0.0.1:{}/",
        serve_ipv4(Ipv4Addr::LOCALHOST, body).await?
    ))
}

/// Checks that the etcd proxy serves the first upstream, then follows the changed URL key to
/// the second upstream.
async fn check_etcd_proxy(
    mut channels: ServerChannels,
    config: AppConfig,
    url: String,
    token: String,
    second: String,
) -> anyhow::Result<()> {
    call(&mut channels, SetConfig { config }).await??;
    wait_for_proxies(&mut channels, DiscoveryProvider::Etcd, 1).await?;
    wait_for_host_body(&url, "etcd.e2e.test", "first").await?;

    // The watch stream reports the changed key.
    etcd_put(&token, ETCD_URL_KEY, &second).await?;
    wait_for_host_body(&url, "etcd.e2e.test", "second").await
}

fn docker(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("docker").args(args).output()?;
    anyhow::ensure!(
        output.status.success(),
        "docker {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[tokio::test]
#[ignore = "needs the discovery containers, run it with make test-discovery-e2e"]
async fn docker_labels_of_a_running_container_define_a_proxy() -> anyhow::Result<()> {
    let hostname = start_whoami()?;

    let (port, url) = web_port().await?;
    let mut config = AppConfig::default();
    config.discovery.docker.enabled = true;
    config.discovery.docker.endpoint = "unix:///var/run/docker.sock".into();
    let storage = TestStorage::builder().ports(vec![port]).build();
    let result = with_server(storage, |channels| {
        check_docker_proxy(channels, config, url, hostname)
    })
    .await;
    docker(&["rm", "-f", WHOAMI])?;
    result
}

/// Starts the labeled whoami container after it removes a container left by an earlier run, and
/// returns the hostname of the container.
fn start_whoami() -> anyhow::Result<String> {
    // `rm -f` also succeeds without the container, so a failed earlier run does not break this run.
    docker(&["rm", "-f", WHOAMI])?;
    docker(&[
        "run",
        "-d",
        "--name",
        WHOAMI,
        "--label",
        "r3v3rs3.enable=true",
        "--label",
        "r3v3rs3.http.whoami.ports=web",
        "--label",
        "r3v3rs3.http.whoami.vhosts=docker.e2e.test",
        "--label",
        "r3v3rs3.http.whoami.port=80",
        WHOAMI_IMAGE,
    ])?;
    docker(&["inspect", "-f", "{{.Config.Hostname}}", WHOAMI])
}

/// Checks that the container label proxy reaches whoami and that removing the container removes
/// the proxy.
async fn check_docker_proxy(
    mut channels: ServerChannels,
    config: AppConfig,
    url: String,
    hostname: String,
) -> anyhow::Result<()> {
    call(&mut channels, SetConfig { config }).await??;
    wait_for_proxies(&mut channels, DiscoveryProvider::Docker, 1).await?;
    let body = wait_for_host_status(&url, Some("docker.e2e.test"), 200).await?;
    // whoami answers with its own hostname, so only the labeled container gives this line.
    let line = format!("Hostname: {hostname}");
    assert!(body.lines().any(|l| l == line), "{body}");

    // The removed container removes its proxy.
    docker(&["rm", "-f", WHOAMI])?;
    wait_for_host_status(&url, Some("docker.e2e.test"), 502).await?;
    wait_for_proxies(&mut channels, DiscoveryProvider::Docker, 0).await
}
