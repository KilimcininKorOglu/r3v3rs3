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

/// The source of one function of the script.
fn function_of_script(name: &str) -> anyhow::Result<String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../install.sh");
    let script = std::fs::read_to_string(script)?;
    let start = script
        .find(&format!("\n{name}() {{"))
        .with_context(|| format!("the script has no {name}"))?;
    let length = script[start..]
        .find("\n}\n")
        .with_context(|| format!("{name} has no end"))?;
    Ok(script[start..start + length + 3].to_owned())
}

/// Runs `unpack_first` of the script with the shell options of the script. Returns the printed name,
/// or `None` when the function failed.
fn unpack_first(archive: &Path, out: &Path) -> anyhow::Result<Option<String>> {
    let function = function_of_script("unpack_first")?;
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

/// What systemd reports about the service, and how a reload ends.
struct Service {
    active: bool,
    changed: bool,
    reload_works: bool,
    new_process_takes_over: bool,
}

/// A running service whose file did not change, and an upgrade without a problem.
const UPGRADE: Service = Service {
    active: true,
    changed: false,
    reload_works: true,
    new_process_takes_over: true,
};

/// Runs `start_server` of the script and returns the reloads and restarts of the service in order.
fn start_server(service: &Service) -> anyhow::Result<Vec<String>> {
    let function = function_of_script("start_server")?;
    let script = format!(
        r#"set -euo pipefail
info() {{ :; }}
warn() {{ :; }}
wait_for_handover() {{ {takes_over}; }}
systemctl() {{
    case "$1" in
    show) echo "NeedDaemonReload={changed}" ;;
    is-active) {active} ;;
    reload) echo reload >&3; {reload} ;;
    restart) echo restart >&3 ;;
    esac
}}
{function}
start_server 3>&1 >/dev/null"#,
        takes_over = service.new_process_takes_over,
        changed = if service.changed { "yes" } else { "no" },
        active = service.active,
        reload = service.reload_works,
    );
    let output = Command::new("bash").arg("-c").arg(script).output()?;
    anyhow::ensure!(
        output.status.success(),
        "start_server failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = String::from_utf8(output.stdout)?;
    Ok(calls.lines().map(str::to_owned).collect())
}

/// The requirement: an upgrade keeps the sites up. A restart closes the ports, so a running server
/// gets only a reload, which hands the ports to the new process.
#[test]
fn an_upgrade_of_a_running_server_restarts_nothing() -> anyhow::Result<()> {
    assert_eq!(start_server(&UPGRADE)?, ["reload"]);
    Ok(())
}

/// The requirement: a new setting of the service takes effect, and a stopped service starts. The new
/// process of a reload inherits the environment and the limits, and systemd reloads only a running
/// service.
#[test]
fn a_changed_or_stopped_service_restarts() -> anyhow::Result<()> {
    let changed = Service {
        changed: true,
        ..UPGRADE
    };
    assert_eq!(start_server(&changed)?, ["restart"]);
    let stopped = Service {
        active: false,
        ..UPGRADE
    };
    assert_eq!(start_server(&stopped)?, ["restart"]);
    Ok(())
}

/// The requirement: the script ends with the new version also when the handover fails.
#[test]
fn a_failed_handover_ends_with_a_restart() -> anyhow::Result<()> {
    let refused = Service {
        reload_works: false,
        ..UPGRADE
    };
    assert_eq!(start_server(&refused)?, ["reload", "restart"]);
    let old_process_stays = Service {
        new_process_takes_over: false,
        ..UPGRADE
    };
    assert_eq!(start_server(&old_process_stays)?, ["reload", "restart"]);
    Ok(())
}

/// Runs `wait_for_handover` of the script. The main process of the service runs the given binary,
/// and `/proc` is a directory of the test. The waits take no time.
fn wait_for_handover(dir: &Path, running: &str, active: bool) -> anyhow::Result<bool> {
    let process = dir.join("proc/7");
    std::fs::create_dir_all(&process)?;
    std::os::unix::fs::symlink(dir.join(running), process.join("exe"))?;
    let proc = format!("{}/proc/", dir.display());
    let function = function_of_script("wait_for_handover")?.replace("/proc/", &proc);
    let script = format!(
        r#"set -euo pipefail
BIN=$1
sleep() {{ :; }}
systemctl() {{
    case "$1" in
    show) echo "MainPID=7" ;;
    is-active) {active} ;;
    esac
}}
{function}
wait_for_handover"#
    );
    let status = Command::new("bash")
        .arg("-c")
        .arg(script)
        .arg("bash")
        .arg(dir.join("installed"))
        .status()?;
    std::fs::remove_dir_all(dir.join("proc"))?;
    Ok(status.success())
}

/// The requirement: the script reports an upgrade only when the new version runs. The old process
/// stays active and keeps answering until the handover ends, and after a failed one too.
#[test]
fn the_handover_ends_when_the_service_runs_the_installed_binary() -> anyhow::Result<()> {
    let dir = TestDir::new()?;
    std::fs::write(dir.0.join("installed"), "new")?;
    std::fs::write(dir.0.join("replaced"), "old")?;
    assert!(wait_for_handover(&dir.0, "installed", true)?);
    assert!(!wait_for_handover(&dir.0, "replaced", true)?);
    assert!(!wait_for_handover(&dir.0, "installed", false)?);
    Ok(())
}

/// Runs `write_unit` of the script for this WebUI address and returns the path of the unit.
fn write_unit(dir: &Path, webui: &str) -> anyhow::Result<PathBuf> {
    let unit = dir.join("r3-server.service");
    let function = function_of_script("write_unit")?;
    let script = format!(
        r#"set -euo pipefail
UNIT=$1 webui=$2 BIN=/opt/bin/r3-server INSTALL_DIR=/opt/bin CONFIG_DIR=/etc/conf LOG_DIR=/var/log/r3
docker_logs_dir() {{ echo /var/lib/docker/containers; }}
{function}
write_unit"#
    );
    let status = Command::new("bash")
        .arg("-c")
        .arg(script)
        .arg("bash")
        .arg(&unit)
        .arg(webui)
        .status()?;
    anyhow::ensure!(status.success(), "write_unit exited with {status}");
    Ok(unit)
}

/// Writes the unit of an earlier install with an old time, then the unit of an upgrade with this
/// WebUI address. Returns whether the upgrade wrote the file, and its text.
fn upgrade_unit(webui: &str) -> anyhow::Result<(bool, String)> {
    let dir = TestDir::new()?;
    let unit = write_unit(&dir.0, "127.0.0.1:46492")?;
    let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let file = std::fs::File::options().write(true).open(&unit)?;
    file.set_modified(long_ago)?;
    write_unit(&dir.0, webui)?;
    // Only the unit and the `out` directory of the test stay.
    assert_eq!(std::fs::read_dir(&dir.0)?.count(), 2);
    let written = std::fs::metadata(&unit)?.modified()? != long_ago;
    Ok((written, std::fs::read_to_string(&unit)?))
}

/// The requirement: systemd sees a change only when the service file changed. It compares the time of
/// the file, so writing the same text again would cost every upgrade a restart.
#[test]
fn an_unchanged_service_file_stays_untouched() -> anyhow::Result<()> {
    let (written, text) = upgrade_unit("127.0.0.1:46492")?;
    assert!(!written);
    assert!(text.contains("R3V3RS3_WEBUI=127.0.0.1:46492"), "{text}");
    Ok(())
}

/// The requirement: a new WebUI address reaches the service file, and systemd sees the change.
#[test]
fn a_changed_service_file_is_written() -> anyhow::Result<()> {
    let (written, text) = upgrade_unit("127.0.0.1:50000")?;
    assert!(written);
    assert!(text.contains("R3V3RS3_WEBUI=127.0.0.1:50000"), "{text}");
    Ok(())
}
