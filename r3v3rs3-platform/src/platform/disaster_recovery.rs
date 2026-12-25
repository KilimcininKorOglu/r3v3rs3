//! Disaster recovery: encrypted bundle creation and full restoration.
//!
//! A disaster recovery bundle packages the complete platform state: server configuration,
//! ports, proxies, access lists, ACME certificates, user accounts, platform.db (SQLite database),
//! platform secrets key, and cluster sealing keys into an AES-256-GCM encrypted `.r3bundle`.

use super::backup::BACKUP_DIR;
use super::dr_bundle::BundleWriter;
use super::dr_replica::{read_s3_target, upload_bundle};
use super::dr_restore::{
    PrivateDir, apply_pending_restore, ensure_database_closed, stage_restore, sync_path,
};
use super::transfer::{DiskRoom, Scratch, sha256_file};
use crate::config::{DATABASE_FILE, KEY_FILE, KEY_FILE_NEW, KEY_FILE_OLD};
use anyhow::Context as _;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use r3v3rs3_api::platform::DisasterRecoveryBackupEntry;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tar::Header;

pub const DISASTER_RECOVERY_DIR: &str = "disaster-recovery";

/// The files of a backup in the order of their reads. A key rotation can run at the same time, so
/// the key files come after the database, and in the order of `load_keys`: one of them then opens
/// the secrets of the database.
const ROOT_CONFIG_FILES: &[&str] = &[
    DATABASE_FILE,
    KEY_FILE_NEW,
    KEY_FILE,
    KEY_FILE_OLD,
    "cdn-ranges.json",
    "app-store.json",
    "engines.json",
    "platform.key",
    "platform.db",
    "config.toml",
    "ports.toml",
    "proxies.toml",
    "access_lists.toml",
    "acme.toml",
    "accounts.toml",
    "notifications.json",
    "anomaly_rules.json",
    "ct_monitor.json",
];

const SUBDIRS: &[&str] = &["certs", "keys"];

/// The database of the server and the one of older releases.
pub(super) const DATABASES: [&str; 2] = [DATABASE_FILE, "platform.db"];

/// Tells whether the bundle entry holds server state: a database, or a config file of a release
/// that had none.
pub(super) fn is_state_file(name: &str) -> bool {
    ROOT_CONFIG_FILES.contains(&name) && (name.ends_with(".db") || name.ends_with(".toml"))
}

/// Refuses a directory that no server could start from: one without server state, such as a wrong
/// path, and one that lost the key of its database. A release before the database had no key.
pub(super) fn ensure_server_state(config_dir: &Path) -> anyhow::Result<()> {
    let holds = |name: &&str| config_dir.join(name).is_file();
    let mut state = ROOT_CONFIG_FILES.iter().filter(|name| is_state_file(name));
    anyhow::ensure!(
        state.any(holds),
        "{} holds no server state",
        config_dir.display()
    );
    let has_key = [KEY_FILE, "platform.key"].iter().any(holds);
    anyhow::ensure!(
        has_key || !DATABASES.iter().any(holds),
        "{} holds a database without its key file {KEY_FILE}",
        config_dir.display()
    );
    Ok(())
}

/// The content of a file at the root of the bundle.
enum Content {
    Bytes(Vec<u8>),
    /// A copy of a database, which can be too large for the memory.
    Snapshot(PathBuf),
}

/// Opens a database that a running server can use at the same time.
pub(super) async fn open_read_only(db_path: &Path) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    SqlitePool::connect_with(options)
        .await
        .with_context(|| format!("cannot open {}", db_path.display()))
}

/// Writes a consistent copy of a live SQLite database to `snapshot`. `VACUUM INTO` reads through
/// SQLite, so rows that are still in the WAL are included even while the server holds connections
/// open.
async fn snapshot_db(db_path: &Path, snapshot: &Path) -> anyhow::Result<()> {
    let pool = open_read_only(db_path).await?;
    let result = sqlx::query("VACUUM INTO ?")
        .bind(snapshot.to_string_lossy().into_owned())
        .execute(&pool)
        .await;
    pool.close().await;
    result.with_context(|| format!("cannot snapshot {}", db_path.display()))?;
    Ok(())
}

async fn read_root_files(
    config_dir: &Path,
    snapshots: &Path,
) -> anyhow::Result<Vec<(String, Content)>> {
    let mut files = Vec::new();
    for name in ROOT_CONFIG_FILES {
        let path = config_dir.join(name);
        if let Some(content) = read_root_file(&path, &snapshots.join(name)).await? {
            files.push(((*name).to_string(), content));
        }
    }
    Ok(files)
}

/// `None` when the file does not exist. The last step of a key rotation renames a key file, so it
/// can also go between the check and the read.
async fn read_root_file(path: &Path, snapshot: &Path) -> anyhow::Result<Option<Content>> {
    if !path.is_file() {
        return Ok(None);
    }
    if path.extension().is_some_and(|extension| extension == "db") {
        snapshot_db(path, snapshot).await?;
        return Ok(Some(Content::Snapshot(snapshot.to_owned())));
    }
    match fs::read(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        bytes => bytes
            .map(|bytes| Some(Content::Bytes(bytes)))
            .with_context(|| format!("cannot read {}", path.display())),
    }
}

/// A file of the local database and volume backups.
struct BackupFile {
    /// The path relative to the config directory.
    name: PathBuf,
    size: u64,
}

/// `None` when a backup job or its retention removed the path meanwhile.
fn if_present<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

/// Tells whether a running job still writes the entry. Every job uses a temporary name for that
/// (`Scratch`, `temp_beside` and `write_atomic`).
fn is_unfinished(name: &str) -> bool {
    name.starts_with(".tmp-") || (name.starts_with('.') && name.ends_with(".tmp"))
}

/// The finished entries of a backup directory. The links that an upgrade left under the old app
/// names stay out, because their files are listed under the app ids.
fn backup_entries(dir: &Path) -> anyhow::Result<Vec<fs::DirEntry>> {
    let entries =
        if_present(fs::read_dir(dir)).with_context(|| format!("cannot list {}", dir.display()))?;
    let mut finished = entries
        .into_iter()
        .flatten()
        .collect::<std::io::Result<Vec<_>>>()?;
    finished.retain(|entry| {
        let is_content = entry
            .file_type()
            .is_ok_and(|kind| kind.is_dir() || kind.is_file());
        is_content && !is_unfinished(&entry.file_name().to_string_lossy())
    });
    Ok(finished)
}

/// The files of the local backups.
fn backup_files(config_dir: &Path) -> anyhow::Result<Vec<BackupFile>> {
    let mut files = Vec::new();
    let mut open = vec![PathBuf::from(BACKUP_DIR)];
    while let Some(dir) = open.pop() {
        for entry in backup_entries(&config_dir.join(&dir))? {
            let name = dir.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                open.push(name);
            } else if let Some(meta) = if_present(entry.metadata())? {
                let size = meta.len();
                files.push(BackupFile { name, size });
            }
        }
    }
    // A manifest names a backup, so it comes after the content: a backup that is deleted
    // meanwhile leaves no manifest without its content.
    files.sort_by_key(|file| file.name.extension().is_some_and(|ext| ext == "json"));
    Ok(files)
}

/// The local backups for a bundle at `dest`. They are compressed already, so the bundle grows by
/// their size, and a disk without that room refuses the backup before it starts.
fn backups_that_fit(
    config_dir: &Path,
    dest: &Path,
    include_backups: bool,
) -> anyhow::Result<Vec<BackupFile>> {
    if !include_backups {
        return Ok(Vec::new());
    }
    let files = backup_files(config_dir)?;
    DiskRoom::new(parent_dir(dest))?.fits(files.iter().map(|file| file.size).sum())?;
    Ok(files)
}

/// The archive of a bundle. It reads each file in pieces while it writes.
struct Pack<W: Write> {
    tar: tar::Builder<W>,
    mtime: u64,
    files: usize,
}

impl<W: Write> Pack<W> {
    fn add(&mut self, name: &str, size: u64, content: impl Read) -> anyhow::Result<()> {
        let mut header = Header::new_old();
        header.set_size(size);
        header.set_mtime(self.mtime);
        header.set_mode(0o600);
        header.set_cksum();
        // The archive holds exactly the size of the header, also when the file changes meanwhile.
        let mut content = content.take(size);
        self.tar.append_data(&mut header, name, &mut content)?;
        anyhow::ensure!(
            content.limit() == 0,
            "{name} became shorter during the backup"
        );
        self.files += 1;
        Ok(())
    }

    /// A file that exists but cannot be read fails the backup, so a bundle never misses a key or
    /// a certificate.
    fn add_file(&mut self, name: &str, path: &Path) -> anyhow::Result<()> {
        let file =
            fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
        let size = file.metadata()?.len();
        self.add(name, size, file)
    }

    fn add_dir(&mut self, prefix: &str, dir: &Path) -> anyhow::Result<()> {
        let entries =
            fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))?;
        for entry in entries {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let name = format!("{prefix}/{name}");
            if path.is_file() {
                self.add_file(&name, &path)?;
            } else if path.is_dir() {
                self.add_dir(&name, &path)?;
            }
        }
        Ok(())
    }

    fn add_content(&mut self, name: &str, content: Content) -> anyhow::Result<()> {
        match content {
            Content::Bytes(bytes) => self.add(name, bytes.len() as u64, bytes.as_slice()),
            Content::Snapshot(path) => self.add_file(name, &path),
        }
    }

    fn add_state(&mut self, root: Vec<(String, Content)>, config_dir: &Path) -> anyhow::Result<()> {
        for (name, content) in root {
            self.add_content(&name, content)?;
        }
        for subdir in SUBDIRS {
            let dir = config_dir.join(subdir);
            if dir.is_dir() {
                self.add_dir(subdir, &dir)?;
            }
        }
        Ok(())
    }

    fn add_backups(&mut self, config_dir: &Path, backups: &[BackupFile]) -> anyhow::Result<()> {
        for BackupFile { name, .. } in backups {
            let path = config_dir.join(name);
            let file = if_present(fs::File::open(&path))
                .with_context(|| format!("cannot read {}", path.display()))?;
            if let Some(file) = file {
                self.add(&name.to_string_lossy(), file.metadata()?.len(), file)?;
            }
        }
        Ok(())
    }
}

/// Packs and encrypts the server state into the new file `dest`. Returns the number of files.
fn pack_bundle(
    root: Vec<(String, Content)>,
    config_dir: &Path,
    dest: &Path,
    passphrase: &str,
    include_backups: bool,
) -> anyhow::Result<usize> {
    let backups = backups_that_fit(config_dir, dest, include_backups)?;
    let bundle = BundleWriter::new(fs::File::create(dest)?, passphrase)?;
    let mut pack = Pack {
        tar: tar::Builder::new(GzEncoder::new(bundle, Compression::default())),
        mtime: crate::clock::unix_ms() / 1000,
        files: 0,
    };
    pack.add_state(root, config_dir)?;
    pack.add_backups(config_dir, &backups)?;
    let file = pack.tar.into_inner()?.finish()?.finish()?;
    file.sync_all()?;
    Ok(pack.files)
}

/// A bundle on the disk.
pub(super) struct WrittenBundle {
    files_count: usize,
    size: u64,
    sha256: String,
}

/// Writes the state of the server as a bundle to `dest`, which appears only complete. The
/// passphrase must not be blank. `include_backups` adds the local database and volume backups.
pub(super) async fn write_bundle(
    config_dir: &Path,
    dest: &Path,
    passphrase: &str,
    include_backups: bool,
) -> anyhow::Result<WrittenBundle> {
    ensure_server_state(config_dir)?;
    let snapshots = SnapshotDir::create(config_dir).await?;
    let root = read_root_files(config_dir, &snapshots.dir.0).await?;
    let out = Scratch::new(parent_dir(dest)).await?;
    let temp = out.path("bundle");
    let (config_dir, passphrase) = (config_dir.to_owned(), passphrase.to_owned());
    // The thread keeps both directories, because it goes on when the request is dropped.
    let (files_count, _out) = tokio::task::spawn_blocking(move || {
        let _snapshots = snapshots;
        let temp = out.path("bundle");
        let packed = pack_bundle(root, &config_dir, &temp, &passphrase, include_backups);
        packed.map(|files_count| (files_count, out))
    })
    .await??;
    let (size, sha256) = sha256_file(&temp).await?;
    move_into_place(&temp, dest)?;
    Ok(WrittenBundle {
        files_count,
        size,
        sha256,
    })
}

fn move_into_place(temp: &Path, dest: &Path) -> anyhow::Result<()> {
    fs::rename(temp, dest).with_context(|| format!("cannot create {}", dest.display()))?;
    sync_path(parent_dir(dest))
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

const SNAPSHOT_DIR: &str = ".disaster-recovery-snapshot";

/// The directory of the database copies of one backup. The copies are not encrypted, so the name
/// is fixed: the next backup removes what a killed process left.
struct SnapshotDir {
    dir: PrivateDir,
    /// The lock of the config directory. It keeps the backups of the server and of the command
    /// apart, and the kernel releases it when the process ends.
    _turn: fs::File,
}

impl SnapshotDir {
    async fn create(config_dir: &Path) -> anyhow::Result<Self> {
        let config_dir = config_dir.to_owned();
        tokio::task::spawn_blocking(move || {
            let turn = fs::File::open(&config_dir)
                .with_context(|| format!("cannot open {}", config_dir.display()))?;
            turn.lock()?;
            Ok(Self {
                dir: PrivateDir::create(config_dir.join(SNAPSHOT_DIR))?,
                _turn: turn,
            })
        })
        .await?
    }
}

/// Tells whether `name` is a file that SQLite keeps next to a known database. Bundles of older
/// releases hold them.
fn is_database_sidecar(name: &str, suffix: &str) -> bool {
    name.strip_suffix(suffix)
        .is_some_and(|database| DATABASES.contains(&database))
}

fn is_allowed_dr_path(path: &Path) -> bool {
    let mut components = path.components();
    let Some(first) = components.next() else {
        return false;
    };
    let std::path::Component::Normal(first_str) = first else {
        return false;
    };
    let first_str = first_str.to_string_lossy();
    if components.next().is_none() {
        ROOT_CONFIG_FILES.contains(&first_str.as_ref())
            || is_database_sidecar(&first_str, "-wal")
            || is_database_sidecar(&first_str, "-shm")
    } else {
        first_str == BACKUP_DIR || SUBDIRS.contains(&first_str.as_ref())
    }
}

pub(super) fn validate_no_symlinks_in_path(base: &Path, rel: &Path) -> anyhow::Result<()> {
    let mut current = base.to_path_buf();
    for comp in rel.components() {
        if let std::path::Component::Normal(c) = comp {
            current.push(c);
            if let Ok(meta) = fs::symlink_metadata(&current)
                && meta.file_type().is_symlink()
            {
                anyhow::bail!(
                    "symlink detected in destination path: {}",
                    current.display()
                );
            }
        }
    }
    Ok(())
}

fn validate_entry_type(entry: &tar::Entry<impl std::io::Read>) -> anyhow::Result<bool> {
    let entry_type = entry.header().entry_type();
    if !entry_type.is_file() && !entry_type.is_dir() {
        anyhow::bail!("disallowed archive entry type: {:?}", entry_type);
    }
    if entry.link_name()?.is_some() {
        anyhow::bail!("links are forbidden in disaster recovery archive");
    }
    Ok(entry_type.is_dir())
}

fn resolve_target_path(canonical_dest: &Path, rel_path: &Path) -> anyhow::Result<PathBuf> {
    let clean = sanitize_relative_path(rel_path)?;
    if !is_allowed_dr_path(&clean) {
        anyhow::bail!("disallowed disaster recovery file: {}", clean.display());
    }
    let target = canonical_dest.join(&clean);
    if !target.starts_with(canonical_dest) {
        anyhow::bail!("path traversal detected: {}", clean.display());
    }
    validate_no_symlinks_in_path(canonical_dest, &clean)?;
    Ok(target)
}

fn is_secret_key_file(target: &Path) -> bool {
    let file_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
    [KEY_FILE_NEW, KEY_FILE_OLD, "key.pem"].contains(&file_name)
        || file_name.ends_with(".key")
        || target.components().any(|c| c.as_os_str() == "keys")
}

fn extract_entry(
    mut entry: tar::Entry<impl std::io::Read>,
    target: &Path,
    is_dir: bool,
) -> anyhow::Result<bool> {
    if is_dir {
        fs::create_dir_all(target)?;
        return Ok(false);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    entry.unpack(target)?;
    if is_secret_key_file(target) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(target, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(true)
}

/// Free space that a restore leaves on the disk. It is smaller than the reserve of the other
/// transfers, because a restore must also work on a small server.
pub(super) const RESTORE_RESERVE: u64 = 64 * 1024 * 1024;

/// The disk block that an entry takes besides its content, so empty entries count too.
const ENTRY_OVERHEAD: u64 = 4096;

fn unpack_single_entry(
    entry: tar::Entry<impl std::io::Read>,
    canonical_dest: &Path,
) -> anyhow::Result<bool> {
    let is_dir = validate_entry_type(&entry)?;
    let rel_path = entry.path()?.to_path_buf();
    let target = resolve_target_path(canonical_dest, &rel_path)?;
    // SQLite builds the index of the WAL again, and one of another process does not fit.
    if is_database_sidecar(&rel_path.to_string_lossy(), "-shm") {
        return Ok(false);
    }
    extract_entry(entry, &target, is_dir)
}

/// Unpacks a gzipped tar archive into `dest_dir` with path traversal protections. The archive has
/// no size limit of its own, so a decompression bomb stops at the end of `room`.
pub(super) fn unpack_tar_gz(
    mut archive: impl Read,
    dest_dir: &Path,
    room: &mut DiskRoom,
) -> anyhow::Result<usize> {
    let canonical_dest = dest_dir
        .canonicalize()
        .unwrap_or_else(|_| dest_dir.to_path_buf());
    let mut tar = tar::Archive::new(GzDecoder::new(&mut archive));
    let mut file_count = 0;
    for entry in tar.entries()? {
        let entry = entry?;
        room.take(entry.size().saturating_add(ENTRY_OVERHEAD))?;
        if unpack_single_entry(entry, &canonical_dest)? {
            file_count += 1;
        }
    }
    // The tar reader stops before the end of the bundle. Only the last chunk proves that the
    // bundle is complete.
    std::io::copy(&mut archive, &mut std::io::sink())?;
    Ok(file_count)
}

fn sanitize_relative_path(path: &Path) -> anyhow::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        if let std::path::Component::Normal(c) = component {
            clean.push(c);
        }
    }
    if clean.as_os_str().is_empty() {
        anyhow::bail!("invalid archive path");
    }
    Ok(clean)
}

fn dr_backup_id() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut bytes = [0u8; 6];
    let rng = SystemRandom::new();
    if rng.fill(&mut bytes).is_err() {
        bytes = rand::random();
    }
    let rand_suffix: String = bytes.iter().map(|b| char::from(b'a' + (b % 26))).collect();
    format!("dr-{now}-{rand_suffix}")
}

/// Directory path under `config_dir` where disaster recovery backups are stored.
pub fn dr_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(DISASTER_RECOVERY_DIR)
}

/// Creates an encrypted disaster recovery backup on this server.
pub async fn create_dr_backup(
    config_dir: &Path,
    passphrase: Option<&str>,
    include_backups: bool,
) -> anyhow::Result<DisasterRecoveryBackupEntry> {
    let pass = required_passphrase(passphrase)?;
    let id = dr_backup_id();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let bundle_path = dr_dir(config_dir).join(format!("{id}.r3bundle"));
    let bundle = write_bundle(config_dir, &bundle_path, pass, include_backups).await?;

    let entry = DisasterRecoveryBackupEntry {
        id,
        created_at: now,
        size: bundle.size,
        sha256: bundle.sha256,
        encrypted: true,
        s3_replicated: false,
        files_count: bundle.files_count,
    };

    keep_listed(config_dir, &entry, &bundle_path).await?;

    Ok(entry)
}

/// Stores the entry of a backup beside its bundle, so the list shows it.
pub(super) async fn write_manifest(
    config_dir: &Path,
    entry: &DisasterRecoveryBackupEntry,
) -> anyhow::Result<()> {
    let path = dr_dir(config_dir).join(format!("{}.json", entry.id));
    let json = serde_json::to_string_pretty(entry)?;
    crate::config::file::write_atomic(&path, json).await
}

/// Lists all disaster recovery backups in `config_dir`, newest first.
pub async fn list_dr_backups(
    config_dir: &Path,
) -> anyhow::Result<Vec<DisasterRecoveryBackupEntry>> {
    let dir = dr_dir(config_dir);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut list = Vec::new();
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        match read_manifest(&path) {
            Ok(entry) => list.push(entry),
            // One damaged backup must not hide the others.
            Err(err) => tracing::warn!(
                err = format!("{err:#}"),
                path = %path.display(),
                "the list leaves out a disaster recovery backup that it cannot read"
            ),
        }
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    Ok(list)
}

fn read_manifest(path: &Path) -> anyhow::Result<DisasterRecoveryBackupEntry> {
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

/// Validates that a disaster recovery backup ID strictly conforms to expected alphanumeric format.
pub fn validate_dr_backup_id(id: &str) -> anyhow::Result<()> {
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        Err(r3v3rs3_api::error::Error::InvalidShortId { id: id.to_string() }.into())
    }
}

/// The bundle path of an existing backup; an unknown id is `BackupNotFound`.
pub(super) fn existing_bundle(config_dir: &Path, id: &str) -> anyhow::Result<PathBuf> {
    validate_dr_backup_id(id)?;
    let path = dr_dir(config_dir).join(format!("{id}.r3bundle"));
    if path.is_file() {
        Ok(path)
    } else {
        Err(r3v3rs3_api::error::Error::BackupNotFound { id: id.to_string() }.into())
    }
}

/// Opens the raw encrypted `.r3bundle` of a backup for a download, with its size.
pub async fn open_dr_backup(config_dir: &Path, id: &str) -> anyhow::Result<(tokio::fs::File, u64)> {
    let path = existing_bundle(config_dir, id)?;
    let file = tokio::fs::File::open(&path)
        .await
        .with_context(|| format!("cannot read {}", path.display()))?;
    let size = file.metadata().await?.len();
    Ok((file, size))
}

/// Deletes a backup and its manifest. A bundle from an older release may have no manifest.
pub async fn delete_dr_backup(config_dir: &Path, id: &str) -> anyhow::Result<()> {
    let bundle = existing_bundle(config_dir, id)?;
    fs::remove_file(&bundle).with_context(|| format!("cannot remove {}", bundle.display()))?;
    let manifest = dr_dir(config_dir).join(format!("{id}.json"));
    match fs::remove_file(&manifest) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(anyhow::Error::new(err).context(format!("cannot remove {}", manifest.display())))
        }
        _ => Ok(()),
    }
}

/// The trimmed passphrase of a request; a missing or blank one is the client's error.
pub(super) fn required_passphrase(passphrase: Option<&str>) -> anyhow::Result<&str> {
    passphrase
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| r3v3rs3_api::error::Error::DisasterRecoveryPassphraseRequired.into())
}

/// Copies the bundle of a command to the S3 target that the operator asked for. Returns
/// whether the bundle has a copy.
async fn copy_to_s3(
    s3: Option<&r3v3rs3_api::platform::S3Config>,
    id: &str,
    bundle: &Path,
) -> anyhow::Result<bool> {
    let Some(s3) = s3 else {
        return Ok(false);
    };
    upload_bundle(s3, id, bundle)
        .await
        .with_context(|| format!("{} has no S3 copy", bundle.display()))?;
    Ok(true)
}

/// The passphrase of a command, without the spaces around it.
fn cli_passphrase(passphrase: &str) -> anyhow::Result<&str> {
    let pass = passphrase.trim();
    anyhow::ensure!(!pass.is_empty(), "passphrase must not be empty");
    Ok(pass)
}

/// CLI entry point for creating a disaster recovery backup. The server can run meanwhile.
pub async fn run_cli_backup(
    config_dir: &Path,
    output: Option<&Path>,
    passphrase: &str,
    upload_s3: bool,
    include_backups: bool,
) -> anyhow::Result<(DisasterRecoveryBackupEntry, PathBuf)> {
    let pass = cli_passphrase(passphrase)?;
    // A missing target fails before the work, because the operator asked for the copy.
    let s3 = match upload_s3 {
        true => Some(read_s3_target(config_dir).await?),
        false => None,
    };
    let id = dr_backup_id();
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let dest_path = match output {
        Some(p) => p.to_path_buf(),
        None => dr_dir(config_dir).join(format!("{id}.r3bundle")),
    };
    let bundle = write_bundle(config_dir, &dest_path, pass, include_backups).await?;
    let mut entry = DisasterRecoveryBackupEntry {
        id,
        created_at: now,
        size: bundle.size,
        sha256: bundle.sha256,
        encrypted: true,
        s3_replicated: false,
        files_count: bundle.files_count,
    };
    // A bundle in the directory of the server is listed like one that the server made. A bundle
    // at a path of the operator is theirs to keep.
    let listed = output.is_none();
    if listed {
        // Before the copy: a failed copy leaves the bundle, and it must be in the list then.
        keep_listed(config_dir, &entry, &dest_path).await?;
    }
    entry.s3_replicated = copy_to_s3(s3.as_ref(), &entry.id, &dest_path).await?;
    note_the_copy(config_dir, listed, &entry).await?;

    Ok((entry, dest_path))
}

/// Writes the manifest of a listed backup again after its bundle got an S3 copy.
async fn note_the_copy(
    config_dir: &Path,
    listed: bool,
    entry: &DisasterRecoveryBackupEntry,
) -> anyhow::Result<()> {
    if listed && entry.s3_replicated {
        write_manifest(config_dir, entry).await?;
    }
    Ok(())
}

/// Writes the manifest of a bundle in the backup directory. Without its manifest the bundle is
/// never listed, so it must not stay behind.
async fn keep_listed(
    config_dir: &Path,
    entry: &DisasterRecoveryBackupEntry,
    bundle_path: &Path,
) -> anyhow::Result<()> {
    let Err(err) = write_manifest(config_dir, entry).await else {
        return Ok(());
    };
    fs::remove_file(bundle_path)
        .with_context(|| format!("cannot remove {}", bundle_path.display()))?;
    Err(err.context("cannot write the backup manifest"))
}

/// CLI entry point for restoring from a disaster recovery bundle. The server must not run.
pub async fn run_cli_restore(
    file_path: &Path,
    config_dir: &Path,
    passphrase: &str,
) -> anyhow::Result<usize> {
    let pass = cli_passphrase(passphrase)?;
    ensure_database_closed(config_dir).await?;
    let restored = stage_restore(config_dir, file_path, Some(pass))
        .await?
        .commit()?;
    apply_pending_restore(config_dir).await?;
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::super::dr_bundle::{open_bundle, tests::seal_old};
    use super::super::dr_restore::{discard_uploads, relative_files, stage_uploaded_restore};
    use super::*;
    use crate::config::sqlite::SqliteStorage;
    use futures::StreamExt as _;
    use r3v3rs3_api::error::Error;

    #[test]
    fn test_dr_backup_id_validation() {
        assert!(validate_dr_backup_id("dr-1698765432-abcdef").is_ok());
        assert!(validate_dr_backup_id("dr-test_1").is_ok());
        assert!(validate_dr_backup_id("../traverse").is_err());
        assert!(validate_dr_backup_id("foo/bar").is_err());
        assert!(validate_dr_backup_id("foo\\bar").is_err());
        assert!(validate_dr_backup_id("").is_err());
        assert!(validate_dr_backup_id("dr.r3bundle").is_err());
    }

    /// The files as a gzipped tar archive, as every release packs them.
    fn pack_tar_gz(files: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, content) in files {
            let mut header = Header::new_old();
            header.set_size(content.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            tar.append_data(&mut header, name, content.as_slice())?;
        }
        Ok(tar.into_inner()?.finish()?)
    }

    fn unpack(archive: &[u8], dir: &Path) -> anyhow::Result<usize> {
        unpack_tar_gz(archive, dir, &mut DiskRoom::with_reserve(dir, 0)?)
    }

    /// The files that a backup of `dir` holds.
    async fn collect_bundle_files(dir: &Path) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
        let out = Scratch::new(&format!("collect_{:08x}", rand::random::<u32>()));
        let bundle = out.path().join("state.r3bundle");
        write_bundle(dir, &bundle, PASS, false).await?;
        let mut tar = tar::Archive::new(GzDecoder::new(open_bundle(&bundle, PASS)?));
        let mut files = Vec::new();
        for entry in tar.entries()? {
            let mut entry = entry?;
            let mut content = Vec::new();
            entry.read_to_end(&mut content)?;
            files.push((entry.path()?.to_string_lossy().into_owned(), content));
        }
        Ok(files)
    }

    #[test]
    fn a_blank_passphrase_is_refused() {
        for blank in [None, Some(""), Some("   ")] {
            assert!(required_passphrase(blank).is_err(), "{blank:?}");
        }
    }

    /// The requirement: the server restores every backup that it creates. Neither the size of a
    /// file nor the number of files makes a backup that cannot be restored.
    #[tokio::test]
    async fn a_large_backup_restores() {
        const SIZE: u64 = 257 * 1024 * 1024;
        const FILES: usize = 5001;
        let source = stopped_state("large_source", "bundled").await;
        let certs = source.path().join("certs");
        fs::create_dir(&certs).unwrap();
        for i in 0..FILES {
            fs::write(certs.join(format!("{i}.pem")), b"CERT").unwrap();
        }
        let large = fs::File::create(certs.join("large.pem")).unwrap();
        large.set_len(SIZE).unwrap();
        let bundle = source.path().join("large.r3bundle");
        let written = write_bundle(source.path(), &bundle, PASS, false)
            .await
            .unwrap();

        let target = Scratch::new("large_target");
        let staged = stage_restore(target.path(), &bundle, Some(PASS))
            .await
            .unwrap();
        assert_eq!(staged.files(), written.files_count);
        assert!(staged.files() > FILES);
        let restored = target
            .path()
            .join(".disaster-recovery-staging/certs/large.pem");
        assert_eq!(fs::metadata(restored).unwrap().len(), SIZE);
    }

    /// The requirement: a backup leaves only its bundle, no decrypted copy of the database.
    #[tokio::test]
    async fn a_backup_leaves_no_other_file() {
        let source = stopped_state("leftover", "bundled").await;
        let before = all_files(source.path());
        // A killed process leaves its database copy.
        let snapshots = source.path().join(SNAPSHOT_DIR);
        fs::create_dir(&snapshots).unwrap();
        fs::write(snapshots.join("r3v3rs3.db"), b"left by a killed backup").unwrap();
        let bundle = source.path().join("state.r3bundle");
        write_bundle(source.path(), &bundle, PASS, false)
            .await
            .unwrap();
        fs::remove_file(bundle).unwrap();
        // SQLite creates an empty WAL and its index when it reads the database of a stopped server.
        let sqlite = ["r3v3rs3.db-wal", "r3v3rs3.db-shm"];
        let mut after = all_files(source.path());
        after.retain(|name, content| {
            !sqlite.contains(&name.as_str()) && before.get(name) != Some(content)
        });
        let left: Vec<_> = after
            .iter()
            .map(|(name, content)| (name, content.len()))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// The requirement: every backup that reports success restores, also when the panel and the
    /// command create backups at the same time.
    #[tokio::test]
    async fn backups_at_the_same_time_all_restore() {
        let source = stopped_state("parallel", "bundled").await;
        let bundles: Vec<_> = (0..8)
            .map(|i| source.path().join(format!("{i}.r3bundle")))
            .collect();
        let writes = bundles
            .iter()
            .map(|bundle| write_bundle(source.path(), bundle, PASS, false));
        for written in futures::future::join_all(writes).await {
            written.unwrap();
        }
        for bundle in &bundles {
            let target = Scratch::new("parallel_target");
            run_cli_restore(bundle, target.path(), PASS).await.unwrap();
            assert_eq!(markers(target.path()).await, ["bundled"]);
        }
    }

    /// The requirement: a reported backup can be restored. A wrong directory and a database whose
    /// key is lost make no backup and stay as they are.
    #[tokio::test]
    async fn a_directory_that_cannot_be_restored_makes_no_backup() {
        let empty = Scratch::new("no_state");
        let certs_only = Scratch::new("certs_only");
        fs::create_dir(certs_only.path().join("certs")).unwrap();
        fs::write(certs_only.path().join("certs/site.pem"), b"CERT").unwrap();
        let without_key = stopped_state("lost_key", "bundled").await;
        fs::remove_file(without_key.path().join("r3v3rs3.key")).unwrap();
        for source in [&empty, &certs_only, &without_key] {
            let before = all_files(source.path());
            let entries = fs::read_dir(source.path()).unwrap().count();
            let result = run_cli_backup(source.path(), None, PASS, false, false).await;
            assert!(result.is_err(), "{} made a backup", source.path().display());
            assert!(all_files(source.path()) == before);
            assert_eq!(fs::read_dir(source.path()).unwrap().count(), entries);
        }
    }

    /// `r3-server disaster-recovery backup` without `--output` stores the bundle in the backup
    /// directory of the server. The panel, the API, MCP and `r3 dr list` must show it, or the
    /// operator cannot see, download or delete a backup that uses the disk. A bundle at a path
    /// of the operator is not a backup of the server.
    #[tokio::test]
    async fn a_command_line_backup_in_the_server_directory_is_listed() {
        let source = stopped_state("cli_listed", "bundled").await;
        let (entry, path) = run_cli_backup(source.path(), None, PASS, false, false)
            .await
            .unwrap();
        assert!(
            path.starts_with(dr_dir(source.path())),
            "{}",
            path.display()
        );
        let listed = list_dr_backups(source.path()).await.unwrap();
        assert_eq!(listed, vec![entry]);

        let elsewhere = Scratch::new("cli_elsewhere");
        let output = elsewhere.path().join("mine.r3bundle");
        run_cli_backup(source.path(), Some(&output), PASS, false, false)
            .await
            .unwrap();
        assert!(output.is_file());
        assert_eq!(list_dr_backups(source.path()).await.unwrap().len(), 1);
    }

    fn write_file(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// The files of `dir` below `backups/`.
    fn backups_in(dir: &Path) -> Vec<(String, String)> {
        all_files(dir)
            .into_iter()
            .filter(|(name, _)| name.starts_with("backups/"))
            .map(|(name, content)| (name, String::from_utf8(content).unwrap()))
            .collect()
    }

    async fn restored(source: &Path, target: &Path, include_backups: bool) {
        let bundle = source.join("state.r3bundle");
        write_bundle(source, &bundle, PASS, include_backups)
            .await
            .unwrap();
        run_cli_restore(&bundle, target, PASS).await.unwrap();
    }

    /// The requirement: a bundle holds the local database and volume backups only when the
    /// operator asks for them. A restore adds them to the backups of the target. The files that a
    /// running job still writes are no backups.
    #[tokio::test]
    async fn the_local_backups_are_in_the_bundle_only_on_request() {
        let backups = [
            ("backups/.id-layout", "id"),
            ("backups/bcd-fgh/wal/1.wal.gz", "log"),
            ("backups/bcd-fgh/one.dump.gz", "dump"),
            ("backups/bcd-fgh/one.json", "manifest"),
            ("backups/volumes/bcd-fgh/data/two.tar.gz", "volume"),
        ]
        .map(|(name, content)| (name.to_string(), content.to_string()));
        let source = stopped_state("backups_source", "bundled").await;
        for (name, content) in &backups {
            write_file(source.path(), name, content);
        }
        write_file(source.path(), "backups/.tmp-1-2-3/dump", "unfinished");
        write_file(source.path(), "backups/bcd-fgh/.two.json.tmp", "unfinished");
        // An upgrade links the old app name to the directory of the app id.
        std::os::unix::fs::symlink("bcd-fgh", source.path().join("backups/shop")).unwrap();

        let target = Scratch::new("backups_target");
        write_file(target.path(), "backups/xyz-bcd/own.json", "own");
        let own = backups_in(target.path());
        restored(source.path(), target.path(), false).await;
        assert_eq!(backups_in(target.path()), own);

        restored(source.path(), target.path(), true).await;
        let mut expected = [backups.to_vec(), own].concat();
        expected.sort();
        assert_eq!(backups_in(target.path()), expected);
    }

    /// The requirement: a restore brings back every setting. The alert rules and the certificate
    /// monitor keep theirs in files of their own.
    #[tokio::test]
    async fn a_bundle_restores_the_monitor_settings() {
        let source = stopped_state("monitor_source", "bundled").await;
        let target = Scratch::new("monitor_target");
        for name in ["anomaly_rules.json", "ct_monitor.json"] {
            write_file(source.path(), name, name);
        }
        restored(source.path(), target.path(), false).await;
        for name in ["anomaly_rules.json", "ct_monitor.json"] {
            let content = fs::read_to_string(target.path().join(name)).unwrap_or_default();
            assert_eq!(content, name);
        }
    }

    /// Releases before the database kept the state in config files and had no key. Their backup
    /// restores, so the check of the state must not refuse it.
    #[tokio::test]
    async fn a_state_of_config_files_makes_a_backup_that_restores() {
        let source = Scratch::new("config_files");
        fs::write(source.path().join("config.toml"), b"").unwrap();
        let bundle = source.path().join("state.r3bundle");
        write_bundle(source.path(), &bundle, PASS, false)
            .await
            .unwrap();
        let target = Scratch::new("config_files_target");
        run_cli_restore(&bundle, target.path(), PASS).await.unwrap();
        assert!(target.path().join("r3v3rs3.db").is_file());
    }

    /// The requirement: an upload that a killed process left goes at the next start. The start
    /// removes the files of an upload that is still open here.
    #[tokio::test]
    async fn a_start_removes_an_interrupted_upload() {
        let target = stopped_state("upload_target", "live").await;
        let before = all_files(target.path());
        let (started, mut wait) = tokio::sync::mpsc::channel::<()>(1);
        let first = futures::stream::once(async { Ok::<_, std::io::Error>("R3DR".into()) });
        let stalled = futures::stream::once(async move {
            started.send(()).await.unwrap();
            std::future::pending().await
        });
        let body = Box::pin(first.chain(stalled));
        let upload = stage_uploaded_restore(target.path(), body, Some(PASS));
        tokio::select! {
            _ = upload => panic!("the upload ended"),
            _ = async {
                wait.recv().await.unwrap();
                assert!(all_files(target.path()) != before);
                discard_uploads(target.path());
                assert!(all_files(target.path()) == before);
            } => {}
        }
    }

    #[test]
    fn test_dr_bundle_tar_gz_pack_unpack() {
        let temp_dir = std::env::temp_dir().join(format!("r3dr_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let files = vec![
            ("config.toml".to_string(), b"key = 'value'".to_vec()),
            ("certs/site.pem".to_string(), b"CERT DATA".to_vec()),
        ];
        let archive = pack_tar_gz(&files).unwrap();
        let count = unpack(&archive, &temp_dir).unwrap();
        assert_eq!(count, 2);

        assert_eq!(
            fs::read_to_string(temp_dir.join("config.toml")).unwrap(),
            "key = 'value'"
        );
        assert_eq!(
            fs::read_to_string(temp_dir.join("certs/site.pem")).unwrap(),
            "CERT DATA"
        );
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_dr_bundle_enforces_0600_permissions_on_secret_keys() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = std::env::temp_dir().join(format!("r3dr_test_perm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let key_files = ["r3v3rs3.key", "r3v3rs3.key.new", "r3v3rs3.key.old"];
        let mut tar_bytes = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(enc);

            // Append the encryption keys with mode 0o644 (loose permissions)
            let key_data = b"supersecretkey123456";
            for name in key_files {
                let mut h1 = tar::Header::new_old();
                h1.set_size(key_data.len() as u64);
                h1.set_mode(0o644);
                h1.set_cksum();
                tar.append_data(&mut h1, name, &key_data[..]).unwrap();
            }

            // Append certs/mycert/key.pem with mode 0o777 (loose permissions)
            let mut h2 = tar::Header::new_old();
            h2.set_size(key_data.len() as u64);
            h2.set_mode(0o777);
            h2.set_cksum();
            tar.append_data(&mut h2, "certs/key.pem", &key_data[..])
                .unwrap();

            tar.into_inner().unwrap().finish().unwrap();
        }

        let count = unpack(&tar_bytes, &temp_dir).unwrap();
        assert_eq!(count, 4);

        for name in key_files {
            let m1 = fs::metadata(temp_dir.join(name)).unwrap();
            assert_eq!(m1.permissions().mode() & 0o777, 0o600, "{name}");
        }

        let m2 = fs::metadata(temp_dir.join("certs/key.pem")).unwrap();
        assert_eq!(m2.permissions().mode() & 0o777, 0o600);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_dr_bundle_rejects_symlink_and_unauthorized_files() {
        let temp_dir = std::env::temp_dir().join(format!("r3dr_test_sec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        // 1. Unauthorized path outside whitelist
        let files = vec![("cron.d/malicious".to_string(), b"echo evil".to_vec())];
        let archive = pack_tar_gz(&files).unwrap();
        assert!(unpack(&archive, &temp_dir).is_err());

        // 2. Symlink creation attempt
        let mut tar_bytes = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(enc);
            let mut header = tar::Header::new_old();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_cksum();
            tar.append_link(&mut header, "certs/symlink", "/etc")
                .unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        assert!(unpack(&tar_bytes, &temp_dir).is_err());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// A decompression bomb is a small file that fills the disk. The restore stops while the disk
    /// still has the reserve, also when the entries are empty.
    #[test]
    fn a_bundle_larger_than_the_free_space_is_refused() {
        const ROOM: u64 = 4 * 1024 * 1024;
        let large = vec![("config.toml".to_string(), vec![0; 2 * ROOM as usize])];
        let many: Vec<_> = (0..2000)
            .map(|i| (format!("certs/{i}.pem"), Vec::new()))
            .collect();
        for files in [large, many] {
            let dir = Scratch::new(&format!("bomb_{}", files.len()));
            let free = crate::platform::prune::get_disk_space(dir.path())
                .unwrap()
                .available_bytes;
            let mut room = DiskRoom::with_reserve(dir.path(), free - ROOM).unwrap();
            let archive = pack_tar_gz(&files).unwrap();
            let err = unpack_tar_gz(archive.as_slice(), dir.path(), &mut room).unwrap_err();
            assert!(err.to_string().contains("would keep less than"), "{err}");
            assert!(!dir.path().join("config.toml").exists());
        }
    }

    #[tokio::test]
    async fn test_atomic_db_snapshot_and_collect_bundle_files() {
        let temp_dir = std::env::temp_dir().join(format!("r3dr_test_db_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let db_path = temp_dir.join("r3v3rs3.db");
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE test_data (id INTEGER PRIMARY KEY, val TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO test_data (val) VALUES ('uncheckpointed_wal_row')")
            .execute(&pool)
            .await
            .unwrap();
        let _ = pool.close().await;

        // Create a dummy .db-shm file and config.toml
        fs::write(temp_dir.join("r3v3rs3.db-shm"), b"dummy shm").unwrap();
        fs::write(temp_dir.join("config.toml"), b"key = 'val'").unwrap();
        fs::write(temp_dir.join("r3v3rs3.key"), b"dummy key").unwrap();

        let files = collect_bundle_files(&temp_dir).await.unwrap();
        let filenames: Vec<String> = files.into_iter().map(|(name, _)| name).collect();

        assert!(filenames.contains(&"r3v3rs3.db".to_string()));
        assert!(filenames.contains(&"config.toml".to_string()));
        assert!(!filenames.contains(&"r3v3rs3.db-shm".to_string()));
        assert!(!filenames.contains(&"r3v3rs3.db-wal".to_string()));

        let _ = fs::remove_dir_all(&temp_dir);
    }

    /// A fresh directory under the system temp dir, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("r3dr_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The running server keeps its pool open, and a reader can hold the WAL so a checkpoint
    /// cannot finish. The bundled database must still hold every committed row.
    #[tokio::test]
    async fn the_bundled_database_holds_rows_still_in_the_wal() {
        let temp_dir = Scratch::new("wal_rows");
        let db_path = temp_dir.path().join("r3v3rs3.db");
        fs::write(temp_dir.path().join("r3v3rs3.key"), b"dummy key").unwrap();
        let options = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
        let pool = SqlitePool::connect_with(options).await.unwrap();
        sqlx::query("PRAGMA wal_autocheckpoint = 0")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (v TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES ('first')")
            .execute(&pool)
            .await
            .unwrap();
        // An open read transaction pins the WAL, so `wal_checkpoint(TRUNCATE)` reports busy.
        let mut reader = pool.begin().await.unwrap();
        sqlx::query("SELECT count(*) FROM t")
            .execute(&mut *reader)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES ('in-wal')")
            .execute(&pool)
            .await
            .unwrap();

        let files = collect_bundle_files(temp_dir.path()).await.unwrap();
        reader.rollback().await.unwrap();
        pool.close().await;
        let (_, bytes) = files.iter().find(|(n, _)| n == "r3v3rs3.db").unwrap();
        let copy = temp_dir.path().join("copy.db");
        fs::write(&copy, bytes).unwrap();
        let copy_pool = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&copy))
            .await
            .unwrap();
        let rows: Vec<(String,)> = sqlx::query_as("SELECT v FROM t ORDER BY rowid")
            .fetch_all(&copy_pool)
            .await
            .unwrap();
        assert_eq!(rows, [("first".into(),), ("in-wal".into(),)]);
        copy_pool.close().await;
    }

    /// A file that cannot be read makes the backup fail instead of leaving it out silently.
    #[tokio::test]
    async fn an_unreadable_file_fails_the_backup() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp_dir = stopped_state("unreadable", "bundled").await;
        let certs = temp_dir.path().join("certs");
        fs::create_dir_all(&certs).unwrap();
        let key = certs.join("site.key");
        fs::write(&key, b"key").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&key).is_ok() {
            // Root reads any file, so the case cannot be built; the CI test job is not root.
            return;
        }
        let result = collect_bundle_files(temp_dir.path()).await;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err(), "a backup left out {}", key.display());
    }

    const PASS: &str = "restore-passphrase";

    /// An open server state whose only marker row is `value`. The state is still in the WAL, as in
    /// a running server before its first checkpoint.
    async fn open_state(dir: &Path, value: &str) -> SqliteStorage {
        let storage = SqliteStorage::open(dir).await.unwrap();
        sqlx::query("CREATE TABLE marker (v TEXT)")
            .execute(storage.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO marker VALUES (?)")
            .bind(value)
            .execute(storage.pool())
            .await
            .unwrap();
        storage
    }

    /// A server state on disk after a clean stop.
    async fn stopped_state(name: &str, value: &str) -> Scratch {
        let dir = Scratch::new(name);
        open_state(dir.path(), value).await.pool().close().await;
        dir
    }

    /// The files that a server leaves when it stops without closing its database.
    async fn crashed_files(name: &str, value: &str) -> Vec<(String, Vec<u8>)> {
        let dir = Scratch::new(name);
        let storage = open_state(dir.path(), value).await;
        let files = [
            "r3v3rs3.db",
            "r3v3rs3.db-wal",
            "r3v3rs3.db-shm",
            "r3v3rs3.key",
        ]
        .map(|file| (file.to_string(), fs::read(dir.path().join(file)).unwrap()));
        storage.pool().close().await;
        files.to_vec()
    }

    /// The marker rows that a server reads after its start on `dir`.
    async fn markers(dir: &Path) -> Vec<String> {
        let storage = SqliteStorage::open(dir).await.unwrap();
        let rows = sqlx::query_scalar("SELECT v FROM marker ORDER BY rowid")
            .fetch_all(storage.pool())
            .await
            .unwrap();
        storage.pool().close().await;
        rows
    }

    /// The files as a bundle in the format `version`.
    fn bundle_of(version: u8, files: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
        let archive = pack_tar_gz(files)?;
        if version < 3 {
            return Ok(seal_old(version, &archive, PASS));
        }
        let mut bundle = BundleWriter::new(Vec::new(), PASS)?;
        bundle.write_all(&archive)?;
        Ok(bundle.finish()?)
    }

    /// Restores the files as a bundle with the command of the server binary.
    async fn restore_files(
        version: u8,
        files: &[(String, Vec<u8>)],
        dir: &Path,
    ) -> anyhow::Result<usize> {
        let bundle = bundle_of(version, files)?;
        let source = Scratch::new(&format!(
            "bundle_{}",
            hex::encode(rand::random::<[u8; 4]>())
        ));
        let path = source.path().join("state.r3bundle");
        fs::write(&path, bundle)?;
        run_cli_restore(&path, dir, PASS).await
    }

    fn all_files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        relative_files(dir)
            .unwrap()
            .into_iter()
            .map(|file| {
                let content = fs::read(dir.join(&file)).unwrap();
                (file.to_string_lossy().into_owned(), content)
            })
            .collect()
    }

    /// SQLite: a WAL belongs to one database file, and a WAL of another file corrupts it
    /// (https://www.sqlite.org/howtocorrupt.html, 1.4). The restored state is the bundled one.
    #[tokio::test]
    async fn a_restore_drops_the_wal_of_the_old_database() {
        let source = stopped_state("wal_source", "bundled").await;
        let files = collect_bundle_files(source.path()).await.unwrap();
        let target = Scratch::new("wal_target");
        for (name, bytes) in crashed_files("wal_crashed", "old").await {
            fs::write(target.path().join(name), bytes).unwrap();
        }

        restore_files(3, &files, target.path()).await.unwrap();
        assert_eq!(markers(target.path()).await, ["bundled"]);
    }

    /// The requirement: a refused bundle changes nothing. Its entries before the bad one are
    /// valid, and a bundle without a server state must not replace one with nothing.
    #[tokio::test]
    async fn a_refused_bundle_changes_no_file() {
        let source = stopped_state("refused_source", "bundled").await;
        let state = collect_bundle_files(source.path()).await.unwrap();
        let mut bad_path = state.clone();
        bad_path.push(("cron.d/evil".to_string(), b"evil".to_vec()));
        // A file in the place of the backup directory would stop every later backup.
        let mut bad_backups = state.clone();
        bad_backups.push(("backups".to_string(), b"evil".to_vec()));
        let without_key: Vec<_> = state
            .into_iter()
            .filter(|(n, _)| n.ends_with(".db"))
            .collect();
        let certs_only = vec![("certs/site.pem".to_string(), b"CERT".to_vec())];
        let target = stopped_state("refused_target", "live").await;
        let before = all_files(target.path());

        for files in [bad_path, bad_backups, without_key, certs_only, Vec::new()] {
            let names: Vec<_> = files.iter().map(|(name, _)| name.clone()).collect();
            for version in [2, 3] {
                let result = restore_files(version, &files, target.path()).await;
                assert!(result.is_err(), "{names:?} was restored");
                assert!(
                    all_files(target.path()) == before,
                    "{names:?} changed a file"
                );
            }
        }
        assert_eq!(markers(target.path()).await, ["live"]);
    }

    /// The requirement: a bundle that holds no usable server state is a wrong file of the caller
    /// (400), not a failure of the server (500).
    #[tokio::test]
    async fn a_bundle_without_a_usable_state_is_refused_by_name() {
        let source = stopped_state("unusable_source", "bundled").await;
        let without_key: Vec<_> = collect_bundle_files(source.path())
            .await
            .unwrap()
            .into_iter()
            .filter(|(n, _)| n.ends_with(".db"))
            .collect();
        assert_eq!(without_key.len(), 1);
        let certs_only = vec![("certs/site.pem".to_string(), b"CERT".to_vec())];
        let target = stopped_state("unusable_target", "live").await;

        for files in [without_key, certs_only, Vec::new()] {
            let refused = restore_files(3, &files, target.path()).await.unwrap_err();
            let error = refused.downcast_ref::<Error>();
            assert!(
                matches!(error, Some(Error::DisasterRecoveryBundleRefused)),
                "{refused:#}"
            );
        }
        assert_eq!(markers(target.path()).await, ["live"]);
    }

    /// Releases before v3.1.0 put the WAL and its index into the bundle of a running server.
    #[tokio::test]
    async fn a_bundle_of_an_old_release_restores_the_rows_of_its_wal() {
        let files = crashed_files("old_release", "in-wal").await;
        let target = stopped_state("old_release_target", "live").await;

        restore_files(1, &files, target.path()).await.unwrap();
        assert!(!target.path().join("r3v3rs3.db-wal").exists());
        assert!(!target.path().join("r3v3rs3.db-shm").exists());
        assert_eq!(markers(target.path()).await, ["in-wal"]);
    }

    /// Older releases named the database `platform.db`. Its state replaces the newer database of
    /// the target, because the restored state is the bundled one.
    #[tokio::test]
    async fn a_bundle_with_the_old_database_name_replaces_the_state() {
        let source = stopped_state("old_name_source", "bundled").await;
        let files: Vec<_> = collect_bundle_files(source.path())
            .await
            .unwrap()
            .into_iter()
            .map(|(name, bytes)| (name.replace("r3v3rs3.", "platform."), bytes))
            .collect();
        let target = stopped_state("old_name_target", "live").await;

        restore_files(2, &files, target.path()).await.unwrap();
        assert_eq!(markers(target.path()).await, ["bundled"]);
    }

    /// The end of the archive comes before the end of the bundle. A cut there must not pass, and
    /// it must change nothing.
    #[tokio::test]
    async fn a_bundle_without_its_last_chunk_changes_no_file() {
        const SEALED_CHUNK: usize = 1024 * 1024 + 16;
        const HEADER: usize = 28;
        let source = stopped_state("cut_source", "bundled").await;
        let archive = pack_tar_gz(&collect_bundle_files(source.path()).await.unwrap()).unwrap();
        let mut writer = BundleWriter::new(Vec::new(), PASS).unwrap();
        // The archive ends in the first of three chunks, so its reader never sees the cut.
        assert!(archive.len() < 1024 * 1024);
        writer.write_all(&archive).unwrap();
        writer.write_all(&vec![0; 2 * 1024 * 1024]).unwrap();
        let whole = writer.finish().unwrap();
        let target = stopped_state("cut_target", "live").await;
        let before = all_files(target.path());

        let path = source.path().join("cut.r3bundle");
        fs::write(&path, &whole[..HEADER + 2 * SEALED_CHUNK]).unwrap();
        let result = run_cli_restore(&path, target.path(), PASS).await;
        assert!(result.is_err());
        assert!(all_files(target.path()) == before);
    }

    /// SQLite: a database file must not be replaced while a connection is open
    /// (https://www.sqlite.org/howtocorrupt.html, 4.2). The command refuses a running server.
    #[tokio::test]
    async fn a_restore_is_refused_while_the_database_is_open() {
        let source = stopped_state("open_source", "bundled").await;
        let files = collect_bundle_files(source.path()).await.unwrap();
        let target = Scratch::new("open_target");
        let running = open_state(target.path(), "live").await;
        let before = all_files(target.path());

        let result = restore_files(3, &files, target.path()).await;
        let after = all_files(target.path());
        running.pool().close().await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("stop the server"), "{err}");
        assert!(before.keys().eq(after.keys()), "{:?}", after.keys());
        assert_eq!(markers(target.path()).await, ["live"]);
    }

    /// The requirement: a restore that stops halfway, for example at a power loss, is completed
    /// by the next start. The files that were moved before the stop are part of it. The old server
    /// can leave rows in its WAL, and they must not come back.
    #[tokio::test]
    async fn an_interrupted_restore_is_completed_by_the_next_start() {
        let source = stopped_state("halfway_source", "bundled").await;
        let mut files = collect_bundle_files(source.path()).await.unwrap();
        files.push(("certs/site.pem".to_string(), b"CERT".to_vec()));
        let bundle = source.path().join("state.r3bundle");
        fs::write(&bundle, bundle_of(3, &files).unwrap()).unwrap();
        let target = Scratch::new("halfway_target");
        for (name, bytes) in crashed_files("halfway_crash", "live").await {
            fs::write(target.path().join(name), bytes).unwrap();
        }
        let staged = stage_restore(target.path(), &bundle, Some(PASS))
            .await
            .unwrap();
        staged.commit().unwrap();
        let pending = target.path().join(".disaster-recovery-pending");
        // No file replaces a directory, so the restore stops here, after it moved the database.
        let obstacle = target.path().join("certs/site.pem");
        fs::create_dir_all(&obstacle).unwrap();
        apply_pending_restore(target.path()).await.unwrap_err();
        assert!(!pending.join(DATABASE_FILE).exists());
        assert!(pending.join("certs/site.pem").exists());
        fs::remove_dir(&obstacle).unwrap();

        apply_pending_restore(target.path()).await.unwrap();
        assert_eq!(fs::read(&obstacle).unwrap(), b"CERT");
        assert_eq!(
            fs::read(target.path().join("r3v3rs3.key")).unwrap(),
            fs::read(source.path().join("r3v3rs3.key")).unwrap()
        );
        assert_eq!(markers(target.path()).await, ["bundled"]);
        assert!(!pending.exists());
    }

    #[test]
    fn test_dr_backup_id_is_random_and_unique() {
        let id1 = dr_backup_id();
        let id2 = dr_backup_id();
        assert_ne!(id1, id2);
        assert!(id1.starts_with("dr-"));
        let suffix1 = id1.split('-').nth(2).unwrap();
        let suffix2 = id2.split('-').nth(2).unwrap();
        assert_eq!(suffix1.len(), 6);
        assert_eq!(suffix2.len(), 6);
        assert_ne!(suffix1, "aaaaaa");
        assert_ne!(suffix2, "aaaaaa");
        assert!(suffix1.chars().all(|c| c.is_ascii_lowercase()));
    }
}
