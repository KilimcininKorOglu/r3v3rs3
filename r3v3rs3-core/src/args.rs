use crate::log::LogFormat;
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::{ffi::OsString, net::SocketAddr, path::PathBuf};
use tracing_subscriber::filter::LevelFilter;

#[derive(Parser)]
#[command(name = "r3-server", bin_name = "r3-server")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Start server
    Start(StartArgs),
    /// Add user
    AddUser(AddUserArgs),
    /// Run the containers of a deployment platform target for a master
    Agent(AgentArgs),
    /// Serve the listeners that a master hands over over IPC
    Worker(WorkerArgs),
    /// Create or restore an encrypted disaster recovery bundle
    DisasterRecovery(DisasterRecoveryArgs),
    /// Release an address from the auto-quarantine and the sign-in ban of the running server
    Unblock(UnblockArgs),
}

#[derive(Args)]
pub struct UnblockArgs {
    /// The IP address to release.
    pub ip: std::net::IpAddr,

    /// The config directory of the running server, which holds its control.sock.
    #[clap(long, short, value_name = "DIR", env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct DisasterRecoveryArgs {
    #[command(subcommand)]
    pub action: DisasterRecoveryAction,
}

#[derive(Subcommand)]
pub enum DisasterRecoveryAction {
    /// Create a disaster recovery backup bundle of all platform configuration and databases
    Backup(DisasterRecoveryBackupCliArgs),
    /// Restore all platform configuration and databases from a disaster recovery backup bundle
    Restore(DisasterRecoveryRestoreCliArgs),
}

#[derive(Args)]
pub struct DisasterRecoveryBackupCliArgs {
    /// Path where the encrypted .r3bundle file will be written
    #[clap(short, long)]
    pub output: Option<PathBuf>,

    /// Passphrase to encrypt the bundle with AES-256-GCM
    #[clap(short, long, env = "R3V3RS3_DR_PASSPHRASE")]
    pub passphrase: Option<String>,

    /// Config directory containing r3v3rs3 configuration and databases
    #[clap(short, long, env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    /// Copy the backup to the S3 bucket of the backup settings; fails without a bucket
    #[clap(long, default_value_t = false)]
    pub upload_s3: bool,

    /// Add the local database and volume backups of this server; the bundle grows by their size
    #[clap(long, default_value_t = false)]
    pub include_backups: bool,
}

#[derive(Args)]
pub struct DisasterRecoveryRestoreCliArgs {
    /// Path to the encrypted .r3bundle file
    #[clap(short, long)]
    pub file: PathBuf,

    /// Passphrase to decrypt the bundle
    #[clap(short, long, env = "R3V3RS3_DR_PASSPHRASE")]
    pub passphrase: Option<String>,

    /// Target config directory where configuration and databases will be restored
    #[clap(short, long, env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct AgentArgs {
    /// The agent port of the master as HOST:PORT.
    #[clap(long, value_name = "HOST:PORT", env = "R3V3RS3_AGENT_MASTER")]
    pub master: String,

    /// The enrollment token of the target. Only the first start needs it.
    #[clap(
        long,
        value_name = "TOKEN",
        env = "R3V3RS3_AGENT_TOKEN",
        hide_env_values = true
    )]
    pub token: Option<String>,

    /// The directory of the key and the certificate of the agent.
    #[clap(long, value_name = "DIR", env = "R3V3RS3_AGENT_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// The Docker Engine API that runs the containers of the target.
    #[clap(
        long,
        value_name = "ENDPOINT",
        default_value = "unix:///var/run/docker.sock",
        env = "R3V3RS3_AGENT_DOCKER"
    )]
    pub docker: String,

    #[clap(
        long,
        short,
        value_name = "LEVEL",
        default_value = "info",
        env = "R3V3RS3_AGENT_LOG_LEVEL"
    )]
    pub log_level: LevelFilter,
}

#[derive(Args)]
pub struct WorkerArgs {
    /// The file descriptor of the IPC socket that the master opened.
    #[clap(long, value_name = "FD", env = "R3V3RS3_WORKER_IPC")]
    pub ipc: i32,

    #[clap(long, short, value_name = "DIR", env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    #[clap(long, short = 'd', value_name = "DIR", env = "R3V3RS3_LOG_DIR")]
    pub log_dir: Option<PathBuf>,

    #[command(flatten)]
    pub logging: LogArgs,
}

/// Where the server writes its logs, and which lines. The master hands its own values to the
/// worker, so both write to the same files.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct LogArgs {
    #[clap(long, value_name = "FILE", env = "R3V3RS3_LOG")]
    pub log: Option<PathBuf>,

    #[clap(long, value_name = "FILE", env = "R3V3RS3_ACCESS_LOG")]
    pub access_log: Option<PathBuf>,

    #[clap(
        long,
        short,
        value_name = "LEVEL",
        default_value = "info",
        env = "R3V3RS3_LOG_LEVEL"
    )]
    pub log_level: LevelFilter,

    #[clap(
        long,
        short,
        value_name = "LEVEL",
        default_value = "info",
        env = "R3V3RS3_ACCESS_LOG_LEVEL"
    )]
    pub access_log_level: LevelFilter,

    #[clap(
        long,
        value_enum,
        value_name = "FORMAT",
        default_value = "text",
        env = "R3V3RS3_LOG_FORMAT"
    )]
    pub log_format: LogFormat,
}

impl Default for LogArgs {
    fn default() -> Self {
        Self {
            log: None,
            access_log: None,
            log_level: LevelFilter::INFO,
            access_log_level: LevelFilter::INFO,
            log_format: LogFormat::Text,
        }
    }
}

impl LogArgs {
    /// The command line flags that give another process the same settings.
    pub fn to_flags(&self) -> Vec<OsString> {
        let mut flags = vec![
            format!("--log-level={}", self.log_level).into(),
            format!("--access-log-level={}", self.access_log_level).into(),
        ];
        if let Some(format) = self.log_format.to_possible_value() {
            flags.push(format!("--log-format={}", format.get_name()).into());
        }
        let files = [("--log=", &self.log), ("--access-log=", &self.access_log)];
        for (name, file) in files {
            if let Some(file) = file {
                let mut flag = OsString::from(name);
                flag.push(file);
                flags.push(flag);
            }
        }
        flags
    }
}

#[derive(Args)]
pub struct StartArgs {
    #[command(flatten)]
    pub logging: LogArgs,

    #[clap(
        long,
        short,
        value_name = "ADDR",
        default_value = "127.0.0.1:46492",
        env = "R3V3RS3_WEBUI"
    )]
    pub webui: SocketAddr,

    #[clap(
        long,
        short,
        env = "R3V3RS3_NO_WEBUI",
        value_parser = parse_boolish,
        num_args = 0..=1,
        default_value = "false",
        default_missing_value = "true",
        action = clap::ArgAction::Set,
    )]
    pub no_webui: bool,

    /// Binds the WebUI address as a TCP listener. When false, only a proxy of this process whose
    /// route points at the WebUI address serves the panel, in process.
    #[clap(
        long,
        env = "R3V3RS3_WEBUI_LISTEN",
        value_name = "BOOL",
        value_parser = parse_boolish,
        num_args = 0..=1,
        default_value = "true",
        default_missing_value = "true",
        action = clap::ArgAction::Set,
    )]
    pub webui_listen: bool,

    #[clap(long, short, value_name = "DIR", env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    #[clap(long, short = 'd', value_name = "DIR", env = "R3V3RS3_LOG_DIR")]
    pub log_dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct AddUserArgs {
    pub name: String,

    #[clap(long, short, value_name = "DIR", env = "R3V3RS3_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    #[clap(long)]
    pub totp: bool,

    /// The role of the account: admin, editor or viewer.
    #[clap(long, value_name = "ROLE", default_value = "admin", value_parser = parse_role)]
    pub role: r3v3rs3_api::auth::Role,
}

fn parse_role(value: &str) -> Result<r3v3rs3_api::auth::Role, String> {
    serde_json::from_value(serde_json::Value::String(value.to_string()))
        .map_err(|_| format!("unknown role {value}, use admin, editor or viewer"))
}

fn parse_boolish(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
        "0" | "false" | "f" | "no" | "n" | "off" | "" => Ok(false),
        other => Err(format!(
            "unknown boolean value '{other}', use 1, true, 0 or false"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_boolish() {
        assert_eq!(parse_boolish("1"), Ok(true));
        assert_eq!(parse_boolish("true"), Ok(true));
        assert_eq!(parse_boolish("YES"), Ok(true));
        assert_eq!(parse_boolish("on"), Ok(true));
        assert_eq!(parse_boolish("0"), Ok(false));
        assert_eq!(parse_boolish("false"), Ok(false));
        assert_eq!(parse_boolish("no"), Ok(false));
        assert_eq!(parse_boolish("off"), Ok(false));
        assert_eq!(parse_boolish(""), Ok(false));
        assert!(parse_boolish("invalid").is_err());
    }

    #[test]
    fn test_no_webui_cli_parsing() {
        let default_cli = Cli::try_parse_from(["r3-server", "start"]).unwrap();
        if let Command::Start(args) = default_cli.command {
            assert!(!args.no_webui);
            assert_eq!(args.webui, "127.0.0.1:46492".parse().unwrap());
        } else {
            panic!("expected Start command");
        }

        let flag_cli = Cli::try_parse_from(["r3-server", "start", "--no-webui"]).unwrap();
        if let Command::Start(args) = flag_cli.command {
            assert!(args.no_webui);
        } else {
            panic!("expected Start command");
        }

        let short_flag_cli = Cli::try_parse_from(["r3-server", "start", "-n"]).unwrap();
        if let Command::Start(args) = short_flag_cli.command {
            assert!(args.no_webui);
        } else {
            panic!("expected Start command");
        }

        let with_webui_cli = Cli::try_parse_from([
            "r3-server",
            "start",
            "--webui",
            "0.0.0.0:8080",
            "--no-webui",
        ])
        .unwrap();
        if let Command::Start(args) = with_webui_cli.command {
            assert!(args.no_webui);
            assert_eq!(args.webui, "0.0.0.0:8080".parse().unwrap());
        } else {
            panic!("expected Start command");
        }

        let explicit_false = Cli::try_parse_from(["r3-server", "start", "--no-webui=0"]).unwrap();
        if let Command::Start(args) = explicit_false.command {
            assert!(!args.no_webui);
        } else {
            panic!("expected Start command");
        }

        let explicit_true = Cli::try_parse_from(["r3-server", "start", "--no-webui=1"]).unwrap();
        if let Command::Start(args) = explicit_true.command {
            assert!(args.no_webui);
        } else {
            panic!("expected Start command");
        }
    }

    fn start_args(args: &[&str]) -> StartArgs {
        match Cli::try_parse_from(args).unwrap().command {
            Command::Start(args) => args,
            _ => panic!("expected Start command"),
        }
    }

    #[test]
    fn the_webui_listener_is_on_unless_turned_off() {
        assert!(start_args(&["r3-server", "start"]).webui_listen);
        assert!(start_args(&["r3-server", "start", "--webui-listen"]).webui_listen);
        assert!(!start_args(&["r3-server", "start", "--webui-listen=false"]).webui_listen);
        assert!(!start_args(&["r3-server", "start", "--webui-listen", "0"]).webui_listen);
    }

    /// Runs itself again in a child process that has the variables. Setting them in this process
    /// is unsound, because the SQLite of other test threads reads the environment with `getenv`.
    #[test]
    fn test_no_webui_env_parsing() {
        if std::env::var_os("R3V3RS3_NO_WEBUI").is_some() {
            assert!(start_args(&["r3-server", "start"]).no_webui);
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "args::tests::test_no_webui_env_parsing"])
            .env("R3V3RS3_NO_WEBUI", "1")
            .env("R3V3RS3_WEBUI", "127.0.0.1:46492")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // A filter that matches no test also exits with success.
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}
