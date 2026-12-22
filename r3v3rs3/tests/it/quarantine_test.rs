use r3v3rs3::server::ServerChannels;
use r3v3rs3::server::rpc::quarantine::{GetQuarantinedList, QuarantineIp};
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::{client_ip::ClientIpConfig, policy::IpFilter, proxy::HttpProxy};

use crate::common;
use common::{
    TestPort, TestStorage, alloc_tcp_port, call, http_port_entry, http_proxy_entry, http_route,
    with_server,
};

/// The client address that every request names through the trusted `X-Forwarded-For` header.
const CLIENT: &str = "203.0.113.160";

/// The default number of violations that quarantines an address.
const VIOLATIONS: usize = 5;

/// A proxy that trusts loopback as a proxy, serves `/` from the upstream server and refuses
/// `/private` for the documentation network with its own IP filter.
fn proxy(upstream: &str) -> anyhow::Result<HttpProxy> {
    let deny = IpFilter {
        deny: vec!["203.0.113.0/24".parse()?],
        ..Default::default()
    };
    Ok(HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![
            http_route("/private", upstream, Some(deny)),
            http_route("/", upstream, None),
        ],
        client_ip: ClientIpConfig {
            trust_cdn: false,
            trusted_proxies: vec!["127.0.0.0/8".parse()?, "::1/128".parse()?],
        },
        ..Default::default()
    })
}

/// Sends `count` requests for `path` from [`CLIENT`] and returns the last status.
async fn send_many(port: &TestPort, path: &str, count: usize) -> anyhow::Result<u16> {
    let client = reqwest::Client::new();
    let mut status = 0;
    for _ in 0..count {
        let resp = client
            .get(port.http_url(path))
            .header("x-forwarded-for", CLIENT)
            .send()
            .await?;
        status = resp.status().as_u16();
    }
    Ok(status)
}

/// Runs a server with [`proxy`] in front of an upstream that answers `/login` with 403 and
/// `/` with 200, then runs `check`.
async fn with_proxy<F, O>(check: F) -> anyhow::Result<()>
where
    F: FnOnce(TestPort, ServerChannels) -> O,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    with_config(AppConfig::default(), check).await
}

/// [`with_proxy`] with the server configuration.
async fn with_config<F, O>(app: AppConfig, check: F) -> anyhow::Result<()>
where
    F: FnOnce(TestPort, ServerChannels) -> O,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let port = alloc_tcp_port().await?;
    let mut server = mockito::Server::new_async().await;
    let _login = server
        .mock("GET", "/login")
        .with_status(403)
        .expect_at_least(1)
        .create_async()
        .await;
    let _home = server.mock("GET", "/").create_async().await;
    let config = TestStorage::builder()
        .config(app)
        .ports(vec![http_port_entry("http", &port)])
        .proxies(vec![http_proxy_entry(
            "qrn-test",
            "http",
            proxy(&server.url())?,
        )])
        .build();
    with_server(config, |channels| check(port, channels)).await
}

/// A server configuration whose quarantine never blocks [`CLIENT`].
fn allowing_the_client() -> anyhow::Result<AppConfig> {
    let mut app = AppConfig::default();
    app.auto_quarantine.allowed_ips = vec![format!("{CLIENT}/32").parse()?];
    Ok(app)
}

#[tokio::test]
async fn forbidden_responses_of_the_upstream_never_quarantine() -> anyhow::Result<()> {
    with_proxy(|port, _| async move {
        assert_eq!(send_many(&port, "/login", VIOLATIONS * 2).await?, 403);
        assert_eq!(send_many(&port, "/", 1).await?, 200);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn forbidden_responses_of_r3v3rs3_quarantine() -> anyhow::Result<()> {
    with_proxy(|port, _| async move {
        assert_eq!(send_many(&port, "/private", VIOLATIONS).await?, 403);
        assert!(
            send_many(&port, "/", 1).await.is_err(),
            "the quarantine drops the connection"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_allowed_address_is_never_quarantined() -> anyhow::Result<()> {
    with_config(allowing_the_client()?, |port, _| async move {
        assert_eq!(send_many(&port, "/private", VIOLATIONS * 2).await?, 403);
        // A scanner path reaches the upstream, which has no mock for it and answers 501.
        assert_eq!(send_many(&port, "/.env", 1).await?, 501);
        assert_eq!(send_many(&port, "/", 1).await?, 200);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_allowed_address_cannot_be_quarantined_by_hand() -> anyhow::Result<()> {
    with_config(allowing_the_client()?, |_, mut channels| async move {
        let request = QuarantineIp {
            ip: CLIENT.parse()?,
            reason: "manual".into(),
            duration_seconds: 60,
        };
        let result = call(&mut channels, request).await?;
        assert!(matches!(result, Err(Error::QuarantineAllowedIp { ip }) if ip == CLIENT));
        Ok(())
    })
    .await
}

/// Whether the quarantine list of the server names [`CLIENT`].
async fn lists_the_client(channels: &mut ServerChannels) -> anyhow::Result<bool> {
    let list = call(channels, GetQuarantinedList).await??;
    Ok(list.iter().any(|entry| entry.ip.to_string() == CLIENT))
}

/// The requirement: the duration of a manual quarantine is a value of an account with Edit
/// permission, and the call runs inside the server loop, so no duration may stop the server.
/// A duration beyond the range of the clock is a ban without an end: the address stays
/// quarantined, and the server keeps answering the proxy and the RPC methods.
#[tokio::test]
async fn a_manual_quarantine_beyond_the_clock_keeps_the_server_running() -> anyhow::Result<()> {
    with_proxy(|port, mut channels| async move {
        let request = QuarantineIp {
            ip: CLIENT.parse()?,
            reason: "manual".into(),
            duration_seconds: u64::MAX,
        };
        let entry = call(&mut channels, request).await??;
        assert!(entry.banned_until > entry.banned_at, "{entry:?}");
        assert!(
            send_many(&port, "/", 1).await.is_err(),
            "the quarantine drops the connection"
        );
        assert!(lists_the_client(&mut channels).await?);
        Ok(())
    })
    .await
}

/// The requirement: the ban duration of the automatic quarantine is a setting of the server,
/// and the ban starts inside the request of a client. A duration beyond the range of the clock
/// still answers the request that crossed the threshold and quarantines the address.
#[tokio::test]
async fn an_automatic_quarantine_beyond_the_clock_bans_the_address() -> anyhow::Result<()> {
    let mut app = AppConfig::default();
    app.auto_quarantine.ban_duration_seconds = u64::MAX;
    with_config(app, |port, mut channels| async move {
        assert_eq!(send_many(&port, "/private", VIOLATIONS).await?, 403);
        assert!(
            send_many(&port, "/", 1).await.is_err(),
            "the quarantine drops the connection"
        );
        assert!(lists_the_client(&mut channels).await?);
        Ok(())
    })
    .await
}
