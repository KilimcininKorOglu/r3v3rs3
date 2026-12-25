//! The checks of the SSH, SFTP and rsync settings of a remote backup.

use super::upload::UploadFile;
use super::*;

fn is_safe_ssh_token_str(val: &str) -> bool {
    !val.is_empty()
        && !val.contains("..")
        && val
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
}

fn validate_ssh_o_option(opt: &str) -> anyhow::Result<()> {
    let Some((key, val)) = opt.split_once('=') else {
        bail!("invalid -o option format: expected key=value");
    };
    match key.to_ascii_lowercase().as_str() {
        // The host key check belongs to `host_key`, so no option may change it.
        "connecttimeout"
        | "batchmode"
        | "compression"
        | "serveraliveinterval"
        | "serveralivecountmax"
        | "port"
        | "identityfile" => {}
        _ => bail!("disallowed ssh -o option: {key}"),
    }
    if !is_safe_ssh_token_str(val) {
        bail!("unsafe value for ssh -o option: {key}");
    }
    Ok(())
}

fn validate_ssh_token(arg: &str, next: Option<&str>) -> anyhow::Result<usize> {
    match arg {
        "-4" | "-6" | "-q" | "-v" => Ok(1),
        "-p" => {
            let port = next.ok_or_else(|| anyhow::anyhow!("missing port for -p"))?;
            let num: u16 = port.parse().map_err(|_| anyhow::anyhow!("invalid port"))?;
            if num == 0 {
                bail!("port cannot be 0");
            }
            Ok(2)
        }
        "-i" => {
            let path = next.ok_or_else(|| anyhow::anyhow!("missing path for {arg}"))?;
            if !is_safe_ssh_token_str(path) {
                bail!("unsafe path for {arg}");
            }
            Ok(2)
        }
        "-o" => {
            let opt = next.ok_or_else(|| anyhow::anyhow!("missing argument for -o"))?;
            validate_ssh_o_option(opt)?;
            Ok(2)
        }
        _ => bail!("disallowed ssh option: {arg}"),
    }
}

pub(crate) fn validate_rsync_ssh_options(options: &str) -> anyhow::Result<()> {
    let trimmed = options.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    const FORBIDDEN: &[char] = &[
        ';', '&', '|', '`', '$', '(', ')', '{', '}', '<', '>', '\n', '\r', '\\', '"', '\'',
    ];
    if trimmed.contains(FORBIDDEN) {
        bail!("rsync ssh_options contains forbidden characters");
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut idx = 0;
    if tokens.first().copied() == Some("ssh") {
        idx = 1;
    }
    while idx < tokens.len() {
        let arg = tokens[idx];
        idx += validate_ssh_token(arg, tokens.get(idx + 1).copied())?;
    }
    Ok(())
}

pub(super) fn format_rsync_rsh(
    ssh_options: &str,
    known_hosts: &std::path::Path,
) -> anyhow::Result<String> {
    validate_rsync_ssh_options(ssh_options)?;
    let trimmed = ssh_options.trim();
    let options = trimmed.strip_prefix("ssh").unwrap_or(trimmed).trim();
    let checks = host_key_options(known_hosts).map(|option| format!("-o {option}"));
    Ok(format!("ssh {} {options}", checks.join(" "))
        .trim_end()
        .to_string())
}

/// The types of the SSH host keys that a backup target may name.
const HOST_KEY_TYPES: [&str; 5] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "ssh-rsa",
];

/// The name of the backup server in the known hosts file of one upload. With an alias, the entry
/// does not depend on the host name and the port of the target.
const HOST_KEY_ALIAS: &str = "r3v3rs3-backup-target";

/// The type and the key of a `host_key` setting, without the host name that `ssh-keyscan` prints
/// before them and the comment that a `.pub` file holds after them.
pub(super) fn parse_host_key(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!(
            "the target has no `host_key`; read the SSH host key of the backup server with \
             ssh-keyscan and compare it with the key on that server"
        );
    }
    let tokens: Vec<&str> = value.split_whitespace().collect();
    let start = tokens.iter().position(|t| HOST_KEY_TYPES.contains(t));
    let pair = start.and_then(|at| Some((*tokens.get(at)?, *tokens.get(at + 1)?)));
    match pair {
        Some((kind, key)) if value.lines().count() == 1 && encodes_key_type(kind, key) => {
            Ok(format!("{kind} {key}"))
        }
        _ => bail!("`host_key` must be one SSH host key, for example `ssh-ed25519 AAAA...`"),
    }
}

/// Whether the base64 key starts with its own type, as RFC 4253 section 6.6 writes a key.
fn encodes_key_type(kind: &str, key: &str) -> bool {
    use base64::Engine as _;
    let Ok(blob) = base64::engine::general_purpose::STANDARD.decode(key) else {
        return false;
    };
    let mut prefix = (kind.len() as u32).to_be_bytes().to_vec();
    prefix.extend_from_slice(kind.as_bytes());
    blob.len() > prefix.len() && blob.starts_with(&prefix)
}

/// The known hosts file that holds only the host key of the target.
pub(super) async fn known_hosts_file(host_key: &str) -> anyhow::Result<UploadFile> {
    let line = format!("{HOST_KEY_ALIAS} {}\n", parse_host_key(host_key)?);
    UploadFile::create("backup-known-hosts", &line).await
}

/// The SSH options that accept only the host key in `known_hosts`. SSH keeps the first value of
/// an option, so they go before the options of the target.
pub(super) fn host_key_options(known_hosts: &std::path::Path) -> [String; 4] {
    [
        "StrictHostKeyChecking=yes".to_string(),
        format!("UserKnownHostsFile={}", known_hosts.display()),
        "GlobalKnownHostsFile=/dev/null".to_string(),
        format!("HostKeyAlias={HOST_KEY_ALIAS}"),
    ]
}

/// Whether rsync reaches the destination over SSH. A `host::module` or `rsync://` destination is
/// a daemon, which rsync asks over SSH only when the target has SSH options.
pub(super) fn rsync_uses_ssh(rsync: &r3v3rs3_api::platform::RsyncConfig) -> bool {
    let destination = rsync.destination.trim();
    let host = destination.split('/').next().unwrap_or_default();
    // The colons of a bracketed IPv6 address separate nothing.
    let after_address = host.rsplit(']').next().unwrap_or_default();
    let is_daemon =
        destination.to_ascii_lowercase().starts_with("rsync://") || after_address.contains("::");
    if is_daemon {
        return !rsync.ssh_options.trim().is_empty();
    }
    after_address.contains(':')
}

pub(super) fn validate_rsync_config(
    rsync: &r3v3rs3_api::platform::RsyncConfig,
) -> anyhow::Result<()> {
    validate_rsync_ssh_options(&rsync.ssh_options)?;
    if rsync_uses_ssh(rsync) {
        parse_host_key(&rsync.host_key).context("rsync")?;
    }
    Ok(())
}

pub(crate) fn sanitize_sftp_path_component(component: &str) -> anyhow::Result<&str> {
    let trimmed = component.trim();
    if trimmed.is_empty() {
        bail!("sftp path component cannot be empty");
    }
    const FORBIDDEN: &[char] = &['\n', '\r', '\0', '"', '\\', '!', ';', '`', '$'];
    if trimmed.contains(FORBIDDEN) {
        bail!("sftp path component contains forbidden characters");
    }
    Ok(trimmed)
}

pub(crate) fn validate_sftp_config(sftp: &r3v3rs3_api::platform::SftpConfig) -> anyhow::Result<()> {
    if !sftp.path.is_empty() {
        sanitize_sftp_path_component(&sftp.path)?;
    }
    const FORBIDDEN_HOST_USER: &[char] = &[
        '\n', '\r', '\0', ' ', '\t', ';', '&', '|', '`', '$', '\'', '"', '\\',
    ];
    if sftp.host.contains(FORBIDDEN_HOST_USER) || sftp.host.starts_with('-') {
        bail!("sftp host contains invalid characters");
    }
    if sftp.user.contains(FORBIDDEN_HOST_USER) || sftp.user.starts_with('-') {
        bail!("sftp user contains invalid characters");
    }
    parse_host_key(&sftp.host_key).context("sftp")?;
    Ok(())
}
