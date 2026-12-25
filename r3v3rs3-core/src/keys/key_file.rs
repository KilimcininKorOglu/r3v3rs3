//! The files of the cluster encryption keys. A file holds one key in base64. Empty lines and lines
//! that start with `#` are ignored.

use super::crypto::{ClusterKey, ClusterKeys, KEY_LEN, KeyId};
use crate::config::file::{sync_dir, sync_file};
use crate::config::{DATABASE_FILE, KEY_FILE, KEY_FILE_NEW, KEY_FILE_OLD};
use anyhow::{Context as _, anyhow};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tracing::info;

pub fn parse_key_file(text: &str) -> anyhow::Result<ClusterKey> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let line = lines.next().context("the file has no key")?;
    if lines.next().is_some() {
        anyhow::bail!("the file has more than one key");
    }
    let bytes = BASE64_STANDARD
        .decode(line)
        .context("the key is not base64")?;
    ClusterKey::new(&bytes)
}

/// Reads a key file. `None` when the file does not exist.
async fn read_key(path: &Path) -> anyhow::Result<Option<ClusterKey>> {
    let text = match tokio::fs::read_to_string(path).await {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        text => text.with_context(|| format!("failed to read the key file {}", path.display()))?,
    };
    let key =
        parse_key_file(&text).with_context(|| format!("invalid key file {}", path.display()))?;
    Ok(Some(key))
}

/// Reads the keys of the config directory. `r3v3rs3.key` seals. The key before the last rotation
/// and the key of an unfinished rotation only open.
///
/// A rotation renames `r3v3rs3.key.new` to `r3v3rs3.key`, so the new file is read first: a rename
/// between the reads cannot hide the new key. For the same reason, read a sealed value before the
/// keys that open it.
pub async fn load_keys(config_dir: &Path) -> anyhow::Result<ClusterKeys> {
    let new = read_key(&config_dir.join(KEY_FILE_NEW)).await?;
    let path = config_dir.join(KEY_FILE);
    let primary = read_key(&path)
        .await?
        .with_context(|| format!("the key file {} is missing", path.display()))?;
    let old = read_key(&config_dir.join(KEY_FILE_OLD)).await?;
    // Two files hold the same key after an interrupted rotation, and after the restore of a backup
    // from before the last rotation.
    let mut ids = HashSet::from([primary.id()]);
    let others = [new, old].into_iter().flatten();
    let keys = std::iter::once(primary).chain(others.filter(|key| ids.insert(key.id())));
    ClusterKeys::new(keys.collect())
}

/// Creates the key file at the first start, and gives the key files of an older release their
/// current names. A directory that holds a database without its key is an error, because a new key
/// opens none of its secrets.
pub async fn ensure_key_files(config_dir: &Path) -> anyhow::Result<()> {
    ensure_primary_key(config_dir).await?;
    ensure_old_key(config_dir).await
}

async fn ensure_primary_key(dir: &Path) -> anyhow::Result<()> {
    let key_path = dir.join(KEY_FILE);
    let legacy_key = dir.join("platform.key");
    if tokio::fs::try_exists(&key_path).await? {
        return Ok(());
    }
    if tokio::fs::try_exists(&legacy_key).await? {
        tokio::fs::rename(&legacy_key, &key_path).await?;
        info!("migrated legacy platform.key to r3v3rs3.key");
        return Ok(());
    }
    for name in [DATABASE_FILE, "platform.db"] {
        let database = dir.join(name);
        anyhow::ensure!(
            !tokio::fs::try_exists(&database).await?,
            "refuse to create a new key file when the database already exists ({}); restore {KEY_FILE} or platform.key",
            database.display()
        );
    }
    write_new_key_file(&key_path).await?;
    Ok(())
}

async fn ensure_old_key(dir: &Path) -> anyhow::Result<()> {
    let old_key = dir.join(KEY_FILE_OLD);
    let legacy_old = dir.join("platform.key.old");
    if !tokio::fs::try_exists(&old_key).await? && tokio::fs::try_exists(&legacy_old).await? {
        tokio::fs::rename(&legacy_old, &old_key).await?;
        info!("migrated legacy platform.key.old to r3v3rs3.key.old");
    }
    Ok(())
}

/// The text of a key file with a new random key.
pub fn new_key_file() -> anyhow::Result<String> {
    let mut key = [0; KEY_LEN];
    SystemRandom::new()
        .fill(&mut key)
        .map_err(|_| anyhow!("no random bytes for the key"))?;
    Ok(format!(
        "# r3v3rs3 cluster encryption key\n{}\n",
        BASE64_STANDARD.encode(key)
    ))
}

/// Writes a new key to a file that only the owner can read, and returns the key id. An existing
/// file is an error. The key is on the disk when this returns, because the secrets that it seals
/// do not open without it.
pub async fn write_new_key_file(path: &Path) -> anyhow::Result<KeyId> {
    let text = new_key_file()?;
    let id = parse_key_file(&text)?.id();
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    options.mode(0o600);
    let mut file = options
        .open(path)
        .await
        .with_context(|| format!("failed to create the key file {}", path.display()))?;
    file.write_all(text.as_bytes()).await?;
    sync_file(&mut file).await?;
    sync_dir(path.parent().context("the key file has no directory")?).await?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_key_file_has_one_base64_key_of_32_bytes() {
        let text = new_key_file().unwrap();
        let key = parse_key_file(&text).unwrap();
        assert_ne!(
            key.id(),
            parse_key_file(&new_key_file().unwrap()).unwrap().id()
        );

        let key_line = BASE64_STANDARD.encode([7; KEY_LEN]);
        let commented = format!("# production\n\n  {key_line}  \n");
        assert!(parse_key_file(&commented).is_ok());
        assert!(parse_key_file("# only a comment\n").is_err());
        assert!(parse_key_file(&format!("{key_line}\n{key_line}\n")).is_err());
        assert!(parse_key_file(&BASE64_STANDARD.encode([7; 16])).is_err());
        assert!(parse_key_file("not base64!").is_err());
    }

    #[tokio::test]
    async fn keygen_creates_an_owner_only_file_and_does_not_overwrite() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "r3v3rs3-cluster-key-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        std::fs::create_dir(&dir)?;
        let path = dir.join(KEY_FILE);
        let id = write_new_key_file(&path).await?;
        assert_eq!(load_keys(&dir).await?.primary_id(), id);
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let again = write_new_key_file(&path).await;
        assert_eq!(load_keys(&dir).await?.primary_id(), id);
        std::fs::remove_dir_all(&dir)?;
        assert!(again.is_err());
        Ok(())
    }
}
