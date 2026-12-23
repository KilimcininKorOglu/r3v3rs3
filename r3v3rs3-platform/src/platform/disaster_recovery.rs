//! Disaster recovery: encrypted bundle creation, S3 replication, and full restoration.
//!
//! A disaster recovery bundle packages the complete platform state: server configuration,
//! ports, proxies, access lists, ACME certificates, user accounts, platform.db (SQLite database),
//! platform secrets key, and cluster sealing keys into an AES-256-GCM encrypted `.r3bundle`.

use super::dr_restore::{apply_pending_restore, ensure_database_closed, stage_restore};
use crate::config::{DATABASE_FILE, KEY_FILE, KEY_FILE_NEW, KEY_FILE_OLD};
use anyhow::{Context as _, anyhow};
use argon2::Argon2;
use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use r3v3rs3_api::platform::DisasterRecoveryBackupEntry;
use sha2::{Digest, Sha256};
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tar::Header;

const DR_MAGIC: &[u8; 4] = b"R3DR";
const DR_VERSION: u8 = 2;
pub const SALT_LEN: usize = 16;
const AAD_BYTES: &[u8] = b"r3v3rs3-disaster-recovery";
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
];

const SUBDIRS: &[&str] = &["certs", "keys"];

/// The database of the server and the one of older releases.
pub(super) const DATABASES: [&str; 2] = [DATABASE_FILE, "platform.db"];

/// Tells whether the bundle entry holds server state: a database, or a config file of a release
/// that had none.
pub(super) fn is_state_file(name: &str) -> bool {
    ROOT_CONFIG_FILES.contains(&name) && (name.ends_with(".db") || name.ends_with(".toml"))
}

/// Derives a 32-byte AES-256 key from a passphrase and salt using Argon2id.
pub fn derive_dr_key(passphrase: &str, salt: &[u8; SALT_LEN]) -> anyhow::Result<[u8; 32]> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("failed to derive key with Argon2id: {e}"))?;
    Ok(key)
}

/// Legacy V1 key derivation using iterated SHA-256 (supported for backwards compatibility when decrypting).
fn derive_dr_key_v1(passphrase: &str, salt: &[u8; SALT_LEN]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"R3DR-KDF-V1");
    hasher.update(salt);
    hasher.update(passphrase.as_bytes());
    let mut round = hasher.finalize();
    for i in 0..10_000u32 {
        let mut h = Sha256::new();
        h.update(round);
        h.update(i.to_le_bytes());
        h.update(salt);
        h.update(passphrase.as_bytes());
        round = h.finalize();
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&round);
    key
}

/// Encrypts raw bundle bytes with AES-256-GCM and prepends the magic header, version, salt, and nonce.
pub fn encrypt_dr_bundle(payload: &[u8], passphrase: &str) -> anyhow::Result<Vec<u8>> {
    let pass = passphrase.trim();
    if pass.is_empty() {
        anyhow::bail!("passphrase must not be empty");
    }
    let random = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    random
        .fill(&mut salt)
        .map_err(|_| anyhow!("failed to generate random salt"))?;
    let key_bytes = derive_dr_key(pass, &salt)?;
    let key =
        UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|_| anyhow!("invalid encryption key"))?;
    let safe_key = LessSafeKey::new(key);
    let mut nonce = [0u8; NONCE_LEN];
    random
        .fill(&mut nonce)
        .map_err(|_| anyhow!("failed to generate random nonce"))?;
    let mut body = payload.to_vec();
    safe_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD_BYTES),
            &mut body,
        )
        .map_err(|_| anyhow!("failed to encrypt disaster recovery bundle"))?;
    Ok([DR_MAGIC.as_slice(), &[DR_VERSION], &salt, &nonce, &body].concat())
}

/// Decrypts an encrypted `.r3bundle` into its raw `.tar.gz` payload.
pub fn decrypt_dr_bundle(bundle: &[u8], passphrase: &str) -> anyhow::Result<Vec<u8>> {
    let pass = passphrase.trim();
    if pass.is_empty() {
        anyhow::bail!("passphrase must not be empty");
    }
    let min_len = 4 + 1 + SALT_LEN + NONCE_LEN + 16;
    if bundle.len() < min_len {
        anyhow::bail!("disaster recovery bundle is too short");
    }
    if &bundle[0..4] != DR_MAGIC {
        anyhow::bail!("invalid disaster recovery bundle magic bytes");
    }
    let version = bundle[4];
    if version != 1 && version != DR_VERSION {
        anyhow::bail!("unsupported disaster recovery bundle version: {version}");
    }
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&bundle[5..5 + SALT_LEN]);
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&bundle[5 + SALT_LEN..5 + SALT_LEN + NONCE_LEN]);
    let body_start = 5 + SALT_LEN + NONCE_LEN;
    let mut body = bundle[body_start..].to_vec();
    let key_bytes = if version == 1 {
        derive_dr_key_v1(pass, &salt)
    } else {
        derive_dr_key(pass, &salt)?
    };
    let key =
        UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|_| anyhow!("invalid decryption key"))?;
    let safe_key = LessSafeKey::new(key);
    let len = safe_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD_BYTES),
            &mut body,
        )
        .map_err(|_| anyhow!("invalid passphrase or corrupted disaster recovery bundle"))?
        .len();
    body.truncate(len);
    Ok(body)
}

/// A consistent copy of a live SQLite database. `VACUUM INTO` reads through SQLite, so rows
/// that are still in the WAL are included even while the server holds connections open.
async fn snapshot_db(db_path: &Path) -> anyhow::Result<Vec<u8>> {
    let snapshot = db_path.with_extension("db.dr-snapshot");
    if snapshot.exists() {
        fs::remove_file(&snapshot)?;
    }
    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePool::connect_with(options)
        .await
        .with_context(|| format!("cannot open {}", db_path.display()))?;
    let result = sqlx::query("VACUUM INTO ?")
        .bind(snapshot.to_string_lossy().into_owned())
        .execute(&pool)
        .await;
    pool.close().await;
    result.with_context(|| format!("cannot snapshot {}", db_path.display()))?;
    let bytes = fs::read(&snapshot);
    fs::remove_file(&snapshot)?;
    Ok(bytes?)
}

/// Collects root files and subdirectories from `config_dir` for the bundle. A file that exists
/// but cannot be read fails the backup, so a bundle never misses a key or a certificate.
pub async fn collect_bundle_files(config_dir: &Path) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    collect_root_files(config_dir, &mut files).await?;
    for subdir in SUBDIRS {
        let dir_path = config_dir.join(subdir);
        if dir_path.is_dir() {
            collect_dir_recursive(&dir_path, subdir, &mut files)?;
        }
    }
    Ok(files)
}

async fn collect_root_files(
    config_dir: &Path,
    files: &mut Vec<(String, Vec<u8>)>,
) -> anyhow::Result<()> {
    for filename in ROOT_CONFIG_FILES {
        if let Some(bytes) = read_root_file(&config_dir.join(filename)).await? {
            files.push(((*filename).to_string(), bytes));
        }
    }
    Ok(())
}

/// `None` when the file does not exist. The last step of a key rotation renames a key file, so it
/// can also go between the check and the read.
async fn read_root_file(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    if !path.is_file() {
        return Ok(None);
    }
    if path.extension().is_some_and(|extension| extension == "db") {
        return snapshot_db(path).await.map(Some);
    }
    match fs::read(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        bytes => bytes
            .map(Some)
            .with_context(|| format!("cannot read {}", path.display())),
    }
}

fn read_file(path: &Path) -> anyhow::Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

fn collect_dir_recursive(
    dir: &Path,
    prefix: &str,
    files: &mut Vec<(String, Vec<u8>)>,
) -> anyhow::Result<()> {
    let entries = fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))?;
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let rel_path = format!("{prefix}/{name}");
        if path.is_file() {
            files.push((rel_path, read_file(&path)?));
        } else if path.is_dir() {
            collect_dir_recursive(&path, &rel_path, files)?;
        }
    }
    Ok(())
}

/// Packs collected files into a gzipped tar archive.
pub fn pack_tar_gz(files: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mtime = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    {
        let enc = GzEncoder::new(&mut buf, Compression::default());
        let mut tar = tar::Builder::new(enc);
        for (name, content) in files {
            let mut header = Header::new_old();
            header.set_size(content.len() as _);
            header.set_mtime(mtime);
            header.set_mode(0o600);
            header.set_cksum();
            tar.append_data(&mut header, name, content.as_slice())?;
        }
        tar.into_inner()?.finish()?;
    }
    Ok(buf)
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
        SUBDIRS.contains(&first_str.as_ref())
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

pub const MAX_DR_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_DR_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_DR_ENTRY_COUNT: usize = 5000;

fn check_entry_limits(
    entry: &tar::Entry<impl std::io::Read>,
    entries_scanned: usize,
    total_unpacked_bytes: &mut u64,
) -> anyhow::Result<()> {
    if entries_scanned > MAX_DR_ENTRY_COUNT {
        anyhow::bail!("archive contains too many entries (exceeds limit of {MAX_DR_ENTRY_COUNT})");
    }
    let entry_size = entry.header().size()?;
    if entry_size > MAX_DR_ENTRY_BYTES {
        anyhow::bail!(
            "archive entry exceeds maximum allowed file size of {MAX_DR_ENTRY_BYTES} bytes"
        );
    }
    *total_unpacked_bytes = total_unpacked_bytes.saturating_add(entry_size);
    if *total_unpacked_bytes > MAX_DR_UNPACKED_BYTES {
        anyhow::bail!(
            "total uncompressed archive size exceeds limit of {MAX_DR_UNPACKED_BYTES} bytes"
        );
    }
    Ok(())
}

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

/// Unpacks a gzipped tar archive into `dest_dir` with path traversal protections.
pub fn unpack_tar_gz(archive_bytes: &[u8], dest_dir: &Path) -> anyhow::Result<usize> {
    let canonical_dest = dest_dir
        .canonicalize()
        .unwrap_or_else(|_| dest_dir.to_path_buf());
    let dec = GzDecoder::new(archive_bytes);
    let mut tar = tar::Archive::new(dec);
    let mut file_count = 0;
    let mut total_bytes = 0u64;
    let mut scanned = 0;
    for entry in tar.entries()? {
        let entry = entry?;
        scanned += 1;
        check_entry_limits(&entry, scanned, &mut total_bytes)?;
        if unpack_single_entry(entry, &canonical_dest)? {
            file_count += 1;
        }
    }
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

/// Creates an encrypted disaster recovery backup and optionally replicates it to S3.
pub async fn create_dr_backup(
    config_dir: &Path,
    passphrase: Option<&str>,
    upload_s3: bool,
    platform: Option<&crate::platform::Platform>,
) -> anyhow::Result<DisasterRecoveryBackupEntry> {
    let pass = required_passphrase(passphrase)?;
    let files = collect_bundle_files(config_dir).await?;
    let files_count = files.len();
    let tar_gz = pack_tar_gz(&files)?;
    let encrypted_bundle = encrypt_dr_bundle(&tar_gz, pass)?;
    let id = dr_backup_id();
    let sha256 = hex::encode(Sha256::digest(&encrypted_bundle));
    let size = encrypted_bundle.len() as u64;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let dir = dr_dir(config_dir);
    fs::create_dir_all(&dir)?;
    let bundle_path = dir.join(format!("{id}.r3bundle"));
    super::wal::write_atomic(&bundle_path, &encrypted_bundle).await?;

    let s3_replicated = if upload_s3 && let Some(p) = platform {
        replicate_to_s3(p, &id, &encrypted_bundle).await
    } else {
        false
    };

    let entry = DisasterRecoveryBackupEntry {
        id: id.clone(),
        created_at: now,
        size,
        sha256,
        encrypted: true,
        s3_replicated,
        files_count,
    };

    let manifest_path = dir.join(format!("{id}.json"));
    let manifest_json = serde_json::to_string_pretty(&entry)?;
    if let Err(err) = super::wal::write_atomic(&manifest_path, manifest_json.as_bytes()).await {
        // Without its manifest the bundle is never listed, so it must not stay behind.
        fs::remove_file(&bundle_path)
            .with_context(|| format!("cannot remove {}", bundle_path.display()))?;
        return Err(err.context("cannot write the backup manifest"));
    }

    Ok(entry)
}

async fn replicate_to_s3(
    platform: &crate::platform::Platform,
    id: &str,
    bundle_bytes: &[u8],
) -> bool {
    let Ok(config) = platform.backup_config().await else {
        return false;
    };
    let Some(s3) = config.s3 else {
        return false;
    };
    let Ok(Some(secret)) = platform.s3_secret().await else {
        return false;
    };
    let s3 = r3v3rs3_api::platform::S3Config {
        secret_key: secret,
        ..s3
    };
    let Ok(http_client) = platform.http().await else {
        return false;
    };
    let key = format!("disaster-recovery/{id}.r3bundle");
    super::s3::upload_key(http_client, &s3, &key, bundle_bytes.to_vec())
        .await
        .is_ok()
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
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Ok(text) = fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<DisasterRecoveryBackupEntry>(&text)
        {
            list.push(parsed);
        }
    }
    list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
    Ok(list)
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
fn existing_bundle(config_dir: &Path, id: &str) -> anyhow::Result<PathBuf> {
    validate_dr_backup_id(id)?;
    let path = dr_dir(config_dir).join(format!("{id}.r3bundle"));
    if path.is_file() {
        Ok(path)
    } else {
        Err(r3v3rs3_api::error::Error::BackupNotFound { id: id.to_string() }.into())
    }
}

/// Reads the raw encrypted `.r3bundle` of a backup.
pub async fn download_dr_backup(config_dir: &Path, id: &str) -> anyhow::Result<Vec<u8>> {
    let path = existing_bundle(config_dir, id)?;
    fs::read(&path).with_context(|| format!("cannot read {}", path.display()))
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

/// CLI entry point for creating a disaster recovery backup.
pub async fn run_cli_backup(
    config_dir: &Path,
    output: Option<&Path>,
    passphrase: &str,
    _upload_s3: bool,
) -> anyhow::Result<(DisasterRecoveryBackupEntry, PathBuf)> {
    let pass = passphrase.trim();
    if pass.is_empty() {
        anyhow::bail!("passphrase must not be empty");
    }
    let files = collect_bundle_files(config_dir).await?;
    let files_count = files.len();
    let tar_gz = pack_tar_gz(&files)?;
    let encrypted = encrypt_dr_bundle(&tar_gz, pass)?;
    let id = dr_backup_id();
    let sha256 = hex::encode(Sha256::digest(&encrypted));
    let size = encrypted.len() as u64;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let dest_path = match output {
        Some(p) => p.to_path_buf(),
        None => {
            let dir = dr_dir(config_dir);
            fs::create_dir_all(&dir)?;
            dir.join(format!("{id}.r3bundle"))
        }
    };

    super::wal::write_atomic(&dest_path, &encrypted).await?;

    let entry = DisasterRecoveryBackupEntry {
        id,
        created_at: now,
        size,
        sha256,
        encrypted: true,
        s3_replicated: false,
        files_count,
    };

    Ok((entry, dest_path))
}

/// CLI entry point for restoring from a disaster recovery bundle. The server must not run.
pub async fn run_cli_restore(
    file_path: &Path,
    config_dir: &Path,
    passphrase: &str,
) -> anyhow::Result<usize> {
    let pass = passphrase.trim();
    if pass.is_empty() {
        anyhow::bail!("passphrase must not be empty");
    }
    let bytes = fs::read(file_path)
        .with_context(|| format!("failed to read bundle file: {}", file_path.display()))?;
    ensure_database_closed(config_dir).await?;
    let restored = stage_restore(config_dir, &bytes, Some(pass))
        .await?
        .commit()?;
    apply_pending_restore(config_dir).await?;
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sqlite::SqliteStorage;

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

    #[test]
    fn test_dr_bundle_encrypt_decrypt_round_trip() {
        let plaintext = b"Hello r3v3rs3 disaster recovery test payload!";
        let passphrase = "my-secret-dr-passphrase";
        let encrypted = encrypt_dr_bundle(plaintext, passphrase).unwrap();
        assert_ne!(&encrypted[..], plaintext);
        assert_eq!(&encrypted[0..4], DR_MAGIC);

        // Correct passphrase
        let decrypted = decrypt_dr_bundle(&encrypted, passphrase).unwrap();
        assert_eq!(&decrypted, plaintext);

        // Wrong passphrase
        assert!(decrypt_dr_bundle(&encrypted, "wrong-passphrase").is_err());

        // Empty passphrase rejected
        assert!(encrypt_dr_bundle(plaintext, "").is_err());
        assert!(encrypt_dr_bundle(plaintext, "   ").is_err());
        assert!(decrypt_dr_bundle(&encrypted, "").is_err());
        assert!(decrypt_dr_bundle(&encrypted, "   ").is_err());
    }

    #[test]
    fn test_dr_bundle_decrypt_v1_backward_compatibility() {
        let plaintext = b"V1 backward compatibility payload!";
        let passphrase = "v1-legacy-passphrase";
        let salt = [42u8; SALT_LEN];
        let nonce = [7u8; NONCE_LEN];
        let key_bytes = derive_dr_key_v1(passphrase, &salt);
        let key = UnboundKey::new(&AES_256_GCM, &key_bytes).unwrap();
        let safe_key = LessSafeKey::new(key);
        let mut body = plaintext.to_vec();
        safe_key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(AAD_BYTES),
                &mut body,
            )
            .unwrap();
        let v1_bundle = [DR_MAGIC.as_slice(), &[1u8], &salt, &nonce, &body].concat();
        let decrypted = decrypt_dr_bundle(&v1_bundle, passphrase).unwrap();
        assert_eq!(&decrypted, plaintext);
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
        let count = unpack_tar_gz(&archive, &temp_dir).unwrap();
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

        let count = unpack_tar_gz(&tar_bytes, &temp_dir).unwrap();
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
        assert!(unpack_tar_gz(&archive, &temp_dir).is_err());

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
        assert!(unpack_tar_gz(&tar_bytes, &temp_dir).is_err());

        // 3. Decompression bomb / oversized file entry
        let mut bomb_bytes = Vec::new();
        {
            let enc =
                flate2::write::GzEncoder::new(&mut bomb_bytes, flate2::Compression::default());
            let mut tar = tar::Builder::new(enc);
            let mut header = tar::Header::new_old();
            header.set_size(MAX_DR_ENTRY_BYTES + 1024);
            header.set_cksum();
            tar.append_data(&mut header, "config.toml", std::io::empty())
                .unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        let err = unpack_tar_gz(&bomb_bytes, &temp_dir).unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeds maximum allowed file size"),
            "{err}"
        );

        let _ = fs::remove_dir_all(&temp_dir);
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
        let temp_dir = Scratch::new("unreadable");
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

    /// Restores the files as a bundle with the command of the server binary.
    async fn restore_files(files: &[(String, Vec<u8>)], dir: &Path) -> anyhow::Result<usize> {
        let bundle = encrypt_dr_bundle(&pack_tar_gz(files)?, PASS)?;
        let source = Scratch::new(&format!(
            "bundle_{}",
            hex::encode(rand::random::<[u8; 4]>())
        ));
        let path = source.path().join("state.r3bundle");
        fs::write(&path, bundle)?;
        run_cli_restore(&path, dir, PASS).await
    }

    fn all_files(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut files = Vec::new();
        collect_dir_recursive(dir, "", &mut files).unwrap();
        files.into_iter().collect()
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

        restore_files(&files, target.path()).await.unwrap();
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
        let without_key: Vec<_> = state
            .into_iter()
            .filter(|(n, _)| n.ends_with(".db"))
            .collect();
        let certs_only = vec![("certs/site.pem".to_string(), b"CERT".to_vec())];
        let target = stopped_state("refused_target", "live").await;
        let before = all_files(target.path());

        for files in [bad_path, without_key, certs_only, Vec::new()] {
            let names: Vec<_> = files.iter().map(|(name, _)| name.clone()).collect();
            let result = restore_files(&files, target.path()).await;
            assert!(result.is_err(), "{names:?} was restored");
            assert!(
                all_files(target.path()) == before,
                "{names:?} changed a file"
            );
        }
        assert_eq!(markers(target.path()).await, ["live"]);
    }

    /// Releases before v3.1.0 put the WAL and its index into the bundle of a running server.
    #[tokio::test]
    async fn a_bundle_of_an_old_release_restores_the_rows_of_its_wal() {
        let files = crashed_files("old_release", "in-wal").await;
        let target = stopped_state("old_release_target", "live").await;

        restore_files(&files, target.path()).await.unwrap();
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

        restore_files(&files, target.path()).await.unwrap();
        assert_eq!(markers(target.path()).await, ["bundled"]);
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

        let result = restore_files(&files, target.path()).await;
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
        let bundle = encrypt_dr_bundle(&pack_tar_gz(&files).unwrap(), PASS).unwrap();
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
