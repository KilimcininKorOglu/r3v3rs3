//! The zero-downtime upgrade: a SIGUSR2 hands the listeners to a new process.
//!
//! The old process forks itself with `R3V3RS3_UPGRADE_IPC_FD=3`. The new process loads its
//! state from the storage, answers with one ready byte, inherits the descriptors of the
//! listeners, and serves them while the old process drains its open connections.

use super::fdpass::recv_fds;
use crate::fdmanifest::ListenerFd;
use crate::ipc::{Handshake, read_frame, write_frame};
use crate::security::AutoQuarantineTracker;
use anyhow::{Context, bail};
use r3v3rs3_api::quarantine::QuarantinedIpEntry;
use std::os::fd::{AsRawFd as _, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;
use tracing::info;

/// The environment variable that names the socket to the previous process of an upgrade.
pub const UPGRADE_IPC_FD: &str = "R3V3RS3_UPGRADE_IPC_FD";

/// What the admin API asks the server process to do with itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessRequest {
    /// Start the installed binary and hand the listeners to it. In the workers mode there is
    /// nothing to hand over, so the server restarts with the installed binary.
    HandOver,
    /// Finish the running requests, then start again and load the restored state.
    Restart,
}

/// What the old process of an upgrade hands to the new one.
pub struct Handover {
    pub listeners: Vec<ListenerFd>,
    /// The new process gets the addresses that are quarantined at the time of the upgrade.
    pub quarantine: Arc<AutoQuarantineTracker>,
}

/// What the new process of an upgrade gets from the old one. A fresh start gets nothing.
#[derive(Default)]
pub struct Inherited {
    pub listeners: Vec<ListenerFd>,
    pub quarantined: Vec<QuarantinedIpEntry>,
}

/// The child answers this byte when its state is loaded and it can inherit the listeners.
const READY: u8 = b'R';

/// The longest time that the old process waits for the new one to become ready.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// The side of the new process: announces that it is ready and takes the handover.
pub async fn child_handover(ipc_fd: i32) -> anyhow::Result<Inherited> {
    // SAFETY: the previous process put the socket on this descriptor for this function alone, so
    // nothing else in this process owns it.
    let mut ipc = UnixStream::from(unsafe { OwnedFd::from_raw_fd(ipc_fd) });
    ipc.set_nonblocking(false)
        .context("failed to configure the upgrade socket")?;
    use std::io::Write as _;
    ipc.write_all(&[READY])
        .context("failed to announce the readiness")?;
    // The descriptors travel before the metadata, so that every read of this socket starts
    // at the beginning of one message. A read that starts inside another message drops the
    // ancillary data that the descriptor message carries.
    let fds = recv_fds(&ipc).context("failed to receive the listeners")?;
    let handshake: Handshake = read_frame(&mut ipc)?;
    if handshake.protocol != crate::ipc::PROTOCOL_VERSION {
        bail!("the previous process speaks another upgrade protocol");
    }
    Ok(Inherited {
        listeners: pair_listeners(&handshake.listeners, fds)?,
        quarantined: handshake.quarantined,
    })
}

/// Joins the metadata of the listeners with their descriptors. Both lists have the same order.
pub(super) fn pair_listeners(
    listeners: &[crate::ipc::ListenerMeta],
    fds: Vec<OwnedFd>,
) -> anyhow::Result<Vec<ListenerFd>> {
    if fds.len() != listeners.len() {
        bail!(
            "received {} descriptors for {} listeners",
            fds.len(),
            listeners.len()
        );
    }
    Ok(listeners
        .iter()
        .zip(fds)
        .map(|(meta, fd)| ListenerFd::new(meta.proto, meta.addr, fd))
        .collect())
}

/// The side of the old process: starts the new one and hands the listeners and the quarantined
/// addresses over.
pub async fn hand_over(exe_args: &[String], handover: &Handover) -> anyhow::Result<()> {
    let (mut ipc, child_half) = UnixStream::pair()?;
    let mut command = new_upgrade_command(exe_args, child_half.as_raw_fd())?;
    // The new process runs on its own; this one only hands the listeners over and drains.
    let mut child = command.spawn().context("failed to start the new process")?;
    std::mem::drop(child_half);

    let metas = handover
        .listeners
        .iter()
        .map(|listener| crate::ipc::ListenerMeta {
            proto: listener.proto,
            addr: listener.addr,
        })
        .collect::<Vec<_>>();
    let fds = handover
        .listeners
        .iter()
        .map(|listener| listener.raw_fd())
        .collect::<Vec<_>>();
    let quarantine = handover.quarantine.clone();
    let written =
        tokio::task::spawn_blocking(move || write_handover(&mut ipc, &metas, &fds, &quarantine));
    match tokio::time::timeout(READY_TIMEOUT, written).await {
        Ok(result) => {
            result.map_err(|err| anyhow::anyhow!("the handover task failed: {err}"))??
        }
        Err(_) => {
            child.kill().context("failed to stop the new process")?;
            bail!("the new process did not become ready in time");
        }
    }
    info!("the listeners went to the new process, this one drains");
    // systemd tracks the old process as the main one, so it must learn the successor before
    // this process exits and the cgroup of the service stays alive.
    super::notify::hand_over_main_pid(child.id());
    Ok(())
}

/// Replaces this process with a fresh start of the server. The process id stays, so systemd and a
/// container runtime keep tracking the service. Returns only when the start fails. The caller ends
/// the worker first, because nothing of this process runs on.
pub fn restart(exe_args: &[String]) -> anyhow::Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt as _;
    let err = std::process::Command::new(upgrade_exe()?)
        .args(exe_args)
        .env_remove(UPGRADE_IPC_FD)
        .exec();
    Err(err).context("failed to start the server again")
}

/// The path of the binary that the next process runs. When the file on disk was replaced,
/// the kernel reports the old inode as `<path> (deleted)`; the upgrade wants the binary that
/// carries the path now, so the suffix goes.
fn upgrade_exe() -> anyhow::Result<std::path::PathBuf> {
    let exe = std::env::current_exe().context("failed to locate the server binary")?;
    Ok(strip_deleted(exe))
}

/// Strips the `(deleted)` marker that the kernel appends to a replaced binary path.
fn strip_deleted(exe: std::path::PathBuf) -> std::path::PathBuf {
    let path = exe.to_string_lossy();
    match path.strip_suffix(" (deleted)") {
        Some(path) => path.into(),
        None => exe,
    }
}

/// The command of the new process that reads its IPC socket on descriptor 3.
fn new_upgrade_command(
    exe_args: &[String],
    ipc_fd: std::os::fd::RawFd,
) -> anyhow::Result<std::process::Command> {
    let exe = upgrade_exe()?;
    let mut command = std::process::Command::new(exe);
    command
        .args(exe_args)
        .env(UPGRADE_IPC_FD, "3")
        .stdin(std::process::Stdio::null());
    // SAFETY: between fork and exec the closure calls only dup2 and fcntl, which are
    // async-signal-safe, and it allocates nothing.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(move || {
            if libc::dup2(ipc_fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(command)
}

/// Waits for the ready byte of the new process, sends the descriptors, and then the metadata.
/// The descriptors go first, so that the read of the other end starts at the beginning of the
/// descriptor message and keeps its ancillary data. The quarantine is read last, because this
/// process can refuse more addresses while the new one starts.
fn write_handover(
    ipc: &mut UnixStream,
    listeners: &[crate::ipc::ListenerMeta],
    fds: &[std::os::fd::RawFd],
    quarantine: &AutoQuarantineTracker,
) -> anyhow::Result<()> {
    use std::io::Read as _;
    let mut ready = [0u8; 1];
    ipc.read_exact(&mut ready)
        .context("the new process did not answer")?;
    if ready[0] != READY {
        bail!("the new process sent an unexpected answer");
    }
    super::fdpass::send_fds(ipc, fds)?;
    write_frame(
        ipc,
        &Handshake {
            protocol: crate::ipc::PROTOCOL_VERSION,
            listeners: listeners.to_vec(),
            quarantined: quarantine.list_quarantined(),
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd as _;

    /// A port without its descriptor would stay closed after the upgrade, so the new process
    /// must refuse a list that is shorter than its metadata.
    #[tokio::test]
    async fn a_handover_with_a_missing_descriptor_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let meta = crate::ipc::ListenerMeta {
            proto: crate::fdmanifest::ListenerProto::Tcp,
            addr: listener.local_addr().unwrap(),
        };
        let (mut old, new) = UnixStream::pair().unwrap();
        let sender = std::thread::spawn(move || {
            let listeners = [meta.clone(), meta];
            let quarantine = AutoQuarantineTracker::default();
            write_handover(&mut old, &listeners, &[listener.as_raw_fd()], &quarantine)
        });

        let result = child_handover(new.into_raw_fd()).await;
        sender.join().unwrap().unwrap();
        let err = result.err().unwrap().to_string();
        assert!(err.contains("1 descriptors for 2 listeners"), "{err}");
    }

    #[test]
    fn a_replaced_binary_path_loses_its_deleted_marker() {
        let path = std::path::PathBuf::from("/usr/local/bin/r3v3rs3 (deleted)");
        assert_eq!(
            strip_deleted(path),
            std::path::PathBuf::from("/usr/local/bin/r3v3rs3")
        );
        let path = std::path::PathBuf::from("/usr/local/bin/r3v3rs3");
        assert_eq!(strip_deleted(path.clone()), path);
    }
}
