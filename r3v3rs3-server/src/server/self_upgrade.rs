//! Installs a newer release of the server binary, in place, for the upgrade endpoint.
//!
//! The endpoint reads the latest GitHub release, picks the archive of this platform, verifies
//! its sha256 digest against the digest that the release API reports, and replaces the running
//! binary with a rename. The caller then hands the listeners to a new process over the usual
//! upgrade path.

use anyhow::{Context, anyhow, bail};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::Response;
use hyper::body::{Bytes, Incoming};
use serde_derive::Deserialize;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::ServerCommand;
use crate::cdn::fetch::{HttpClient, REQUEST_TIMEOUT};

/// What one download may take. The running version applies these limits to every later release,
/// so they leave room for a slow link and for a larger archive.
struct Limits {
    accept: &'static str,
    /// The longest wait for the head of an answer, which includes the connection.
    head: Duration,
    /// The longest time of a whole body.
    body: Duration,
    /// The most bytes of a body.
    size: usize,
}

const JSON_LIMITS: Limits = Limits {
    accept: "application/vnd.github+json",
    head: REQUEST_TIMEOUT,
    body: REQUEST_TIMEOUT,
    size: 4 * 1024 * 1024,
};

/// The archives of 3.10 have less than 30 MB. The archive stays in the memory until it is
/// installed, so the limit also protects a small server.
const ARCHIVE_LIMITS: Limits = Limits {
    accept: "*/*",
    head: REQUEST_TIMEOUT,
    body: Duration::from_secs(600),
    size: 128 * 1024 * 1024,
};

const RELEASES_API: &str = "https://api.github.com/repos/KilimcininKorOglu/r3v3rs3/releases/latest";
/// The wait before the first check, so the startup of the server does not wait for GitHub.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10);
/// The shortest check interval, so a mistyped setting cannot turn into a request loop.
const MIN_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// The newest release that this platform can run, read from the JSON of the releases API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag of the release, for example `v1.6.12`.
    pub tag: String,
    /// The name of the archive asset.
    pub file: String,
    /// The download URL of the archive.
    pub url: String,
    /// The sha256 digest that the API reports, without its `sha256:` prefix.
    pub digest: String,
}

#[derive(Deserialize)]
struct ReleaseJson {
    tag_name: String,
    assets: Vec<AssetJson>,
}

#[derive(Deserialize)]
struct AssetJson {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

/// The release target that the running binary was built for. The platform detection matches
/// the installer: the architecture of the running binary, and the musl loader when it exists.
pub fn target() -> &'static str {
    let libc = if runs_on_musl() { "musl" } else { "gnu" };
    match std::env::consts::ARCH {
        "x86_64" => match libc {
            "musl" => "x86_64-unknown-linux-musl",
            _ => "x86_64-unknown-linux-gnu",
        },
        "aarch64" => match libc {
            "musl" => "aarch64-unknown-linux-musl",
            _ => "aarch64-unknown-linux-gnu",
        },
        _ => "unknown",
    }
}

/// The musl loader exists only on a musl system.
fn runs_on_musl() -> bool {
    std::fs::read_dir("/lib")
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .any(|entry| entry.file_name().to_string_lossy().starts_with("ld-musl-"))
        })
        .unwrap_or(false)
}

/// The newest release of this platform in the JSON of the releases API, when it is newer than
/// `current`. A release without the archive of this platform, or without a digest, is an error.
pub fn parse_release(json: &str, current: &str) -> anyhow::Result<Option<Release>> {
    parse_release_for(json, current, target())
}

/// [`parse_release`] for an explicit target, so a test does not depend on the host.
fn parse_release_for(json: &str, current: &str, target: &str) -> anyhow::Result<Option<Release>> {
    let release: ReleaseJson =
        serde_json::from_str(json).context("the release information is not valid JSON")?;
    if crate::config::version_of(&release.tag_name) <= crate::config::version_of(current) {
        return Ok(None);
    }
    let asset = release
        .assets
        .iter()
        .find(|asset| {
            asset.name == format!("r3-server-{target}.tar.xz")
                || asset.name == format!("r3v3rs3-{target}.tar.xz")
        })
        .context("the release has no archive for this platform")?;
    let digest = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .context("the release asset carries no sha256 digest")?
        .to_string();
    Ok(Some(Release {
        tag: release.tag_name,
        file: asset.name.clone(),
        url: asset.browser_download_url.clone(),
        digest,
    }))
}

/// Downloads the release JSON of the latest release.
pub async fn fetch_latest(client: &HttpClient) -> anyhow::Result<Bytes> {
    let response = get(client, RELEASES_API, &JSON_LIMITS).await?;
    read_body(response, &JSON_LIMITS)
        .await
        .context("the releases API did not send the release information")
}

/// Sends a GET request and waits for the head of its answer.
async fn get(
    client: &HttpClient,
    url: &str,
    limits: &Limits,
) -> anyhow::Result<Response<Incoming>> {
    let request = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(url)
        .header(
            "User-Agent",
            crate::release::user_agent("r3v3rs3-self-upgrade")?,
        )
        .header("Accept", limits.accept)
        .body(Full::new(Bytes::new()))?;
    let response = tokio::time::timeout(limits.head, client.request(request))
        .await
        .context("the server did not answer in time")??;
    Ok(response)
}

/// Reads the body of a successful answer.
async fn read_body(response: Response<Incoming>, limits: &Limits) -> anyhow::Result<Bytes> {
    let status = response.status();
    if !status.is_success() {
        bail!("the server answered {status}");
    }
    let body = Limited::new(response.into_body(), limits.size).collect();
    let body = tokio::time::timeout(limits.body, body)
        .await
        .context("the body did not end in time")?
        .map_err(|err| anyhow!(err))?;
    Ok(body.to_bytes())
}

/// Checks the releases API on every interval and tells the server loop whether a newer
/// release exists. The server loop turns a change into the event that the panel banner
/// shows. The interval watcher carries the setting, so a settings change applies from the
/// next round on.
pub fn spawn_check_task(
    command: mpsc::Sender<ServerCommand>,
    mut interval: watch::Receiver<Duration>,
) {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        let mut last: Option<String> = None;
        loop {
            let delay = (*interval.borrow_and_update()).max(MIN_CHECK_INTERVAL);
            tokio::time::sleep(delay).await;
            match newest_release().await {
                Ok(tag) if tag != last => {
                    if command
                        .send(ServerCommand::SetUpdateAvailable { tag: tag.clone() })
                        .await
                        .is_err()
                    {
                        break;
                    }
                    last = tag;
                }
                Ok(_) => {}
                Err(err) => warn!(%err, "the update check failed"),
            }
        }
    });
}

/// The tag of the newest release, when it is newer than this build.
async fn newest_release() -> anyhow::Result<Option<String>> {
    let client = crate::cdn::fetch::build_client().await?;
    let json = fetch_latest(&client).await?;
    let release = parse_release(&String::from_utf8_lossy(&json), crate::release::version()?)?;
    Ok(release.map(|release| release.tag))
}

/// Downloads the archive of the release. GitHub answers the asset URL with a redirect to its
/// CDN, and the shared client follows no redirects, so this loop walks them itself.
pub async fn download(client: &HttpClient, url: &str) -> anyhow::Result<Bytes> {
    download_within(client, url, &ARCHIVE_LIMITS).await
}

/// [`download`] with explicit limits, so a test does not wait for minutes.
async fn download_within(client: &HttpClient, url: &str, limits: &Limits) -> anyhow::Result<Bytes> {
    let mut next = url.to_string();
    for hop in 0..10 {
        let response = get(client, &next, limits).await?;
        if !response.status().is_redirection() {
            return read_body(response, limits).await;
        }
        let location = response
            .headers()
            .get(hyper::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .context("the redirect carries no location")?
            .to_string();
        tracing::debug!(hop, %location, "the archive download redirects");
        next = location;
    }
    bail!("the archive download redirected more than 10 times")
}

/// Verifies the digest of the archive and installs it at the path of the running binary.
pub fn install(release: &Release, archive: &[u8]) -> anyhow::Result<()> {
    verify_archive_digest(release, archive)?;

    let exe = upgrade_exe_path()?;
    let dir = exe.parent().context("the binary has no parent directory")?;
    let staged = stage_binary(archive, dir)?;
    // A rename keeps the old inode open for the running process and puts the new binary at
    // the path that the upgrade spawns.
    std::fs::rename(&staged.binary, &exe).context("failed to replace the running binary")?;
    sync(dir)?;
    // The release digest belongs to the compressed archive, so the binary at the path is
    // checked against the bytes that the extraction produced, not against that digest.
    verify_installed_matches(&staged.digest, &exe)?;
    info!(tag = %release.tag, exe = %exe.display(), "installed the new release");
    Ok(())
}

/// An extracted binary that is ready to replace the running one.
struct StagedBinary {
    binary: PathBuf,
    /// The sha256 digest of the extracted bytes.
    digest: String,
    _staging: StagingDir,
}

/// A directory of one upgrade, which goes with everything in it when the upgrade ends.
struct StagingDir(PathBuf);

impl StagingDir {
    /// Creates the directory in `dir`, because a rename works only inside one file system.
    fn create(dir: &Path) -> anyhow::Result<Self> {
        let id = hex::encode(rand::random::<[u8; 8]>());
        let path = dir.join(format!(".r3-server-upgrade.{id}"));
        std::fs::create_dir(&path).context("failed to create the directory of the upgrade")?;
        Ok(Self(path))
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            warn!(%err, path = %self.0.display(), "failed to remove the directory of the upgrade");
        }
    }
}

/// Extracts the binary of the archive into a new directory of `dir`.
fn stage_binary(archive: &[u8], dir: &Path) -> anyhow::Result<StagedBinary> {
    let staging = StagingDir::create(dir)?;
    let file = staging.0.join("archive.tar.xz");
    std::fs::write(&file, archive).context("failed to write the downloaded archive")?;
    let binary = extract(&file, &staging.0).context("failed to extract the archive")?;

    use sha2::Digest as _;
    let bytes = std::fs::read(&binary).context("failed to read the extracted binary")?;
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .context("failed to set the permissions of the new binary")?;
    sync(&binary)?;
    Ok(StagedBinary {
        binary,
        digest,
        _staging: staging,
    })
}

/// Writes a file or the entries of a directory to the disk, so a power loss after the rename
/// cannot leave an empty binary.
fn sync(path: &Path) -> anyhow::Result<()> {
    std::fs::File::open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("failed to write {} to the disk", path.display()))
}

/// Checks the sha256 digest of the downloaded archive against the digest of the release.
fn verify_archive_digest(release: &Release, archive: &[u8]) -> anyhow::Result<()> {
    use sha2::Digest as _;
    let digest = hex::encode(sha2::Sha256::digest(archive));
    if digest != release.digest {
        bail!("the sha256 digest of {} does not match", release.file);
    }
    Ok(())
}

/// Checks the binary at the install path against the bytes that the extraction produced, so a
/// replacement that races the rename cannot pass for an installation.
fn verify_installed_matches(extracted_digest: &str, exe: &std::path::Path) -> anyhow::Result<()> {
    use sha2::Digest as _;
    let bytes = std::fs::read(exe).context("failed to read the installed binary")?;
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    if digest != extracted_digest {
        bail!("the installed binary does not match the extracted binary");
    }
    Ok(())
}

/// The path that the upgrade spawns: the path of the running binary without the marker of a
/// replaced file.
fn upgrade_exe_path() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("failed to locate the running binary")?;
    let path = exe.to_string_lossy();
    match path.strip_suffix(" (deleted)") {
        Some(path) => Ok(path.into()),
        None => Ok(exe),
    }
}

/// Extracts the single binary that the archive carries into the empty directory `staging`.
/// The archive is extracted without a member name: GNU tar refuses to replace an existing
/// file of a named member.
fn extract(archive: &Path, staging: &Path) -> anyhow::Result<PathBuf> {
    let status = std::process::Command::new("tar")
        .arg("-xJf")
        .arg(archive)
        .arg("-C")
        .arg(staging)
        .status()
        .context("tar is not available")?;
    if !status.success() {
        bail!("tar exited with {status}");
    }
    let binary = staging.join("r3-server");
    if binary.exists() {
        return Ok(binary);
    }
    Ok(staging.join("r3v3rs3"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "x86_64-unknown-linux-gnu";

    const JSON: &str = r#"{
      "tag_name": "v9.9.9",
      "assets": [
        {"name": "r3v3rs3-x86_64-unknown-linux-gnu.tar.xz",
         "browser_download_url": "https://example.test/gnu.tar.xz",
         "digest": "sha256:abc123"},
        {"name": "r3v3rs3-x86_64-pc-windows-msvc.zip",
         "browser_download_url": "https://example.test/win.zip",
         "digest": "sha256:def456"}
      ]
    }"#;

    #[test]
    fn a_newer_release_picks_the_asset_of_the_target() {
        let release = parse_release_for(JSON, "1.0.0", TARGET).unwrap().unwrap();
        assert_eq!(release.tag, "v9.9.9");
        assert_eq!(release.digest, "abc123");
        assert_eq!(release.url, "https://example.test/gnu.tar.xz");
    }

    #[test]
    fn the_running_version_is_not_an_upgrade() {
        assert!(parse_release_for(JSON, "9.9.9", TARGET).unwrap().is_none());
        assert!(parse_release_for(JSON, "v9.9.9", TARGET).unwrap().is_none());
        assert!(parse_release_for(JSON, "10.0.0", TARGET).unwrap().is_none());
    }

    #[test]
    fn a_release_without_the_platform_archive_is_an_error() {
        let json = JSON.replace("x86_64-unknown-linux-gnu.tar.xz", "other.tar.xz");
        assert!(parse_release_for(&json, "1.0.0", TARGET).is_err());
    }

    #[test]
    fn an_asset_without_a_digest_is_an_error() {
        let json = r#"{"tag_name": "v9.9.9", "assets": [
            {"name": "r3v3rs3-x86_64-unknown-linux-gnu.tar.xz",
             "browser_download_url": "https://example.test/gnu.tar.xz"}]}"#;
        assert!(parse_release_for(json, "1.0.0", TARGET).is_err());
    }

    #[test]
    fn the_target_names_the_running_platform() {
        assert!(target().starts_with(std::env::consts::ARCH));
        assert!(target().ends_with("gnu") || target().ends_with("musl"));
    }

    #[tokio::test]
    async fn the_download_follows_a_redirect() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            std::io::Read::read(&mut stream, &mut buf).ok();
            let redirect = format!("HTTP/1.1 302 Found\r\nLocation: {base}/file\r\n\r\n");
            stream.write_all(redirect.as_bytes()).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            std::io::Read::read(&mut stream, &mut buf).ok();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody")
                .unwrap();
        });
        let client = crate::cdn::fetch::build_client().await.unwrap();
        let body = download(&client, &format!("http://{addr}/asset"))
            .await
            .expect("download failed");
        assert_eq!(&body[..], b"body");
    }

    /// Short limits for a server that hangs or sends too much.
    const SHORT: Limits = Limits {
        accept: "*/*",
        head: Duration::from_millis(500),
        body: Duration::from_millis(500),
        size: 1024,
    };

    /// Accepts one connection, sends `answer` and keeps the connection open. Returns what a
    /// download with `limits` gives, or an error when it does not end.
    async fn download_from(
        answer: Vec<u8>,
        limits: &Limits,
    ) -> anyhow::Result<anyhow::Result<Bytes>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/file", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut request = [0u8; 1024];
            if stream.read(&mut request).await? == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            stream.write_all(&answer).await?;
            std::future::pending::<std::io::Result<()>>().await
        });
        let client = crate::cdn::fetch::build_client().await?;
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            download_within(&client, &url, limits),
        )
        .await;
        // A server that stopped closes the connection, and that ends every download.
        anyhow::ensure!(!server.is_finished(), "the test server stopped");
        server.abort();
        result.context("the download did not end")
    }

    /// The requirement: a server that accepts the connection and sends nothing ends the
    /// download, or the update check would never run again.
    #[tokio::test]
    async fn a_silent_server_ends_the_download() -> anyhow::Result<()> {
        assert!(download_from(Vec::new(), &SHORT).await?.is_err());
        Ok(())
    }

    /// The requirement: a body that stops in the middle ends the download too.
    #[tokio::test]
    async fn a_body_that_stops_ends_the_download() -> anyhow::Result<()> {
        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart".to_vec();
        assert!(download_from(answer, &SHORT).await?.is_err());
        Ok(())
    }

    /// The requirement: a body without a declared length cannot fill the memory. The body is
    /// complete and the time limits are longer than the test, so only its size can refuse it.
    #[tokio::test]
    async fn a_body_over_the_limit_is_refused() -> anyhow::Result<()> {
        let limits = Limits {
            head: Duration::from_secs(60),
            body: Duration::from_secs(60),
            ..SHORT
        };
        let chunked = |size: usize| {
            let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
            format!("{head}{size:x}\r\n{}\r\n0\r\n\r\n", "a".repeat(size)).into_bytes()
        };
        let full = download_from(chunked(limits.size), &limits).await??;
        assert_eq!(full.len(), limits.size);
        let over = download_from(chunked(limits.size + 1), &limits).await?;
        assert!(over.is_err());
        Ok(())
    }

    /// An empty directory for one test.
    fn empty_dir() -> anyhow::Result<PathBuf> {
        let id = rand::random::<u64>();
        let dir = std::env::temp_dir().join(format!("r3-self-upgrade-{id}"));
        std::fs::create_dir(&dir)?;
        Ok(dir)
    }

    /// The bytes of a release archive that carries `binary` under `name`.
    fn archive_of(name: &str, binary: &[u8]) -> anyhow::Result<Vec<u8>> {
        let dir = empty_dir()?;
        std::fs::write(dir.join(name), binary)?;
        let status = std::process::Command::new("tar")
            .arg("-cJf")
            .arg(dir.join("archive.tar.xz"))
            .arg("-C")
            .arg(&dir)
            .arg(name)
            .status()?;
        anyhow::ensure!(status.success(), "tar exited with {status}");
        let archive = std::fs::read(dir.join("archive.tar.xz"))?;
        std::fs::remove_dir_all(&dir)?;
        Ok(archive)
    }

    /// Stages a release archive that carries `binary`.
    fn stage(binary: &[u8], dir: &Path) -> anyhow::Result<StagedBinary> {
        stage_binary(&archive_of("r3-server", binary)?, dir)
    }

    /// The requirement: an archive with the old name `r3v3rs3` of the binary installs too, because
    /// the release check accepts an archive of that name.
    #[test]
    fn an_archive_with_the_old_binary_name_is_staged() -> anyhow::Result<()> {
        let dir = empty_dir()?;
        let staged = stage_binary(&archive_of("r3v3rs3", b"the new binary")?, &dir)?;
        assert_eq!(std::fs::read(&staged.binary)?, b"the new binary");
        drop(staged);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// The requirement: two upgrades use no common path, so one cannot install the half written
    /// file of the other. Neither touches the running binary before its rename.
    #[test]
    fn two_upgrades_do_not_share_their_files() -> anyhow::Result<()> {
        let dir = empty_dir()?;
        std::fs::write(dir.join("r3-server"), b"the running binary")?;

        let first = stage(b"the first binary", &dir)?;
        let second = stage(b"the second binary", &dir)?;
        assert_eq!(std::fs::read(&first.binary)?, b"the first binary");
        assert_eq!(std::fs::read(&second.binary)?, b"the second binary");
        assert_eq!(std::fs::read(dir.join("r3-server"))?, b"the running binary");

        drop((first, second));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// The requirement: the upgrade starts the installed file, so it must be executable whatever
    /// mode the archive carries.
    #[test]
    fn a_staged_binary_is_executable() -> anyhow::Result<()> {
        let dir = empty_dir()?;
        let staged = stage(b"the new binary", &dir)?;
        let mode = std::fs::metadata(&staged.binary)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        drop(staged);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// The requirement: an upgrade leaves no archive and no binary behind, whether it fails or
    /// not, because each one has tens of megabytes.
    #[test]
    fn an_upgrade_leaves_no_files_behind() -> anyhow::Result<()> {
        let dir = empty_dir()?;
        assert!(stage_binary(b"not an archive", &dir).is_err());
        assert_eq!(std::fs::read_dir(&dir)?.count(), 0, "a failed upgrade");

        drop(stage(b"the new binary", &dir)?);
        // The directory must be empty for this call.
        std::fs::remove_dir(&dir)?;
        Ok(())
    }
}
