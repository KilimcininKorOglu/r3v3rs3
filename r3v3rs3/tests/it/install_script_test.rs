//! `install.sh` reads the binary out of a release archive.

use anyhow::Context as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A directory that is deleted at the end of the test.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> anyhow::Result<Self> {
        let unique = hex::encode(rand::random::<[u8; 8]>());
        let dir = std::env::temp_dir().join(format!("r3v3rs3-install-{unique}"));
        std::fs::create_dir_all(dir.join("out"))?;
        Ok(Self(dir))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("failed to delete {}: {err}", self.0.display());
        }
    }
}

/// Writes a release archive with the members in this order. Each one is large, like a real binary,
/// so tar still works on the archive long after it printed the first name.
fn archive_of(dir: &Path, members: &[&str]) -> anyhow::Result<PathBuf> {
    for member in members {
        std::fs::write(dir.join(member), member.repeat(2_000_000))?;
    }
    let archive = dir.join("release.tar.xz");
    let status = Command::new("tar")
        .arg("-cJf")
        .arg(&archive)
        .arg("-C")
        .arg(dir)
        .args(members)
        .env("XZ_OPT", "-0")
        .status()?;
    anyhow::ensure!(status.success(), "tar exited with {status}");
    Ok(archive)
}

/// Runs `unpack_first` of the script with the shell options of the script. Returns the printed name,
/// or `None` when the function failed.
fn unpack_first(archive: &Path, out: &Path) -> anyhow::Result<Option<String>> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../install.sh");
    let script = std::fs::read_to_string(script)?;
    let start = script
        .find("\nunpack_first() {")
        .context("the script has no unpack_first")?;
    let length = script[start..]
        .find("\n}\n")
        .context("unpack_first has no end")?;
    let function = &script[start..start + length + 3];
    let output = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "set -euo pipefail\n{function}\nunpack_first \"$1\" \"$2\" r3-server r3v3rs3"
        ))
        .arg("bash")
        .arg(archive)
        .arg(out)
        .output()?;
    let name = String::from_utf8(output.stdout)?;
    Ok(output.status.success().then(|| name.trim().to_owned()))
}

/// The requirement: the script installs the server from every published archive. Since 3.11.1 an
/// archive also holds the license texts, and the archives of old releases name the binary `r3v3rs3`.
#[test]
fn the_script_finds_the_binary_beside_other_files() -> anyhow::Result<()> {
    for (members, binary) in [
        (&["r3-server", "THIRD_PARTY_LICENSES.txt"][..], "r3-server"),
        (&["THIRD_PARTY_LICENSES.txt", "r3-server"][..], "r3-server"),
        (&["r3-server"][..], "r3-server"),
        (&["r3v3rs3"][..], "r3v3rs3"),
    ] {
        let dir = TestDir::new()?;
        let out = dir.0.join("out");
        let archive = archive_of(&dir.0, members)?;
        assert_eq!(
            unpack_first(&archive, &out)?.as_deref(),
            Some(binary),
            "{members:?}"
        );
        assert_eq!(
            std::fs::read(out.join(binary))?,
            std::fs::read(dir.0.join(binary))?,
            "{members:?}"
        );
    }
    Ok(())
}

/// The requirement: an archive without a server binary fails and leaves no file to install.
#[test]
fn the_script_refuses_an_archive_without_the_binary() -> anyhow::Result<()> {
    let dir = TestDir::new()?;
    let out = dir.0.join("out");
    let archive = archive_of(&dir.0, &["THIRD_PARTY_LICENSES.txt"])?;
    assert_eq!(unpack_first(&archive, &out)?, None);
    assert_eq!(std::fs::read_dir(&out)?.count(), 0);
    Ok(())
}
