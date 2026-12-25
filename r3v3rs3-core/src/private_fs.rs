//! The modes of the directories and databases that hold accounts, secrets and the audit log.
//! They do not depend on the umask of the process or on the installer.

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tracing::warn;

/// The configuration directory: only its owner enters it.
pub const CONFIG_DIR_MODE: u32 = 0o700;
/// The log directory: its group may read the log files.
pub const LOG_DIR_MODE: u32 = 0o750;
/// A database: only its owner reads and writes it.
const DATABASE_MODE: u32 = 0o600;

/// Creates the directory when it is missing, with at most the bits of `mode`.
pub fn create_dir(dir: &Path, mode: u32) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(mode).create(dir)
}

/// Creates the directory when it is missing and takes every bit outside `mode` from it.
pub fn private_dir(dir: &Path, mode: u32) -> io::Result<()> {
    create_dir(dir, mode)?;
    tighten(dir, mode);
    Ok(())
}

/// Creates the database file when it is missing and takes the group and world bits from it
/// and from the files that SQLite keeps beside it. SQLite gives a new `-wal` or `-shm` file
/// the mode of its database.
pub fn private_database(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(DATABASE_MODE)
        .open(path)?;
    tighten(path, DATABASE_MODE);
    for suffix in ["-wal", "-shm"] {
        let sidecar = beside(path, suffix);
        if sidecar.exists() {
            tighten(&sidecar, DATABASE_MODE);
        }
    }
    Ok(())
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// Takes every permission bit outside `mode` from the path and adds none. A path that the
/// process may not change keeps its mode: its owner chose it, and a server that worked with it
/// before must still start, so the failure is only logged.
pub fn tighten(path: &Path, mode: u32) {
    if let Err(err) = remove_other_bits(path, mode) {
        warn!(%err, path = %path.display(), "failed to restrict the permissions");
    }
}

fn remove_other_bits(path: &Path, mode: u32) -> io::Result<()> {
    let current = std::fs::metadata(path)?.permissions().mode() & 0o7777;
    let wanted = current & mode;
    if wanted == current {
        return Ok(());
    }
    std::fs::set_permissions(path, Permissions::from_mode(wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory under the temporary directory, removed after the test.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = hex::encode(rand::random::<[u8; 8]>());
            Self(std::env::temp_dir().join(format!("r3v3rs3-private-fs-{unique}")))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// A stricter mode that the owner chose stays: the server removes permission bits and
    /// never opens a directory further than it found it.
    #[test]
    fn a_stricter_directory_keeps_its_mode() {
        let root = TempDir::new();
        std::fs::create_dir_all(&root.0).unwrap();
        std::fs::set_permissions(&root.0, Permissions::from_mode(0o700)).unwrap();
        private_dir(&root.0, LOG_DIR_MODE).unwrap();
        assert_eq!(mode_of(&root.0), 0o700);
    }
}
