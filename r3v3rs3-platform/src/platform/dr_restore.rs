//! Restores a disaster recovery bundle in two steps, because SQLite does not allow the
//! replacement of a database file that a process has open.
//!
//! 1. `stage_restore` unpacks and checks the bundle in a directory of its own, so a refused bundle
//!    changes nothing. `StagedRestore::commit` leaves the result as the pending restore.
//! 2. `apply_pending_restore` moves the pending files into the config directory. It runs before
//!    the process opens the database. An interrupted run is completed by the next one.

use super::disaster_recovery::{
    DATABASES, RESTORE_RESERVE, existing_bundle, is_state_file, required_passphrase, unpack_tar_gz,
    validate_no_symlinks_in_path,
};
use super::dr_bundle::{open_bundle, unwrap_refusal};
use super::transfer::{DiskRoom, Scratch};
use super::volume_backup::receive;
use crate::audit::{AuditRecord, AuditStore as _, SqliteAuditStore};
use crate::config::DATABASE_FILE;
use crate::config::sqlite::SqliteStorage;
use anyhow::Context as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteLockingMode};
use sqlx::{ConnectOptions as _, Connection as _};
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tracing::{info, warn};

const STAGING_DIR: &str = ".disaster-recovery-staging";
const PENDING_DIR: &str = ".disaster-recovery-pending";
const UPLOAD_DIR: &str = ".disaster-recovery-upload";

/// Primary SQLite result codes: https://www.sqlite.org/rescode.html
const SQLITE_BUSY: i32 = 5;
const SQLITE_CORRUPT: i32 = 11;
const SQLITE_NOTADB: i32 = 26;

/// Only one restore uses the staging directory at a time.
static STAGING: Mutex<()> = Mutex::const_new(());

/// A directory for decrypted secrets, which only the server account can read. It goes with the
/// value.
pub(super) struct PrivateDir(pub(super) PathBuf);

impl PrivateDir {
    /// Creates the directory again when an earlier process left it.
    pub(super) fn create(path: PathBuf) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        remove_dir(&path)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        if let Err(err) = remove_dir(&self.0) {
            warn!("a directory with decrypted secrets stays: {err:#}");
        }
    }
}

/// A checked bundle that waits for its `commit`. Without it the bundle is dropped.
pub struct StagedRestore {
    config_dir: PathBuf,
    staging: PrivateDir,
    files: usize,
    _turn: MutexGuard<'static, ()>,
}

/// Unpacks and checks a bundle file next to the live files. The config directory keeps its state.
pub async fn stage_restore(
    config_dir: &Path,
    bundle: &Path,
    passphrase: Option<&str>,
) -> anyhow::Result<StagedRestore> {
    let passphrase = required_passphrase(passphrase)?.to_owned();
    let turn = STAGING.lock().await;
    let (config_dir, bundle) = (config_dir.to_owned(), bundle.to_owned());
    // The thread keeps the turn and the directory, because it goes on when the request is dropped.
    let staged =
        tokio::task::spawn_blocking(move || unpack_bundle(config_dir, &bundle, &passphrase, turn))
            .await??;
    open_staged_state(&staged.staging.0).await?;
    for file in relative_files(&staged.staging.0)? {
        validate_no_symlinks_in_path(&staged.config_dir, &file)?;
        ensure_same_file_system(&staged.config_dir, &file)?;
    }
    Ok(staged)
}

/// Refuses a file whose directory is a mount of another file system, such as a disk for the
/// backups. The start of the server moves the files with a rename, which cannot reach it, so the
/// server would not start again.
fn ensure_same_file_system(config_dir: &Path, file: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let root = fs::metadata(config_dir)?.dev();
    for parent in file.ancestors().skip(1) {
        let dir = config_dir.join(parent);
        if dir.is_dir() {
            anyhow::ensure!(
                fs::metadata(&dir)?.dev() == root,
                "{} is on another file system, so the restore cannot replace its files",
                dir.display()
            );
        }
    }
    Ok(())
}

fn unpack_bundle(
    config_dir: PathBuf,
    bundle: &Path,
    passphrase: &str,
    turn: MutexGuard<'static, ()>,
) -> anyhow::Result<StagedRestore> {
    let archive = open_bundle(bundle, passphrase)?;
    fs::create_dir_all(&config_dir)?;
    let staging = PrivateDir::create(config_dir.join(STAGING_DIR))?;
    let mut room = DiskRoom::with_reserve(&config_dir, RESTORE_RESERVE)?;
    let files = unpack_tar_gz(archive, &staging.0, &mut room).map_err(unwrap_refusal)?;
    Ok(StagedRestore {
        config_dir,
        staging,
        files,
        _turn: turn,
    })
}

/// Stages the restore of an uploaded bundle. The upload goes to the disk while it arrives.
pub async fn stage_uploaded_restore<S, E>(
    config_dir: &Path,
    upload: S,
    passphrase: Option<&str>,
) -> anyhow::Result<StagedRestore>
where
    S: futures::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    required_passphrase(passphrase)?;
    let scratch = Scratch::new(&config_dir.join(UPLOAD_DIR)).await?;
    let bundle = scratch.path("upload.r3bundle");
    let mut room = DiskRoom::with_reserve(config_dir, RESTORE_RESERVE)?;
    receive(upload, &bundle, &mut room).await?;
    stage_restore(config_dir, &bundle, passphrase).await
}

/// Removes the uploads that a killed process left. Call it while no other process serves the
/// panel of this config directory.
pub fn discard_uploads(config_dir: &Path) {
    if let Err(err) = remove_dir(&config_dir.join(UPLOAD_DIR)) {
        warn!("an interrupted upload of a backup stays: {err:#}");
    }
}

/// Stages the restore of a backup of this server.
pub async fn stage_backup_restore(
    config_dir: &Path,
    id: &str,
    passphrase: Option<&str>,
) -> anyhow::Result<StagedRestore> {
    required_passphrase(passphrase)?;
    let bundle = existing_bundle(config_dir, id)?;
    stage_restore(config_dir, &bundle, passphrase).await
}

/// Proves that the unpacked files hold a server state that opens.
async fn open_staged_state(staging: &Path) -> anyhow::Result<()> {
    // Without this check the open below would create an empty database with a new key.
    let has_state = relative_files(staging)?
        .iter()
        .any(|file| file.to_str().is_some_and(is_state_file));
    anyhow::ensure!(
        has_state,
        "the disaster recovery bundle holds no server state"
    );
    // The open applies the WAL of an old bundle, moves the files of older releases into the
    // database and refuses a database without its key.
    let storage = SqliteStorage::open(staging)
        .await
        .context("the database of the disaster recovery bundle does not open")?;
    storage.pool().close().await;
    Ok(())
}

impl StagedRestore {
    /// The number of files in the bundle.
    pub fn files(&self) -> usize {
        self.files
    }

    /// Writes the restore into the audit log of the bundle, because the restore replaces the
    /// audit log of the running server.
    pub async fn record_audit(
        &self,
        username: &str,
        client: Option<IpAddr>,
        record: AuditRecord,
    ) -> anyhow::Result<()> {
        let store = SqliteAuditStore::new(self.staging.0.join(DATABASE_FILE));
        let entry = record.into_entry(username, client, String::new());
        let written = store.append(&entry).await;
        store.close().await;
        written
    }

    /// Leaves the files as the pending restore, which replaces an earlier one.
    pub fn commit(self) -> anyhow::Result<usize> {
        for file in relative_files(&self.staging.0)? {
            sync_path(&self.staging.0.join(&file))?;
        }
        sync_parents(&self.staging.0)?;
        let pending = self.config_dir.join(PENDING_DIR);
        remove_dir(&pending)?;
        fs::rename(&self.staging.0, &pending)
            .with_context(|| format!("cannot create {}", pending.display()))?;
        sync_path(&self.config_dir)?;
        Ok(self.files)
    }
}

/// Tells whether a restore waits for the next start.
pub fn has_pending_restore(config_dir: &Path) -> std::io::Result<bool> {
    config_dir.join(PENDING_DIR).try_exists()
}

/// Moves the files of a pending restore into the config directory. Call it before the process
/// opens the database. Without a pending restore it does nothing.
pub async fn apply_pending_restore(config_dir: &Path) -> anyhow::Result<()> {
    if !has_pending_restore(config_dir)? {
        return Ok(());
    }
    let pending = config_dir.join(PENDING_DIR);
    ensure_database_closed(config_dir)
        .await
        .context("cannot apply the pending disaster recovery restore")?;
    if pending.join(DATABASE_FILE).try_exists()? {
        remove_old_wal(config_dir)?;
    }
    move_files(&pending, config_dir)?;
    remove_dir(&pending)?;
    info!("restored the server state from a disaster recovery bundle");
    Ok(())
}

/// Removes the WAL of the old database, because SQLite would replay it over the restored one.
fn remove_old_wal(config_dir: &Path) -> anyhow::Result<()> {
    for suffix in ["-wal", "-shm"] {
        remove_file(&config_dir.join(format!("{DATABASE_FILE}{suffix}")))?;
    }
    sync_path(config_dir)
}

/// Fails when a process has the database of the config directory open.
pub async fn ensure_database_closed(config_dir: &Path) -> anyhow::Result<()> {
    match open_database_file(config_dir).await? {
        Some(database) => anyhow::bail!(
            "another process uses {}; stop the server first",
            database.display()
        ),
        None => Ok(()),
    }
}

/// The database of the config directory that a process has open.
async fn open_database_file(config_dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    for name in DATABASES {
        let database = config_dir.join(name);
        if is_open(&database).await? {
            return Ok(Some(database));
        }
    }
    Ok(None)
}

/// Tells whether a process has the database open. SQLite gives the exclusive lock only when no
/// other connection exists, idle ones included.
async fn is_open(database: &Path) -> anyhow::Result<bool> {
    if !database.try_exists()? {
        return Ok(false);
    }
    let options = SqliteConnectOptions::new()
        .filename(database)
        .locking_mode(SqliteLockingMode::Exclusive)
        .busy_timeout(Duration::ZERO);
    let Err(err) = lock_exclusively(&options).await else {
        return Ok(false);
    };
    match primary_code(&err) {
        Some(SQLITE_BUSY) => Ok(true),
        // A restore replaces a damaged database, so it must not stop the restore.
        Some(SQLITE_CORRUPT | SQLITE_NOTADB) => Ok(false),
        _ => Err(err).with_context(|| format!("cannot check {}", database.display())),
    }
}

async fn lock_exclusively(options: &SqliteConnectOptions) -> sqlx::Result<()> {
    let mut connection = options.connect().await?;
    let locked = sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut connection)
        .await;
    let closed = connection.close().await;
    locked?;
    closed
}

/// The primary result code of an SQLite error, which is the low byte of its extended code.
fn primary_code(err: &sqlx::Error) -> Option<i32> {
    let code = err.as_database_error()?.code()?;
    Some(code.parse::<i32>().ok()? & 0xff)
}

fn move_files(from: &Path, to: &Path) -> anyhow::Result<()> {
    let files = relative_files(from)?;
    for file in &files {
        let target = to.join(file);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(from.join(file), &target)
            .with_context(|| format!("cannot replace {}", target.display()))?;
    }
    let parents: BTreeSet<PathBuf> = files
        .iter()
        .flat_map(|file| file.ancestors().skip(1))
        .map(|parent| to.join(parent))
        .collect();
    parents.iter().try_for_each(|parent| sync_path(parent))
}

/// The files below `dir` as paths relative to it.
pub(super) fn relative_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut open = vec![dir.to_owned()];
    while let Some(current) = open.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                open.push(entry.path());
            } else {
                files.push(entry.path().strip_prefix(dir)?.to_owned());
            }
        }
    }
    Ok(files)
}

/// Writes the entries of `dir` and of every directory below it to the disk.
fn sync_parents(dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_parents(&entry.path())?;
        }
    }
    sync_path(dir)
}

pub(super) fn sync_path(path: &Path) -> anyhow::Result<()> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("cannot sync {}", path.display()))
}

fn remove_dir(path: &Path) -> anyhow::Result<()> {
    ignore_missing(fs::remove_dir_all(path), path)
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    ignore_missing(fs::remove_file(path), path)
}

fn ignore_missing(removed: std::io::Result<()>, path: &Path) -> anyhow::Result<()> {
    match removed {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}
