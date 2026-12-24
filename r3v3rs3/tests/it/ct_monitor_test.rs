use r3v3rs3::admin::start_admin;
use r3v3rs3::config::new_appinfo;
use r3v3rs3::log::DatabaseLayer;
use r3v3rs3::server::Server;
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::ct::{
    CtAlertStatus, CtLogEntry, CtMonitorConfig, CtMonitorStatus, DismissCtAlertRequest,
    UpdateCtConfigRequest,
};
use reqwest::header::{CONTENT_TYPE, COOKIE};
use reqwest::{Client, StatusCode};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, admin_session_cookie, alloc_tcp_port, wait_for_listener, wait_until};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> anyhow::Result<Self> {
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let path = std::env::temp_dir().join(format!("r3v3rs3-{name}-{unique}"));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn with_admin<F, O>(dir: &Path, func: F) -> anyhow::Result<()>
where
    F: FnOnce(SocketAddr) -> O,
    O: Future<Output = anyhow::Result<()>>,
{
    let storage = TestStorage::builder()
        .account("admin", "secret", Role::Admin, None)
        .build();
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let addr = alloc_tcp_port().await?.socket_addr();
    let (server, channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    tokio::spawn(start_admin(
        new_appinfo(dir, dir),
        addr,
        channels.command,
        channels.callback,
        channels.event.clone(),
        channels.accounts.clone(),
    ));
    wait_for_listener(addr).await?;
    let result = func(addr).await;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    result
}

#[tokio::test]
async fn test_ct_config_and_status() -> anyhow::Result<()> {
    let dir = TempDir::new("ct-config")?;
    with_admin(&dir.0, |addr| async move {
        let client = Client::new();
        let cookie = admin_session_cookie(addr).await?;

        // 1. Get initial CT config
        let res = client
            .get(format!("http://{addr}/api/certs/ct/config"))
            .header(COOKIE, cookie.clone())
            .send()
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let config: CtMonitorConfig = res.json().await?;
        assert!(config.enabled);

        // 2. Update CT config
        let update_req = UpdateCtConfigRequest {
            config: CtMonitorConfig {
                enabled: true,
                check_interval_secs: 7200,
                monitored_domains: vec!["example.com".to_string(), "mycorp.net".to_string()],
                auto_discover_domains: false,
                allowed_issuers: vec!["Let's Encrypt".to_string(), "DigiCert".to_string()],
                alert_on_unknown_issuer: true,
                ct_api_url: None,
            },
        };

        let res = client
            .put(format!("http://{addr}/api/certs/ct/config"))
            .header(COOKIE, cookie.clone())
            .header(CONTENT_TYPE, "application/json")
            .json(&update_req)
            .send()
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let updated: CtMonitorConfig = res.json().await?;
        assert_eq!(updated.check_interval_secs, 7200);
        assert_eq!(updated.monitored_domains.len(), 2);

        // 3. Get status
        let res = client
            .get(format!("http://{addr}/api/certs/ct/status"))
            .header(COOKIE, cookie.clone())
            .send()
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let status: CtMonitorStatus = res.json().await?;
        assert!(status.enabled);
        assert_eq!(status.monitored_domains.len(), 2);

        Ok(())
    })
    .await
}

#[tokio::test]
async fn test_ct_check_and_dismiss_flow() -> anyhow::Result<()> {
    r3v3rs3_api::ct::allow_local_ct_urls_for_tests();
    let dir = TempDir::new("ct-flow")?;

    // Start mock CT API server with mockito
    let mut mock_server = mockito::Server::new_async().await;
    let mock_body = serde_json::json!([
        {
            "id": 1001,
            "issuer_name": "C=US, O=Let's Encrypt, CN=R3",
            "common_name": "example.com",
            "name_value": "example.com\nwww.example.com",
            "serial_number": "03deadbeef01",
            "entry_timestamp": "2024-01-01T00:00:00",
            "not_before": "2024-01-01T00:00:00",
            "not_after": "2024-04-01T00:00:00"
        },
        {
            "id": 1002,
            "issuer_name": "C=CN, O=Untrusted Rogue CA, CN=Evil Root",
            "common_name": "example.com",
            "name_value": "example.com",
            "serial_number": "04deadbeef02",
            "entry_timestamp": "2024-01-02T00:00:00",
            "not_before": "2024-01-02T00:00:00",
            "not_after": "2024-04-02T00:00:00"
        }
    ]);

    let _mock = mock_server
        .mock("GET", "/?q=example.com&output=json")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(mock_body.to_string())
        .create_async()
        .await;

    let mock_url = mock_server.url();

    with_admin(&dir.0, |addr| async move {
        let client = Client::new();
        let cookie = admin_session_cookie(addr).await?;
        let addr_str = addr.to_string();

        configure_and_trigger(&client, &addr_str, &cookie, &mock_url).await?;
        verify_and_dismiss_rogue(&client, &addr_str, &cookie).await?;

        let res = client
            .get(format!("http://{addr_str}/api/certs/ct/status"))
            .header(COOKIE, cookie)
            .send()
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let status: CtMonitorStatus = res.json().await?;
        assert_eq!(status.active_rogue_alerts_count, 0);

        Ok(())
    })
    .await
}

/// A CT log that holds every query until the test releases it.
struct HeldLog {
    url: String,
    queries: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
}

impl HeldLog {
    async fn start() -> anyhow::Result<Self> {
        r3v3rs3_api::ct::allow_local_ct_urls_for_tests();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let log = Self {
            url: format!("http://{}/?q={{domain}}", listener.local_addr()?),
            queries: Arc::default(),
            release: Arc::new(Semaphore::new(0)),
        };
        let (queries, release) = (log.queries.clone(), log.release.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer_when_released(
                    stream,
                    queries.clone(),
                    release.clone(),
                ));
            }
        });
        Ok(log)
    }

    fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }

    /// Lets every held and later query answer.
    fn release(&self) {
        self.release.add_permits(100);
    }
}

/// Answers one query with an empty log after the release. A caller that left closes the
/// connection, so a failed write is no error here.
async fn answer_when_released(
    mut stream: TcpStream,
    queries: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
) -> anyhow::Result<()> {
    let mut request = [0u8; 1024];
    anyhow::ensure!(stream.read(&mut request).await? > 0, "no query arrived");
    queries.fetch_add(1, Ordering::SeqCst);
    release.acquire().await?.forget();
    let answer = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]";
    stream.write_all(answer.as_bytes()).await?;
    Ok(())
}

/// The CT part of the admin API, as the signed-in administrator.
#[derive(Clone)]
struct CtApi {
    client: Client,
    base: String,
    cookie: String,
}

impl CtApi {
    /// Signs in and makes `log` the CT log of the monitor.
    async fn start(addr: SocketAddr, log: &HeldLog, domains: &[&str]) -> anyhow::Result<Self> {
        let api = Self {
            // A check that waits for the held log must fail the test, not hang it.
            client: Client::builder().timeout(Duration::from_secs(10)).build()?,
            base: format!("http://{addr}/api/certs/ct"),
            cookie: admin_session_cookie(addr).await?,
        };
        let config = CtMonitorConfig {
            monitored_domains: domains.iter().map(|domain| domain.to_string()).collect(),
            auto_discover_domains: false,
            ct_api_url: Some(log.url.clone()),
            ..Default::default()
        };
        let res = api
            .client
            .put(format!("{}/config", api.base))
            .header(COOKIE, &api.cookie)
            .json(&UpdateCtConfigRequest { config })
            .send()
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        Ok(api)
    }

    async fn check(&self) -> reqwest::Result<StatusCode> {
        let url = format!("{}/check?domain=example.com", self.base);
        let request = self.client.post(url).header(COOKIE, &self.cookie);
        Ok(request.send().await?.status())
    }

    /// Starts a check in a task and returns when its first query is at `log`.
    async fn start_check(
        &self,
        log: &HeldLog,
    ) -> anyhow::Result<JoinHandle<reqwest::Result<StatusCode>>> {
        let api = self.clone();
        let check = tokio::spawn(async move { api.check().await });
        wait_until(|| async { Ok(log.queries() == 1) }, "the check never ran").await?;
        Ok(check)
    }

    async fn status(&self) -> anyhow::Result<CtMonitorStatus> {
        let request = self.client.get(format!("{}/status", self.base));
        Ok(request
            .header(COOKIE, &self.cookie)
            .send()
            .await?
            .json()
            .await?)
    }

    async fn is_checking(&self) -> anyhow::Result<bool> {
        Ok(self.status().await?.last_check_status == "checking")
    }
}

/// Source: overlapping checks multiply the queries against the public CT log and write the same
/// state, so only one check runs at a time. A request that conflicts with the current state gets
/// a 409 (RFC 9110 section 15.5.10).
#[tokio::test]
async fn a_second_ct_check_is_refused_while_one_runs() -> anyhow::Result<()> {
    let dir = TempDir::new("ct-single")?;
    let log = HeldLog::start().await?;
    with_admin(&dir.0, |addr| async move {
        let api = CtApi::start(addr, &log, &["example.com"]).await?;
        let first = api.start_check(&log).await?;

        assert_eq!(api.check().await?, StatusCode::CONFLICT);
        assert_eq!(log.queries(), 1);
        assert!(api.is_checking().await?);

        log.release();
        assert_eq!(first.await??, StatusCode::OK);
        assert!(!api.is_checking().await?);
        Ok(())
    })
    .await
}

/// Source: the scheduled monitor skips its checks while one runs. A caller that leaves in the
/// middle of a check must not leave the monitor in that state.
#[tokio::test]
async fn a_ct_check_whose_caller_left_does_not_block_the_next_one() -> anyhow::Result<()> {
    let dir = TempDir::new("ct-left")?;
    let log = HeldLog::start().await?;
    with_admin(&dir.0, |addr| async move {
        let api = CtApi::start(addr, &log, &["example.com"]).await?;
        let first = api.start_check(&log).await?;
        assert!(api.is_checking().await?);

        first.abort();
        assert!(first.await.is_err_and(|err| err.is_cancelled()));
        wait_until(
            || async { Ok(!api.is_checking().await?) },
            "the monitor still reports a check that nobody runs",
        )
        .await?;

        log.release();
        assert_eq!(api.check().await?, StatusCode::OK);
        Ok(())
    })
    .await
}

/// Source: a check of one domain says nothing about the other monitored domains, so it must not
/// take them off the status or move their next scheduled check.
#[tokio::test]
async fn a_ct_check_of_one_domain_keeps_the_schedule_of_all() -> anyhow::Result<()> {
    let dir = TempDir::new("ct-one")?;
    let log = HeldLog::start().await?;
    log.release();
    with_admin(&dir.0, |addr| async move {
        let api = CtApi::start(addr, &log, &["example.com", "example.org"]).await?;
        let before = api.status().await?;

        assert_eq!(api.check().await?, StatusCode::OK);

        let after = api.status().await?;
        assert_eq!(log.queries(), 1);
        assert_eq!(after.monitored_domains, ["example.com", "example.org"]);
        assert_eq!(after.next_check_at, before.next_check_at);
        Ok(())
    })
    .await
}

async fn configure_and_trigger(
    client: &Client,
    addr: &str,
    cookie: &str,
    mock_url: &str,
) -> anyhow::Result<()> {
    let update_req = UpdateCtConfigRequest {
        config: CtMonitorConfig {
            enabled: true,
            check_interval_secs: 3600,
            monitored_domains: vec!["example.com".to_string()],
            auto_discover_domains: false,
            allowed_issuers: vec!["Let's Encrypt".to_string()],
            alert_on_unknown_issuer: true,
            ct_api_url: Some(format!("{mock_url}/?q={{domain}}&output=json")),
        },
    };
    let res = client
        .put(format!("http://{addr}/api/certs/ct/config"))
        .header(COOKIE, cookie)
        .header(CONTENT_TYPE, "application/json")
        .json(&update_req)
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    let res = client
        .post(format!(
            "http://{addr}/api/certs/ct/check?domain=example.com"
        ))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let count: usize = res.json().await?;
    assert_eq!(count, 1, "Should discover exactly 1 rogue cert");
    Ok(())
}

async fn verify_and_dismiss_rogue(client: &Client, addr: &str, cookie: &str) -> anyhow::Result<()> {
    let res = client
        .get(format!("http://{addr}/api/certs/ct/entries"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let entries: Vec<CtLogEntry> = res.json().await?;
    assert_eq!(entries.len(), 2);
    let rogue = entries.iter().find(|e| e.id == "1002").unwrap();
    assert!(rogue.is_rogue);
    assert_eq!(rogue.status, CtAlertStatus::Investigating);

    let dismiss_req = DismissCtAlertRequest {
        id: "1002".to_string(),
        status: Some(CtAlertStatus::Dismissed),
    };
    let res = client
        .post(format!("http://{addr}/api/certs/ct/dismiss"))
        .header(COOKIE, cookie)
        .header(CONTENT_TYPE, "application/json")
        .json(&dismiss_req)
        .send()
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    Ok(())
}
