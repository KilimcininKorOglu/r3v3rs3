//! The memory that the disaster recovery endpoints need. This is a test binary of its own, because
//! it counts every allocation of its process. Put no other test that allocates much into it: the
//! tests of one binary can run at the same time.

#[path = "it/common/mod.rs"]
mod common;

use anyhow::Context as _;
use common::{alloc_tcp_port, send, session_cookie, wait_for_listener};
use futures::StreamExt as _;
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3::server::{Server, ServerChannels};
use r3v3rs3::{admin::start_admin_on, config::new_appinfo, log::DatabaseLayer};
use r3v3rs3_api::auth::Role;
use reqwest::Method;
use serde_json::{Value, json};
use std::alloc::{GlobalAlloc, Layout, System};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tracing_subscriber::filter::LevelFilter;

/// The system allocator with a count of the live bytes and of their peak.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; the counters touch no memory of it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: the caller keeps the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `System.alloc` with the same layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MIB: usize = 1024 * 1024;
const BACKUPS: &str = "/api/disaster-recovery/backups";
const PASSPHRASE: &str = "memory-passphrase";

/// A config directory that is removed after the test.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("cannot remove {}: {err}", self.0.display());
        }
    }
}

/// The bytes that `work` needed at its peak above those that were live before it.
async fn peak_of<T>(work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<(T, usize)> {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let value = work.await?;
    Ok((value, PEAK.load(Ordering::Relaxed).saturating_sub(before)))
}

async fn create(addr: SocketAddr, cookie: &str) -> anyhow::Result<String> {
    let request = json!({"passphrase": PASSPHRASE, "upload_s3": false});
    let (status, text) = send(addr, Method::POST, BACKUPS, cookie, Some(request)).await?;
    anyhow::ensure!(status == 200, "{status}: {text}");
    let entry: Value = serde_json::from_str(&text)?;
    let id = entry["id"].as_str().context("the backup has no id")?;
    Ok(id.to_string())
}

async fn download(addr: SocketAddr, cookie: &str, id: &str, to: &Path) -> anyhow::Result<()> {
    let response = reqwest::Client::new()
        .get(format!("http://{addr}{BACKUPS}/{id}/download"))
        .header("cookie", cookie)
        .send()
        .await?
        .error_for_status()?;
    let mut body = response.bytes_stream();
    let mut file = tokio::fs::File::create(to).await?;
    while let Some(piece) = body.next().await {
        file.write_all(&piece?).await?;
    }
    file.flush().await?;
    Ok(())
}

async fn restore_upload(addr: SocketAddr, cookie: &str, from: &Path) -> anyhow::Result<()> {
    let response = reqwest::Client::new()
        .post(format!(
            "http://{addr}/api/disaster-recovery/restore-upload"
        ))
        .header("cookie", cookie)
        .header("x-passphrase", PASSPHRASE)
        .body(tokio::fs::File::open(from).await?)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await?;
    anyhow::ensure!(status == 200, "{status}: {text}");
    Ok(())
}

/// The peaks of a creation, a download and an uploaded restore while the config directory holds a
/// file of `size` random bytes, which gzip cannot make smaller.
async fn peaks(
    addr: SocketAddr,
    cookie: &str,
    dir: &Path,
    size: usize,
) -> anyhow::Result<[usize; 3]> {
    let mut content = vec![0u8; size];
    rand::fill(&mut content[..]);
    std::fs::create_dir_all(dir.join("certs"))?;
    std::fs::write(dir.join("certs/large.bin"), &content)?;
    drop(content);

    let (id, created) = peak_of(create(addr, cookie)).await?;
    let bundle = dir.join("downloaded.r3bundle");
    let ((), downloaded) = peak_of(download(addr, cookie, &id, &bundle)).await?;
    let ((), restored) = peak_of(restore_upload(addr, cookie, &bundle)).await?;
    let staged = dir.join(".disaster-recovery-pending/certs/large.bin");
    assert_eq!(std::fs::metadata(staged)?.len(), size as u64);
    Ok([created, downloaded, restored])
}

async fn start_panel(dir: &Path, channels: ServerChannels) -> anyhow::Result<SocketAddr> {
    let addr = alloc_tcp_port().await?.socket_addr();
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // Nobody restarts the server here, so the test reads the restart requests and drops them.
    let (process, mut requests) = mpsc::channel(1);
    tokio::spawn(async move { while requests.recv().await.is_some() {} });
    tokio::spawn(start_admin_on(
        new_appinfo(dir, dir),
        listener,
        channels.command,
        channels.callback,
        channels.event,
        channels.accounts,
        process,
    ));
    wait_for_listener(addr).await?;
    Ok(addr)
}

async fn new_state(dir: &Path) -> anyhow::Result<SqliteStorage> {
    std::fs::create_dir_all(dir)?;
    let storage = SqliteStorage::open(dir).await?;
    storage
        .add_account("admin", "admin-secret", false, Role::Admin)
        .await?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    Ok(storage)
}

/// The `peaks` of one server for each size.
async fn measure(dir: &Path, sizes: [usize; 2]) -> anyhow::Result<[[usize; 3]; 2]> {
    let storage = new_state(dir).await?;
    let (server, channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    let addr = start_panel(dir, channels).await?;
    let cookie = session_cookie(addr, "admin", "admin-secret").await?;

    let small = peaks(addr, &cookie, dir, sizes[0]).await?;
    let large = peaks(addr, &cookie, dir, sizes[1]).await?;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    Ok([small, large])
}

/// The requirement: a disaster recovery backup is created, downloaded and restored with bounded
/// buffers, so a large bundle cannot use up the memory of the process that also serves the proxies.
/// A bundle that is larger by 32 MiB must not need that much more memory.
#[tokio::test]
async fn a_larger_bundle_needs_no_more_memory() -> anyhow::Result<()> {
    let unique = hex::encode(rand::random::<[u8; 8]>());
    let dir = TempDir(std::env::temp_dir().join(format!("r3v3rs3-memory-{unique}")));
    let [small, large] = measure(&dir.0, [MIB, 33 * MIB]).await?;

    let grown = std::array::from_fn::<_, 3, _>(|i| large[i].saturating_sub(small[i]) / MIB);
    assert!(
        grown.iter().all(|grown| *grown < 8),
        "[create, download, restore] need {grown:?} MiB more for a bundle that is 32 MiB larger"
    );
    Ok(())
}
