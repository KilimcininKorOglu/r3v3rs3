//! The download of the GeoIP database. Source of the expected behavior: a download from another
//! host can take minutes, and a reverse proxy keeps serving its ports and its admin API while it
//! waits. The refused accounts follow OWASP A01 (Broken Access Control).

use async_compression::tokio::write::GzipEncoder;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect, Response};
use futures::{StreamExt, stream};
use r3v3rs3::platform::Platform;
use r3v3rs3::server::rpc::auth::GetPlatform;
use r3v3rs3::server::rpc::config::SetConfig;
use r3v3rs3::server::rpc::geoip::RefreshGeoIpDatabase;
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3::{
    admin::start_admin, command::ServerCommand, config::new_appinfo, log::DatabaseLayer,
};
use r3v3rs3_api::app::{AppConfig, GeoIpConfig};
use r3v3rs3_api::auth::Role;
use r3v3rs3_api::policy::IpFilter;
use r3v3rs3_api::proxy::HttpProxy;
use reqwest::Method;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::{net::SocketAddr, time::Duration};
use tokio::{io::AsyncWriteExt, sync::Semaphore, sync::mpsc, task::JoinHandle};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use crate::worker_test::{Supervised, served, start_http_supervised};
use common::{
    TestPort, TestStorage, alloc_tcp_port, http_port_entry, http_proxy_entry, http_route,
    login_when_allowed, send, serve_http_upstream, wait_for_listener, wait_until, with_server,
};

const UPDATE: &str = "/api/security/geoip/update";
const STATUS: &str = "/api/security/geoip/status";
const CONFIG: &str = "/api/security/geoip/config";

/// The `suffix` parameter of the two files that an update downloads.
const ARCHIVE: &str = "tar.gz";
const CHECKSUM: &str = "tar.gz.sha256";

/// The longest time that the server may need for an answer while a download waits.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// The archive that the download server holds for one license key.
struct Download {
    archive: Vec<u8>,
    checksum: Mutex<String>,
    /// The archive requests that got an answer or wait for one.
    requests: AtomicUsize,
    /// An archive request waits for a permit, so a test decides when the download ends.
    gate: Semaphore,
    fault: Mutex<Option<Fault>>,
    /// The `Referer` header of each request that followed a redirect to the file storage.
    referers: Mutex<Vec<Option<HeaderValue>>>,
}

impl Download {
    async fn wait_for_request(&self) -> anyhow::Result<()> {
        wait_until(
            || async { Ok(self.requests.load(Ordering::SeqCst) == 1) },
            "the download did not start",
        )
        .await
    }
}

/// An answer other than the requested file.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The files are on a storage server, and the answer redirects there.
    Stored,
    /// The server redirects the request of this suffix to its own URL without end.
    Redirect(&'static str),
    /// The connection breaks in the body of the answer to the request of this suffix.
    BrokenBody(&'static str),
}

impl Fault {
    /// The answer to a request, or `None` for a request that gets its file.
    fn answer(self, suffix: &str, uri: &Uri) -> Option<Response> {
        match self {
            Self::Stored => {
                let target = format!("/storage?{}", uri.query().unwrap_or_default());
                Some(Redirect::temporary(&target).into_response())
            }
            Self::Redirect(failing) if failing == suffix => {
                Some(Redirect::temporary(&uri.to_string()).into_response())
            }
            Self::BrokenBody(failing) if failing == suffix => {
                let start = stream::iter([Ok("part")]);
                let body = start.chain(stream::once(break_connection()));
                Some(Body::from_stream(body).into_response())
            }
            _ => None,
        }
    }
}

/// Lets the server send the start of the answer first, so the client fails in the body.
async fn break_connection() -> std::io::Result<&'static str> {
    tokio::time::sleep(Duration::from_millis(100)).await;
    Err(std::io::Error::other("the connection broke"))
}

type Downloads = Arc<Mutex<HashMap<String, Arc<Download>>>>;

/// The download server of all tests. The download URL holds for the whole process, so each test
/// has its own license key. The server runs on its own thread, because the runtime of the test
/// that starts it ends before the other tests.
fn downloads() -> anyhow::Result<&'static Downloads> {
    static DOWNLOADS: OnceLock<Result<Downloads, String>> = OnceLock::new();
    DOWNLOADS
        .get_or_init(|| start_download_server().map_err(|err| format!("{err:#}")))
        .as_ref()
        .map_err(|err| anyhow::anyhow!("the download server did not start: {err}"))
}

fn start_download_server() -> anyhow::Result<Downloads> {
    let downloads = Downloads::default();
    let app = axum::Router::new()
        .route("/geoip_download", axum::routing::get(serve_download))
        .route("/storage", axum::routing::get(serve_storage))
        .with_state(downloads.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let url = format!("http://{}/geoip_download", listener.local_addr()?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::spawn(move || {
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            axum::serve(listener, app).await
        })
    });
    r3v3rs3::proxy::geoip::set_download_url_for_tests(url).map_err(anyhow::Error::msg)?;
    Ok(downloads)
}

async fn serve_download(
    State(downloads): State<Downloads>,
    Query(query): Query<HashMap<String, String>>,
    uri: Uri,
) -> Response {
    let download = query
        .get("license_key")
        .and_then(|key| downloads.lock().unwrap().get(key).cloned());
    let Some(download) = download else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let suffix = query.get("suffix").map_or("", String::as_str);
    let fault = *download.fault.lock().unwrap();
    if let Some(answer) = fault.and_then(|fault| fault.answer(suffix, &uri)) {
        return answer;
    }
    if suffix == ARCHIVE {
        download.requests.fetch_add(1, Ordering::SeqCst);
        download.gate.acquire().await.unwrap().forget();
        return download.archive.clone().into_response();
    }
    let checksum = download.checksum.lock().unwrap().clone();
    checksum.into_response()
}

/// The storage server that a redirected request reaches.
async fn serve_storage(
    State(downloads): State<Downloads>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let download = query
        .get("license_key")
        .and_then(|key| downloads.lock().unwrap().get(key).cloned());
    let Some(download) = download else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let referer = headers.get(header::REFERER).cloned();
    download.referers.lock().unwrap().push(referer);
    if query.get("suffix").is_some_and(|suffix| suffix == ARCHIVE) {
        return download.archive.clone().into_response();
    }
    let checksum = download.checksum.lock().unwrap().clone();
    checksum.into_response()
}

fn test_database() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/GeoIP2-Country-Test.mmdb")
}

/// A `tar.gz` archive with the test database, as MaxMind packs it.
async fn database_archive() -> anyhow::Result<Vec<u8>> {
    let database = std::fs::read(test_database())?;
    let mut header = tar::Header::new_gnu();
    header.set_size(database.len() as u64);
    header.set_mode(0o644);
    let mut archive = tar::Builder::new(Vec::new());
    archive.append_data(
        &mut header,
        "GeoLite2-Country_20260101/GeoLite2-Country.mmdb",
        &database[..],
    )?;
    let mut encoder = GzipEncoder::new(Vec::new());
    encoder.write_all(&archive.into_inner()?).await?;
    encoder.shutdown().await?;
    Ok(encoder.into_inner())
}

fn checksum_of(archive: &[u8]) -> String {
    format!(
        "{}  GeoLite2-Country_20260101.tar.gz\n",
        hex::encode(Sha256::digest(archive))
    )
}

struct Panel {
    addr: SocketAddr,
    /// The name of the test, of its admin account and of its license key.
    name: &'static str,
    /// The session of the admin account.
    cookie: String,
    download: Arc<Download>,
    dir: PathBuf,
    /// A proxied site.
    site: url::Url,
    command: mpsc::Sender<ServerCommand>,
}

/// Adds an archive that waits for a permit to the download server.
async fn add_download(license_key: &str) -> anyhow::Result<Arc<Download>> {
    let archive = database_archive().await?;
    let download = Arc::new(Download {
        checksum: Mutex::new(checksum_of(&archive)),
        archive,
        requests: AtomicUsize::new(0),
        gate: Semaphore::new(0),
        fault: Mutex::new(None),
        referers: Mutex::new(Vec::new()),
    });
    downloads()?
        .lock()
        .unwrap()
        .insert(license_key.to_string(), download.clone());
    Ok(download)
}

/// Creates the directory of a server with its log database.
async fn server_dir(name: &str) -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    Ok(dir)
}

/// The storage of a server with a proxied site and the accounts of the tests.
async fn panel_storage(
    name: &str,
    geoip: GeoIpConfig,
    port: &TestPort,
) -> anyhow::Result<TestStorage> {
    let site = axum::Router::new().route("/", axum::routing::get(|| async { "site" }));
    let upstream = serve_http_upstream(site).await?;
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse()?],
        routes: vec![http_route("/", upstream.as_str(), None)],
        ..Default::default()
    };
    Ok(TestStorage::builder()
        .config(AppConfig {
            geoip,
            ..Default::default()
        })
        .ports(vec![http_port_entry("http", port)])
        .proxies(vec![http_proxy_entry("site", "http", proxy)])
        .account(name, "secret", Role::Admin, None)
        .account("viewer", "secret", Role::Viewer, None)
        .account("scoped", "secret", Role::Editor, Some(BTreeSet::new()))
        .build())
}

/// Runs a server with a proxied site, the admin API and a download that waits for a permit.
/// `prepare` changes the directory of the database and the settings before the server starts.
async fn with_panel<P, F, O>(name: &'static str, prepare: P, func: F) -> anyhow::Result<()>
where
    P: FnOnce(&Path, &mut GeoIpConfig) -> anyhow::Result<()>,
    F: FnOnce(Panel) -> O + Send + 'static,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let download = add_download(name).await?;
    let dir = server_dir(name).await?;
    let mut geoip = GeoIpConfig {
        database: Some(dir.join("GeoLite2-Country.mmdb")),
        license_key: Some(name.to_string()),
        ..Default::default()
    };
    prepare(&dir, &mut geoip)?;
    let port = alloc_tcp_port().await?;
    let storage = panel_storage(name, geoip, &port).await?;
    run_panel(name, storage, &dir, port, download, func).await?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

async fn run_panel<F, O>(
    name: &'static str,
    storage: TestStorage,
    dir: &Path,
    port: TestPort,
    download: Arc<Download>,
    func: F,
) -> anyhow::Result<()>
where
    F: FnOnce(Panel) -> O + Send + 'static,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let addr = alloc_tcp_port().await?.socket_addr();
    let dir = dir.to_path_buf();
    let app_info = new_appinfo(&dir, &dir);
    with_server(storage, |channels| async move {
        let command = channels.command.clone();
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(addr).await?;
        wait_for_listener(port.socket_addr()).await?;
        let cookie = login_when_allowed(addr, name, "secret").await?;
        func(Panel {
            addr,
            name,
            cookie,
            download,
            dir,
            site: port.http_url("/"),
            command,
        })
        .await
    })
    .await
}

fn no_changes(_: &Path, _: &mut GeoIpConfig) -> anyhow::Result<()> {
    Ok(())
}

/// Puts a database in place, so the server starts with a loaded one.
fn with_database(dir: &Path, _: &mut GeoIpConfig) -> anyhow::Result<()> {
    std::fs::copy(test_database(), dir.join("GeoLite2-Country.mmdb"))?;
    Ok(())
}

impl Panel {
    async fn status(&self) -> anyhow::Result<Value> {
        let (code, body) = send(self.addr, Method::GET, STATUS, &self.cookie, None).await?;
        assert_eq!(code, 200, "{body}");
        Ok(serde_json::from_str(&body)?)
    }

    fn start_update(&self) -> JoinHandle<anyhow::Result<(u16, String)>> {
        let (addr, cookie) = (self.addr, self.cookie.clone());
        tokio::spawn(async move { send(addr, Method::POST, UPDATE, &cookie, None).await })
    }

    /// Waits for the answer of an update and checks its status code.
    async fn check_update(&self, expected: u16) -> anyhow::Result<()> {
        let (code, body) = self.start_update().await??;
        assert_eq!(code, expected, "{body}");
        Ok(())
    }

    fn requests(&self) -> usize {
        self.download.requests.load(Ordering::SeqCst)
    }

    async fn wait_for_download(&self) -> anyhow::Result<()> {
        self.download.wait_for_request().await
    }

    /// Lets the waiting download end, and every later one too.
    fn release_downloads(&self) {
        self.download.gate.add_permits(16);
    }

    /// Asks the admin API and a proxied site for an answer. Both need the server: the API calls a
    /// method of it, and the site needs a new connection.
    async fn check_the_server_answers(&self) -> anyhow::Result<()> {
        let answers = async {
            let status = self.status().await?;
            let site = reqwest::Client::new()
                .get(self.site.clone())
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            anyhow::Ok((status, site))
        };
        let (status, site) = tokio::time::timeout(ANSWER_LIMIT, answers)
            .await
            .map_err(|_| anyhow::anyhow!("the server gives no answer during the download"))??;
        assert_eq!(status["loaded"], false, "{status}");
        assert_eq!(site, "site");
        Ok(())
    }

    /// Counts the entries of an action in the audit log of the admin account.
    async fn audited(&self, action: &str) -> anyhow::Result<usize> {
        let path = format!("/api/audit?username={}&action={action}", self.name);
        let (code, body) = send(self.addr, Method::GET, &path, &self.cookie, None).await?;
        assert_eq!(code, 200, "{body}");
        Ok(serde_json::from_str::<Vec<Value>>(&body)?.len())
    }

    /// The audit log writes its entries in the background.
    async fn wait_for_audited(&self, action: &str, count: usize) -> anyhow::Result<()> {
        wait_until(
            || async { Ok(self.audited(action).await? == count) },
            "the audit log does not hold the entries",
        )
        .await
    }

    /// Checks that no update is in the audit log. A later change of the settings has its entry
    /// there first, so an entry of an earlier update would be there too.
    async fn check_no_update_is_audited(&self, database: &Path) -> anyhow::Result<()> {
        let body = json!({ "database": database });
        let (code, body) = send(self.addr, Method::PUT, CONFIG, &self.cookie, Some(body)).await?;
        assert_eq!(code, 200, "{body}");
        self.wait_for_audited("update_geoip_config", 1).await?;
        assert_eq!(self.audited("update_geoip_database").await?, 0);
        Ok(())
    }
}

#[tokio::test]
async fn the_server_answers_while_a_requested_database_downloads() -> anyhow::Result<()> {
    with_panel("geoip-requested", no_changes, |panel| async move {
        let update = panel.start_update();
        panel.wait_for_download().await?;
        panel.check_the_server_answers().await?;

        panel.release_downloads();
        let (code, body) = update.await??;
        assert_eq!(code, 200, "{body}");
        assert_eq!(serde_json::from_str::<Value>(&body)?["loaded"], true);
        assert_eq!(panel.status().await?["loaded"], true);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn the_server_answers_while_the_automatic_update_downloads() -> anyhow::Result<()> {
    let automatic = |_: &Path, config: &mut GeoIpConfig| {
        config.auto_update = true;
        Ok(())
    };
    with_panel("geoip-automatic", automatic, |panel| async move {
        panel.command.send(ServerCommand::CheckGeoIpUpdate).await?;
        panel.wait_for_download().await?;
        // A check that comes during the download starts no second one.
        panel.command.send(ServerCommand::CheckGeoIpUpdate).await?;
        panel.check_the_server_answers().await?;

        panel.release_downloads();
        wait_until(
            || async { Ok(panel.status().await?["loaded"] == true) },
            "the automatic update loaded no database",
        )
        .await?;
        assert_eq!(panel.requests(), 1);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn two_requests_at_once_download_one_database() -> anyhow::Result<()> {
    with_panel("geoip-twice", no_changes, |panel| async move {
        let first = panel.start_update();
        panel.wait_for_download().await?;
        let second = panel.start_update();
        // The answers to these requests show that the server took the second update before them.
        for _ in 0..20 {
            panel.check_the_server_answers().await?;
        }

        panel.release_downloads();
        for update in [first, second] {
            let (code, body) = update.await??;
            assert_eq!(code, 200, "{body}");
            assert_eq!(serde_json::from_str::<Value>(&body)?["loaded"], true);
        }
        assert_eq!(panel.requests(), 1);
        panel.wait_for_audited("update_geoip_database", 2).await
    })
    .await
}

/// An update whose client goes away still ends, so its change is in the audit log.
#[tokio::test]
async fn an_update_ends_after_its_client_went_away() -> anyhow::Result<()> {
    with_panel("geoip-gone", no_changes, |panel| async move {
        let update = panel.start_update();
        panel.wait_for_download().await?;
        update.abort();
        assert!(update.await.is_err_and(|err| err.is_cancelled()));

        panel.release_downloads();
        wait_until(
            || async { Ok(panel.status().await?["loaded"] == true) },
            "the update loaded no database",
        )
        .await?;
        panel.wait_for_audited("update_geoip_database", 1).await
    })
    .await
}

/// The running platform, without keeping it in memory.
async fn weak_platform(channels: &mut ServerChannels) -> anyhow::Result<Weak<Platform>> {
    let platform = common::call(channels, GetPlatform).await??;
    Ok(Arc::downgrade(platform.get()?))
}

async fn wait_until_dropped(platform: &Weak<Platform>) -> anyhow::Result<()> {
    wait_until(
        || async { Ok(platform.upgrade().is_none()) },
        "the download keeps the stopped platform",
    )
    .await
}

/// Turns the platform off during a download and waits until nothing holds the stopped one.
async fn turn_off_during_a_download(
    channels: &mut ServerChannels,
    mut config: AppConfig,
    download: &Download,
) -> anyhow::Result<()> {
    let stopped = weak_platform(channels).await?;
    let update = common::call(channels, RefreshGeoIpDatabase).await??;
    download.wait_for_request().await?;
    config.platform.enabled = false;
    common::call(channels, SetConfig { config }).await??;
    wait_until_dropped(&stopped).await?;
    download.gate.add_permits(1);
    assert!(update.await??.loaded);
    Ok(())
}

/// The requirement: a notification goes to the platform that runs when the event happens. A
/// download takes minutes, and one that keeps the platform of its start notifies a closed one.
#[tokio::test]
async fn a_download_does_not_keep_a_platform_that_was_turned_off() -> anyhow::Result<()> {
    let name = "geoip-platform";
    let download = add_download(name).await?;
    let dir = server_dir(name).await?;
    let mut config = AppConfig {
        geoip: GeoIpConfig {
            database: Some(dir.join("GeoLite2-Country.mmdb")),
            license_key: Some(name.to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    config.platform.enabled = true;
    let storage = TestStorage::builder().config(config.clone()).build();
    let (server, mut channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let server = tokio::spawn(server.start());
    let result = turn_off_during_a_download(&mut channels, config, &download).await;
    channels.shutdown();
    server.await??;
    std::fs::remove_dir_all(&dir)?;
    result
}

/// Starts a master without a database whose worker serves a proxy for clients in GB only.
async fn start_british_site(name: &str) -> anyhow::Result<Supervised> {
    let storage = TestStorage::builder().config(AppConfig {
        geoip: GeoIpConfig {
            license_key: Some(name.to_string()),
            ..Default::default()
        },
        ..Default::default()
    });
    let rules = HttpProxy {
        ip_filter: IpFilter {
            allow_countries: vec!["GB".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    start_http_supervised(name, storage, rules).await
}

/// Updates the database of the master and waits until the master has it.
async fn update_master_database(master: &mut Supervised) -> anyhow::Result<()> {
    let update = common::call(&mut master.channels, RefreshGeoIpDatabase).await??;
    assert!(update.await??.loaded);
    Ok(())
}

/// In the workers mode another process serves the ports. A rule by country must hold there with
/// the new database, without a restart of that process.
#[tokio::test]
async fn the_worker_uses_the_updated_database() -> anyhow::Result<()> {
    let name = "geoip-worker";
    add_download(name).await?.gate.add_permits(1);
    let mut master = start_british_site(name).await?;
    let url = master.url()?;
    // The test database of MaxMind has this address in GB.
    let british = || async { Ok(served(&url, "81.2.69.160").await) };
    assert!(!british().await?, "a country is known without a database");

    update_master_database(&mut master).await?;
    wait_until(british, "the worker does not use the new database").await?;
    assert!(!served(&url, "1.2.3.4").await);
    master.stop().await
}

/// An archive that does not match its checksum can be damaged or forged.
#[tokio::test]
async fn a_failed_update_keeps_the_loaded_database() -> anyhow::Result<()> {
    with_panel("geoip-failed", with_database, |panel| async move {
        panel.release_downloads();
        let database = panel.dir.join("GeoLite2-Country.mmdb");
        let (before, file) = (panel.status().await?, std::fs::read(&database)?);
        assert_eq!(before["loaded"], true);

        let checksum = std::mem::replace(
            &mut *panel.download.checksum.lock().unwrap(),
            checksum_of(b"another archive"),
        );
        panel.check_update(502).await?;
        assert_eq!(panel.status().await?, before);
        assert_eq!(std::fs::read(&database)?, file);
        panel.check_no_update_is_audited(&database).await?;

        *panel.download.checksum.lock().unwrap() = checksum;
        panel.check_update(200).await?;
        panel.wait_for_audited("update_geoip_database", 1).await
    })
    .await
}

/// The license key is a credential, and `get_geoip_status` tells only that one is set. The download
/// URL holds it, and the reason of a failure goes to the caller, to the log and to the webhooks
/// (OWASP A09, CWE-532).
#[tokio::test]
async fn a_failed_download_does_not_tell_the_license_key() -> anyhow::Result<()> {
    with_panel("geoip-secret", with_database, |panel| async move {
        panel.release_downloads();
        let before = panel.status().await?;
        let mut leaks = Vec::new();
        for fault in [
            Fault::Redirect(ARCHIVE),
            Fault::BrokenBody(ARCHIVE),
            Fault::Redirect(CHECKSUM),
            Fault::BrokenBody(CHECKSUM),
        ] {
            *panel.download.fault.lock().unwrap() = Some(fault);
            let (code, body) = panel.start_update().await??;
            assert_eq!(code, 502, "{fault:?}: {body}");
            if body.contains(panel.name) {
                leaks.push((fault, body));
            }
        }
        assert!(leaks.is_empty(), "{leaks:#?}");
        assert_eq!(panel.status().await?, before);
        Ok(())
    })
    .await
}

/// The server of the downloads can redirect to the storage of another company. The URL of the first
/// request holds the license key, and RFC 9110, section 17.9, warns that `Referer` gives such a URL
/// to the next server.
#[tokio::test]
async fn a_redirected_download_sends_no_referer() -> anyhow::Result<()> {
    with_panel("geoip-redirected", no_changes, |panel| async move {
        *panel.download.fault.lock().unwrap() = Some(Fault::Stored);
        panel.check_update(200).await?;
        let referers = panel.download.referers.lock().unwrap().clone();
        assert_eq!(referers, [None, None]);
        Ok(())
    })
    .await
}

/// The admin moves the database during a download. The download belongs to the old settings.
#[tokio::test]
async fn an_update_does_not_replace_the_database_of_newer_settings() -> anyhow::Result<()> {
    with_panel("geoip-moved", with_database, |panel| async move {
        let update = panel.start_update();
        panel.wait_for_download().await?;

        let moved = panel.dir.join("moved.mmdb");
        std::fs::copy(test_database(), &moved)?;
        let body = json!({ "database": moved });
        let change = send(panel.addr, Method::PUT, CONFIG, &panel.cookie, Some(body));
        let (code, body) = tokio::time::timeout(ANSWER_LIMIT, change)
            .await
            .map_err(|_| anyhow::anyhow!("the settings do not change during the download"))??;
        assert_eq!(code, 200, "{body}");
        let before = panel.status().await?;
        assert_eq!(before["database_path"], json!(moved));

        panel.release_downloads();
        let (code, body) = update.await??;
        assert_eq!(code, 502, "{body}");
        assert_eq!(panel.status().await?, before);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_account_without_the_edit_permission_starts_no_update() -> anyhow::Result<()> {
    with_panel("geoip-refused", with_database, |panel| async move {
        panel.release_downloads();
        let before = panel.status().await?;
        for username in ["viewer", "scoped"] {
            let cookie = login_when_allowed(panel.addr, username, "secret").await?;
            let (code, body) = send(panel.addr, Method::POST, UPDATE, &cookie, None).await?;
            assert_eq!(code, 403, "{username}: {body}");
        }
        assert_eq!(panel.requests(), 0);
        assert_eq!(panel.status().await?, before);
        Ok(())
    })
    .await
}
