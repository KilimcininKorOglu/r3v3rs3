//! The local control socket releases a quarantined address without a panel session.

use anyhow::Context as _;
use r3v3rs3::admin::control::{request_unblock, socket_path};
use r3v3rs3::admin::start_admin;
use r3v3rs3::config::new_appinfo;
use r3v3rs3::log::DatabaseLayer;
use r3v3rs3::security::ban::SharedIpBans;
use r3v3rs3::server::ServerChannels;
use r3v3rs3::server::rpc::auth::GetLoginAttempts;
use r3v3rs3::server::rpc::quarantine::QuarantineIp;
use r3v3rs3_api::app::{AdminConfig, AppConfig};
use r3v3rs3_api::auth::BannedIpEntry;
use reqwest::header::{COOKIE, HeaderMap, ORIGIN, SET_COOKIE};
use reqwest::{Client, Response, StatusCode};
use serde_json::json;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, alloc_tcp_port, call, with_server};

const BLOCKED: &str = "203.0.113.90";
const BANNED_ON_A_SITE: &str = "203.0.113.91";

/// The time after which the request rate limit of the sign-in allows one more request.
const GOVERNOR_REPLENISH: Duration = Duration::from_millis(4500);

/// A short directory: the path of a Unix socket has a limit of about 100 bytes.
fn short_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/r3c-{}", std::process::id()))
}

/// Waits until the admin API opened the socket.
async fn wait_for_socket(path: &Path) -> anyhow::Result<()> {
    for _ in 0..50 {
        if path.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("{} did not appear", path.display())
}

/// Sends a raw request line and returns the answer line.
async fn raw_request(path: &Path, line: &str) -> anyhow::Result<String> {
    let stream = tokio::net::UnixStream::connect(path).await?;
    let (read, mut write) = stream.into_split();
    write.write_all(format!("{line}\n").as_bytes()).await?;
    let mut answer = String::new();
    BufReader::new(read).read_line(&mut answer).await?;
    Ok(answer.trim().to_string())
}

/// Checks the answers of the socket for a quarantined address.
async fn check_unblock(dir: &Path) -> anyhow::Result<()> {
    let path = socket_path(dir);
    wait_for_socket(&path).await?;
    let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "only the owner may connect");
    let ip: IpAddr = BLOCKED.parse()?;
    assert_eq!(
        request_unblock(dir, ip).await?,
        "quarantine=true login_ban=false"
    );
    assert_eq!(
        request_unblock(dir, ip).await?,
        "quarantine=false login_ban=false",
        "the first request released the address"
    );
    let answer = raw_request(&path, "unblock example.com").await?;
    assert_eq!(answer, "error invalid IP address: example.com");
    Ok(())
}

/// Signs in to the panel from the loopback address.
async fn login(addr: SocketAddr, password: &str) -> anyhow::Result<Response> {
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&json!({"username": "admin", "method": "password", "password": password}))
        .send()
        .await?;
    Ok(response)
}

/// An owner who is locked out by failed sign-ins gets back in with `unblock` on the server.
/// Returns the session cookie of the sign-in.
async fn check_unblock_after_failed_sign_ins(
    dir: &Path,
    addr: SocketAddr,
) -> anyhow::Result<String> {
    let wrong = login(addr, "wrong").await?;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let blocked = login(addr, "secret").await?;
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        request_unblock(dir, addr.ip()).await?,
        "quarantine=false login_ban=true"
    );
    // The request rate limit of the sign-in is separate from the failed sign-ins.
    tokio::time::sleep(GOVERNOR_REPLENISH).await;
    let signed_in = login(addr, "secret").await?;
    assert_eq!(signed_in.status(), StatusCode::OK);
    let cookie = signed_in
        .headers()
        .get(SET_COOKIE)
        .context("the sign-in sets no session cookie")?
        .to_str()?;
    let pair = cookie.split(';').next().unwrap_or_default();
    Ok(pair.to_string())
}

/// Fails as many sign-ins of the address as its ban needs, as a sign-in page of a proxy does.
fn ban(bans: &SharedIpBans, ip: IpAddr, config: &AdminConfig) {
    for _ in 0..5 {
        bans.record_failure(ip, config, Instant::now());
    }
    assert!(
        bans.check_banned(&ip, Instant::now()).is_err(),
        "five failures ban the address"
    );
}

/// The addresses that the admin API lists as banned.
async fn listed_bans(client: &Client, url: &str) -> anyhow::Result<Vec<IpAddr>> {
    let response = client.get(url).send().await?.error_for_status()?;
    let entries: Vec<BannedIpEntry> = response.json().await?;
    Ok(entries.into_iter().map(|entry| entry.ip).collect())
}

/// A client of the admin API with the session of the cookie.
fn panel_client(addr: SocketAddr, cookie: &str) -> anyhow::Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(COOKIE, cookie.parse()?);
    headers.insert(ORIGIN, format!("http://{addr}").parse()?);
    Ok(Client::builder().default_headers(headers).build()?)
}

/// An administrator sees and lifts a ban that the sign-in page of a proxied site set. Otherwise
/// `unban_ip` and `unblock` report success while the client stays locked out of the site.
async fn check_release_of_a_site_ban(
    dir: &Path,
    addr: SocketAddr,
    cookie: &str,
    bans: &SharedIpBans,
    config: &AdminConfig,
) -> anyhow::Result<()> {
    let ip: IpAddr = BANNED_ON_A_SITE.parse()?;
    let url = format!("http://{addr}/api/banned-ips");
    let client = panel_client(addr, cookie)?;

    ban(bans, ip, config);
    assert_eq!(listed_bans(&client, &url).await?, [ip]);
    let lifted = client.delete(format!("{url}/{ip}")).send().await?;
    assert_eq!(lifted.status(), StatusCode::OK);
    bans.check_banned(&ip, Instant::now())?;
    assert!(listed_bans(&client, &url).await?.is_empty());

    ban(bans, ip, config);
    assert_eq!(
        request_unblock(dir, ip).await?,
        "quarantine=false login_ban=true"
    );
    bans.check_banned(&ip, Instant::now())?;
    Ok(())
}

async fn quarantine_blocked(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let quarantine = QuarantineIp {
        ip: BLOCKED.parse()?,
        reason: "manual".into(),
        duration_seconds: 600,
    };
    call(channels, quarantine).await??;
    Ok(())
}

/// Creates the directory of the server with its log database.
async fn server_dir() -> anyhow::Result<PathBuf> {
    let dir = short_dir();
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    Ok(dir)
}

#[tokio::test]
async fn the_control_socket_releases_a_quarantined_address() -> anyhow::Result<()> {
    let dir = server_dir().await?;
    let addr = alloc_tcp_port().await?.socket_addr();
    let app_info = new_appinfo(&dir, &dir);
    let socket_dir = dir.clone();
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 1;
    let admin = config.admin.clone();
    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .build();
    with_server(storage, |mut channels| async move {
        quarantine_blocked(&mut channels).await?;
        // The bans of the proxies: the sign-in pages of the sites use the same object.
        let (_, bans) = call(&mut channels, GetLoginAttempts).await??;
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        check_unblock(&socket_dir).await?;
        let cookie = check_unblock_after_failed_sign_ins(&socket_dir, addr).await?;
        check_release_of_a_site_ban(&socket_dir, addr, &cookie, &bans, &admin).await
    })
    .await?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
