//! A command line client for the r3v3rs3 admin API.
//!
//! `login` runs the OAuth 2.1 authorization code flow in the browser and stores the tokens.

#![forbid(unsafe_code)]

mod api_client;
mod oauth;
#[cfg(test)]
mod operations;
mod terminal;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use sha2::Digest;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "r3",
    bin_name = "r3",
    about = "A command line client for the r3v3rs3 admin API"
)]
struct Args {
    /// The origin of the admin API, for example http://127.0.0.1:46492. Every command
    /// except `update` needs it.
    server: Option<String>,

    /// An access token instead of the stored tokens, for scripts.
    #[arg(long, env = "R3V3RS3_TOKEN", hide_env_values = true)]
    token: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Runs the OAuth authorization flow in the browser and stores the tokens.
    Login,
    /// Manage listening ports.
    #[command(subcommand)]
    Port(PortCommand),
    /// Manage reverse proxies.
    #[command(subcommand)]
    Proxy(ProxyCommand),
    /// Inspect live HTTP traffic and long-lived connections.
    #[command(subcommand)]
    Traffic(TrafficCommand),
    /// Manage TLS/SSL certificates.
    #[command(subcommand)]
    Cert(CertCommand),
    /// Manage ACME automatic certificate orders.
    #[command(subcommand)]
    Acme(AcmeCommand),
    /// Manage IP/CIDR and country access lists.
    #[command(subcommand)]
    Acl(AclCommand),
    /// Manage error page themes and dynamic template variables.
    #[command(subcommand)]
    ErrorPageTheme(ErrorPageThemeCommand),
    /// Manage DNS provider credentials for DNS-01 ACME.
    #[command(subcommand)]
    Dns(DnsCommand),
    /// Manage deployed applications.
    #[command(subcommand)]
    App(AppCommand),
    /// Manage database services.
    #[command(subcommand)]
    Db(DbCommand),
    /// Manage database backups.
    #[command(subcommand)]
    Backup(BackupCommand),
    /// Manage platform disaster recovery snapshots (.r3bundle).
    #[command(subcommand)]
    Dr(DrCommand),
    /// Manage multi-node agent targets.
    #[command(subcommand)]
    Target(TargetCommand),
    /// Manage projects and shared environment variables.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Manage environment variable groups shared by apps.
    #[command(subcommand)]
    EnvGroup(EnvGroupCommand),
    /// Show or download the CDN IP ranges that restore client addresses.
    #[command(subcommand)]
    Cdn(CdnCommand),
    /// Show the service discovery sources (Docker labels, etcd).
    #[command(subcommand)]
    Discovery(DiscoveryCommand),
    /// Read the log rows of `server` or of a port or proxy id.
    GetLogs {
        id: String,
        /// The oldest row, as Unix seconds.
        #[arg(long)]
        since: Option<i64>,
        /// The newest row, as Unix seconds.
        #[arg(long)]
        until: Option<i64>,
        /// The most rows: 100 by default, at most 500.
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Show the dashboard summary.
    GetDashboard,
    /// Check, call and list any gRPC server.
    #[command(subcommand)]
    Grpc(GrpcCommand),
    /// Read the audit log.
    #[command(subcommand)]
    Audit(AuditCommand),
    /// Browse and install applications from the App Store catalog.
    #[command(subcommand)]
    Store(StoreCommand),
    /// Manage security rules and banned IP addresses.
    #[command(subcommand)]
    Security(SecurityCommand),
    /// Manage outbound webhook integrations.
    #[command(subcommand)]
    Webhook(WebhookCommand),
    /// Manage container registries for private image pulls.
    #[command(subcommand)]
    Registry(RegistryCommand),
    /// Manage Git provider connections and repositories.
    #[command(subcommand)]
    Git(GitCommand),
    /// Manage user accounts.
    #[command(subcommand)]
    Account(AccountCommand),
    /// Manage persistent API tokens.
    #[command(subcommand)]
    Token(TokenCommand),
    /// Manage scheduled background cron commands for applications.
    #[command(subcommand)]
    Cron(CronCommand),
    /// Manage server settings and configuration backup/restore.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage platform operations and system metrics.
    #[command(subcommand)]
    Platform(PlatformCommand),
    /// Apply a declarative YAML or JSON manifest to configure ports, proxies, and apps.
    Apply {
        /// Path to manifest file, or '-' to read from standard input.
        #[arg(short = 'f', long = "file")]
        file: String,
    },
    /// Installs the newest release of this client over the running binary.
    Update,
}

#[derive(Debug, Subcommand)]
pub enum PortCommand {
    /// Lists all configured ports.
    #[command(alias = "ls")]
    List,
    /// Shows configuration of a port.
    Get { id: String },
    /// Shows whether a port listens and why it does not.
    GetStatus { id: String },
    /// Lists the network interfaces and addresses a port can bind.
    ListNetworkInterfaces,
    /// Adds a port from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates a port from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes a port.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Resets a port listener.
    Reset { id: String },
    /// Enables or disables TLS 1.3 0-RTT early data on a port.
    UpdateEarlyData {
        id: String,
        /// `--enable false` turns early data off; a bare bool flag could only turn it on.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        enable: bool,
    },
    /// Makes the upstream servers of a TCP or UDP port see the client address (needs
    /// CAP_NET_ADMIN on the server and an upstream that is not a loopback address).
    UpdateTransparent {
        id: String,
        /// `--enable false` turns the option off; a bare bool flag could only turn it on.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        enable: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProxyCommand {
    /// Lists all proxies.
    #[command(alias = "ls")]
    List,
    /// Shows configuration of a proxy.
    Get { id: String },
    /// Adds a proxy from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates a proxy from inline JSON/YAML, a file path, or stdin ('-'). The proxy of a platform
    /// app takes only the settings that do not come from the app.
    Update { id: String, payload: String },
    /// Shows live status of a proxy.
    GetStatus { id: String },
    /// Deletes a proxy.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Purges cache for a proxy.
    PurgeCache {
        id: String,
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Checks gRPC upstream health status using grpc.health.v1.Health/Check protocol.
    CheckGrpcHealth {
        id: String,
        /// Optional service name to check. Empty string checks overall server health.
        #[arg(short, long)]
        service: Option<String>,
        /// Optional direct target URL override.
        #[arg(short, long)]
        target_url: Option<String>,
    },
    /// Manages pre-shared compression dictionaries (RFC 9651 / RFC 9652) of an HTTP proxy.
    #[command(subcommand)]
    Dictionary(ProxyDictionaryCommand),
    /// Audits and hardens HTTP response security headers (OWASP/HSTS/CSP).
    #[command(subcommand)]
    SecurityHeaders(ProxySecurityHeadersCommand),
    /// Shows the RFC 9218 HTTP/2 & HTTP/3 stream priority settings of a proxy.
    GetStreamPriority { id: String },
    /// Changes the RFC 9218 stream priority and adaptive concurrency settings of a proxy.
    UpdateStreamPriority {
        id: String,
        /// Enable or disable stream priority optimization (`--enable true` or `--enable false`).
        #[arg(long, action = clap::ArgAction::Set)]
        enable: bool,
        /// Forward RFC 9218 Priority header upstream.
        #[arg(long)]
        inject_header: Option<bool>,
        /// Apply adaptive concurrency backpressure.
        #[arg(long)]
        adaptive_concurrency: Option<bool>,
    },
    /// Calls a unary gRPC method on the upstream of a proxy; the payload (inline JSON/YAML, a
    /// file path, or stdin '-') holds `service`, `method`, `payload` and `metadata`.
    InvokeGrpc { id: String, payload: String },
    /// Lists the gRPC services behind a proxy through server reflection; the optional payload
    /// holds `service_name`.
    ReflectGrpc { id: String, payload: Option<String> },
    /// Shows where a proxy definition would send a request, without sending it. The payload
    /// (inline JSON/YAML, a file path, or stdin '-') holds `proxy`, `url`, `method` and `client_ip`.
    Preview { payload: String },
}

#[derive(Debug, Subcommand)]
pub enum ProxySecurityHeadersCommand {
    /// Shows the security scorecard and missing headers of an HTTP proxy.
    Get { id: String },
    /// Applies a predefined OWASP security profile (strict, balanced, api-only, spa) to a proxy.
    ApplyProfile {
        id: String,
        /// Predefined profile: `strict`, `balanced`, `api-only`, or `spa`.
        profile: String,
    },
    /// Lists all available predefined OWASP security hardening profiles.
    #[command(alias = "ls")]
    ListProfiles,
}

#[derive(Debug, Subcommand)]
pub enum ProxyDictionaryCommand {
    /// Lists all compression dictionaries of a proxy.
    #[command(alias = "ls")]
    List { proxy_id: String },
    /// Shows a compression dictionary by proxy id and dictionary id.
    Get { proxy_id: String, dict_id: String },
    /// Adds a compression dictionary to an HTTP proxy; the server computes its hash.
    Create {
        proxy_id: String,
        #[arg(short, long)]
        name: String,
        #[arg(short, long)]
        match_pattern: String,
        #[arg(short, long)]
        path: String,
        /// Raw dictionary data or @file path.
        #[arg(short, long)]
        data: String,
    },
    /// Deletes a compression dictionary from a proxy.
    #[command(alias = "rm")]
    Delete { proxy_id: String, dict_id: String },
}

#[derive(Debug, Subcommand)]
pub enum TrafficCommand {
    /// Manage active long-lived connections and streams.
    #[command(subcommand)]
    Connections(ConnectionsCommand),
    /// Shows HTTP/2 & HTTP/3 stream priority and adaptive concurrency statistics.
    GetPriorityStats,
    /// Shows geographic traffic distribution by country.
    GetGeo,
    /// Lists recent access log entries as JSON, newest first.
    Get {
        /// Only entries of this proxy.
        #[arg(long)]
        resource_id: Option<String>,
        #[arg(long)]
        status: Option<u16>,
        /// Only entries whose host, path or client holds this text.
        #[arg(long)]
        search: Option<String>,
        /// Only entries from this ISO country code.
        #[arg(long)]
        country: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Shows one access log entry.
    GetEntry { id: u64 },
    /// Prints new access log entries as they arrive, until Ctrl-C.
    Stream {
        /// Only entries of this proxy.
        #[arg(long)]
        resource_id: Option<String>,
        #[arg(long)]
        status: Option<u16>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        country: Option<String>,
    },
    /// Sends an HTTP request again: the captured access log entry `--entry <id>`, or a request
    /// from inline JSON/YAML, a file path, or stdin ('-'): `method`, `url`, `headers`, `body`,
    /// `timeout_ms`, `allow_internal`. A redirect is not followed.
    ReplayRequest {
        #[arg(required_unless_present = "entry", conflicts_with = "entry")]
        payload: Option<String>,
        /// The id of the access log entry to send again.
        #[arg(long)]
        entry: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConnectionsCommand {
    /// Lists active long-lived connections and streams.
    #[command(alias = "ls")]
    List {
        /// Optional proxy ID filter.
        #[arg(short, long)]
        proxy: Option<String>,
    },
    /// Terminates an active connection by its unique ID.
    Terminate {
        /// Active connection ID.
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CertCommand {
    /// Lists all TLS certificates.
    #[command(alias = "ls")]
    List,
    /// Shows details of a certificate.
    Get { id: String },
    /// Uploads a certificate and private key.
    Upload {
        #[arg(long)]
        cert: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Deletes a certificate.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Checks domain certificate coverage.
    CheckCoverage,
    /// Certificate Transparency log monitor commands.
    #[command(subcommand)]
    Ct(CtCommand),
    /// Creates a self-signed certificate; without --ca a new CA is created and stored.
    CreateSelfSigned {
        /// A subject name; repeat for several names.
        #[arg(long = "san", required = true)]
        san: Vec<String>,
        /// The id of the CA certificate that signs it.
        #[arg(long)]
        ca: Option<String>,
        /// `server` (default) or `client`.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Saves the certificate archive (chain and private key, tar.gz) to a file.
    Download {
        id: String,
        /// The file to write; default: `<id>.tar.gz`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Deletes several certificates at once.
    DeleteMany {
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// Checks that a domain has a CNAME record pointing at the expected host.
    VerifyCname {
        #[arg(long)]
        domain: String,
        /// The host the CNAME must point at; default: the host of the public URL.
        #[arg(long)]
        expected_target: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum CtCommand {
    /// Shows Certificate Transparency monitor status.
    GetStatus,
    /// Shows Certificate Transparency monitor configuration.
    GetConfig,
    /// Updates Certificate Transparency monitor configuration.
    UpdateConfig {
        /// Enable or disable CT monitoring.
        #[arg(long)]
        enable: Option<bool>,
        /// Comma-separated list of additional domains to monitor.
        #[arg(long)]
        domains: Option<String>,
        /// Enable or disable auto-discovering domains from certs and ACME.
        #[arg(long)]
        auto_discover: Option<bool>,
        /// Comma-separated list of allowed/trusted CA issuer substrings.
        #[arg(long)]
        allowed_issuers: Option<String>,
        /// Alert on unknown/unauthorized CA issuers.
        #[arg(long)]
        alert_unknown: Option<bool>,
        /// Check interval in seconds.
        #[arg(long)]
        interval: Option<u64>,
        /// Custom CT API URL template.
        #[arg(long)]
        api_url: Option<String>,
    },
    /// Triggers an immediate check of Certificate Transparency logs.
    CheckNow {
        /// Optional specific domain to check.
        #[arg(long)]
        domain: Option<String>,
    },
    /// Lists discovered Certificate Transparency log entries and rogue certificate alerts.
    #[command(alias = "ls")]
    ListEntries {
        /// Optional domain filter.
        #[arg(long)]
        domain: Option<String>,
        /// Show only rogue or suspicious certificates.
        #[arg(long)]
        rogue_only: bool,
        /// Maximum number of records to return.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Dismisses or resolves a Certificate Transparency alert.
    DismissAlert {
        /// Unique entry ID to dismiss.
        id: String,
        /// Optional status (investigating, dismissed, confirmed_rogue).
        #[arg(long)]
        status: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AcmeCommand {
    /// Lists all ACME certificate orders.
    #[command(alias = "ls")]
    List,
    /// Shows details of an ACME order.
    Get { id: String },
    /// Adds an ACME order from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates an ACME order from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes an ACME order.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Triggers immediate renewal/issuance order for an ACME entry.
    Request { id: String },
    /// Shows CNAME delegation instructions and public DNS verification status for an ACME order.
    GetCnameInstructions { id: String },
}

#[derive(Debug, Subcommand)]
pub enum AclCommand {
    /// Lists all access lists.
    #[command(alias = "ls")]
    List,
    /// Shows details of an access list.
    Get { id: String },
    /// Adds an access list from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates an access list from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes an access list.
    #[command(alias = "rm")]
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum ErrorPageThemeCommand {
    /// Lists all error page themes.
    #[command(alias = "ls")]
    List,
    /// Shows an error page theme by id.
    Get { id: String },
    /// Adds an error page theme from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates an error page theme from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes an error page theme.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Resets error page themes to standard default templates.
    Reset,
}

#[derive(Debug, Subcommand)]
pub enum DnsCommand {
    /// Lists all DNS provider credentials.
    #[command(alias = "ls")]
    List,
    /// Shows details of a DNS credential entry.
    Get { id: String },
    /// Adds a DNS credential entry from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates a DNS credential entry from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes a DNS credential entry.
    #[command(alias = "rm")]
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum AppCommand {
    /// Lists deployed applications.
    #[command(alias = "ls")]
    List,
    /// Lists, downloads, uploads and deletes files inside the volumes of a running app.
    #[command(subcommand)]
    Files(AppFilesCommand),
    /// Backs up, restores, exports and imports the volumes of an app.
    #[command(subcommand)]
    Volumes(AppVolumesCommand),
    /// Opens an interactive shell in the container of an app; exit the shell to leave.
    OpenTerminal {
        id: String,
        /// The shell to start, for example `/bin/bash`; default: the server's choice.
        #[arg(long)]
        shell: Option<String>,
    },
    /// Prints the container log of an app as it is written, until Ctrl-C.
    StreamLogs {
        id: String,
        /// The log lines to print first (the server caps it).
        #[arg(long)]
        tail: Option<u32>,
        /// The Compose service to follow.
        #[arg(long)]
        service: Option<String>,
    },
    /// Shows configuration of an application.
    Get { id: String },
    /// Shows unified dashboard summary of an application.
    GetDashboard { id: String },
    /// Adds an application from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates an application from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Triggers a deployment for an application.
    Deploy { id: String },
    /// Cancels an in-progress or pending deployment.
    CancelDeployment { id: String },
    /// Rolls back an application to the previous deployment.
    RollbackDeployment { id: String },
    /// Starts the stopped containers of an application again, without a build or a pull.
    Start { id: String },
    /// Stops the containers of an application; its domains answer 503 until it starts.
    Stop { id: String },
    /// Stops and starts the containers of an application.
    Restart { id: String },
    /// Deletes an application.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Displays application logs.
    GetLogs {
        id: String,
        #[arg(long, default_value = "100")]
        tail: usize,
    },
    /// Shows environment variables of an application.
    GetEnv { id: String },
    /// Updates environment variables of an application (KEY=VALUE pairs).
    UpdateEnv {
        id: String,
        #[arg(required = true)]
        pairs: Vec<String>,
    },
    /// Generates cryptographically secure secrets for missing or placeholder environment variables of an application.
    GenerateEnvSecrets {
        id: String,
        /// Save the generated secrets directly to the application; `--save false` only shows
        /// them.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        save: bool,
        /// Overwrite existing non-empty values.
        #[arg(long)]
        overwrite: bool,
    },
    /// Resolves an environment variable template (.env text or file) and generates cryptographically secure secrets.
    ResolveComposeEnvTemplate {
        /// Raw template string to resolve.
        #[arg(long)]
        template: Option<String>,
        /// Path to a .env template file to resolve.
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Overwrite existing non-empty values.
        #[arg(long)]
        overwrite: bool,
    },
    /// Shows container log file sizes of an application.
    GetLogSize { id: String },
    /// Deletes the rotated container log files of an application.
    VacuumLogs { id: String },
    /// Shows live container resource throttling, CFS quota, and OOM diagnostic status.
    GetResourceDiagnostics { id: String },
    /// Shows the deploy hooks (pre-deploy, post-deploy) of an app.
    GetHooks { id: String },
    /// Replaces the deploy hooks of an app; a hook left out is removed, no flag removes both.
    UpdateHooks {
        id: String,
        /// Command to execute before routing traffic (e.g. migrations).
        #[arg(long)]
        pre_deploy: Option<String>,
        /// Command to execute after new version is healthy (e.g. cache warmup).
        #[arg(long)]
        post_deploy: Option<String>,
    },
    /// Checks the registry for a newer image tag or digest of an app.
    CheckUpdate { id: String },
    /// Lists the deployments of an app.
    ListDeployments { id: String },
    /// Shows one deployment.
    GetDeployment { id: String },
    /// Approves a deployment that waits for approval.
    ApproveDeployment { id: String },
    /// Rejects a deployment that waits for approval.
    RejectDeployment { id: String },
    /// Shows the CPU, memory and network history of an app.
    GetMetrics {
        id: String,
        /// How far back the history goes, from 1 to 24 hours.
        #[arg(long)]
        hours: Option<u32>,
    },
    /// Shows the state of each service of a Compose app.
    GetServices { id: String },
    /// Shows the service graph of a Compose app.
    GetTopology { id: String },
    /// Updates an App Store app to the image of its newer catalog entry.
    UpgradeCatalog { id: String },
    /// Sets the Git token of an app, read from standard input so it stays out of the process list.
    UpdateGitToken { id: String },
    /// Removes the Git token of an app.
    DeleteGitToken { id: String },
    /// Creates a new push webhook secret; the answer shows it once.
    CreateWebhookSecret { id: String },
    /// Removes the push webhook secret of an app.
    DeleteWebhookSecret { id: String },
    /// Installs the push webhook in the repository through the app's Git connection.
    InstallHook { id: String },
}

#[derive(Debug, Subcommand)]
pub enum DbCommand {
    /// Lists all managed databases.
    #[command(alias = "ls")]
    List,
    /// Shows configuration of a database.
    GetApp { id: String },
    /// Provisions a new database container. The server generates its password.
    Create {
        #[arg(long)]
        name: String,
        /// The engine: postgres, mysql, mariadb, mongodb or redis.
        #[arg(long)]
        engine: String,
        /// An image tag of the engine catalog, such as postgres:18-alpine. Default: the first
        /// version that the server lists.
        #[arg(long)]
        version: Option<String>,
    },
    /// Deletes a database container.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Clones a database to a new instance.
    Clone {
        id: String,
        #[arg(long)]
        name: String,
    },
    /// Creates a read replica of a database.
    CreateReplica {
        id: String,
        #[arg(long)]
        name: String,
    },
    /// Lists the read replicas of a database.
    ListReplicas { id: String },
    /// Downloads the database engine catalog again.
    RefreshEngines,
    /// Lists the database engines of the catalog and their versions.
    ListEngines,
    /// Displays database container logs.
    GetAppLogs {
        id: String,
        #[arg(long, default_value = "100")]
        tail: usize,
    },
    /// Shows the root account and every tenant with their passwords (Admin, audited).
    GetCredentials { id: String },
    /// Lists the tenants of a shared database server and the apps of each.
    ListTenants { id: String },
    /// Gives the root account or a tenant a new password and redeploys its apps (Admin).
    ResetPassword {
        id: String,
        /// The tenant whose password changes. Without it the root password changes.
        #[arg(long)]
        tenant: Option<String>,
    },
    /// Deletes a tenant that no app uses, with its user and its data (Admin).
    DeleteTenant { id: String, tenant: String },
}

#[derive(Debug, Subcommand)]
pub enum BackupCommand {
    /// Lists backups for a database.
    #[command(alias = "ls")]
    List { database_id: String },
    /// Triggers an immediate backup for a database.
    Create { database_id: String },
    /// Restores a database from a backup.
    Restore {
        database_id: String,
        backup_id: String,
    },
    /// Deletes a backup snapshot.
    #[command(alias = "rm")]
    Delete {
        database_id: String,
        backup_id: String,
    },
    /// Shows backup configuration.
    GetConfig,
    /// Replaces the backup configuration from inline JSON/YAML, a file path, or stdin ('-'),
    /// in the form that `backup config` prints.
    UpdateConfig { payload: String },
    /// Tests decompression and format integrity of a database backup.
    Test {
        database_id: String,
        backup_id: String,
    },
    /// Shows the point-in-time recovery window of a database over every timeline of its archive.
    GetPitrRange { database_id: String },
    /// Restores a database to a point in time, to the second, from its base backup and its
    /// archived change log (WAL, binary log, oplog or AOF).
    RestorePitr {
        database_id: String,
        target_time: u64,
        #[arg(long)]
        new_name: Option<String>,
        #[arg(long)]
        host_port: Option<u16>,
    },
    /// Archives the change log of the running database now, so the recovery window reaches the
    /// present.
    ArchiveWal { database_id: String },
    /// Lists the archived log files of a database.
    ListWalSegments { database_id: String },
    /// Lists the backups of every database.
    ListAll,
    /// Summarizes the backups of every database.
    GetOverview,
    /// Runs a backup of a database now, with the retention and S3 replication of the settings.
    RunNow { database_id: String },
    /// Lists the backup snapshots in the S3 bucket of the backup settings.
    ListS3 {
        /// Only the snapshots of this database name.
        #[arg(long)]
        database: Option<String>,
    },
    /// Saves a stored backup of a database to a local file.
    Download {
        database_id: String,
        backup_id: String,
        /// The file to write; default: `<backup_id>`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Saves an S3 backup snapshot to a local file.
    DownloadS3 {
        /// The S3 object key from `backup list-s3`.
        #[arg(long)]
        key: String,
        /// The file to write; default: the last part of the key.
        #[arg(long)]
        output: Option<String>,
    },
    /// Restores a database from an S3 snapshot, into a database or into a new one.
    RestoreS3 {
        /// The S3 object key from `backup list-s3`.
        key: String,
        /// The database to restore into.
        #[arg(long)]
        target_db: Option<String>,
        /// The name of a new database to create from the snapshot.
        #[arg(long)]
        new_name: Option<String>,
        /// The engine of the new database, when the key does not name it.
        #[arg(long)]
        engine: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DrCommand {
    /// Lists all full platform disaster recovery backup snapshots (.r3bundle).
    #[command(alias = "ls")]
    List,
    /// Creates an encrypted full platform disaster recovery snapshot (.r3bundle).
    Create {
        /// Passphrase that encrypts the disaster recovery bundle.
        #[arg(long)]
        passphrase: String,
        /// Do not replicate the snapshot to remote S3 storage.
        #[arg(long)]
        no_s3: bool,
        /// Add the local database and volume backups of the server. The bundle grows by their size.
        #[arg(long)]
        include_backups: bool,
    },
    /// Restores a full disaster recovery snapshot by backup ID.
    Restore {
        backup_id: String,
        /// Passphrase that decrypts the disaster recovery bundle.
        #[arg(long)]
        passphrase: String,
    },
    /// Deletes a disaster recovery backup snapshot by ID.
    #[command(alias = "rm")]
    Delete { backup_id: String },
    /// Downloads a disaster recovery backup snapshot (.r3bundle) to disk.
    Download {
        backup_id: String,
        /// Path to save the downloaded bundle file.
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Restores a disaster recovery bundle (.r3bundle) from a local file.
    RestoreUpload {
        /// Path to the .r3bundle file to restore.
        #[arg(short, long)]
        file: String,
        /// Passphrase that decrypts the disaster recovery bundle.
        #[arg(long)]
        passphrase: String,
    },
    /// Lists the copies of disaster recovery snapshots in the S3 bucket.
    ListS3,
    /// Downloads the S3 copy of a disaster recovery snapshot (.r3bundle) to disk.
    DownloadS3 {
        backup_id: String,
        /// Path to save the downloaded bundle file.
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Restores the S3 copy of a disaster recovery snapshot by backup ID.
    RestoreS3 {
        backup_id: String,
        /// Passphrase that decrypts the disaster recovery bundle.
        #[arg(long)]
        passphrase: String,
    },
    /// Deletes the S3 copy of a disaster recovery snapshot; the snapshot on the server stays.
    DeleteS3 { backup_id: String },
}

#[derive(Debug, Subcommand)]
pub enum TargetCommand {
    /// Lists all multi-node agent targets.
    #[command(alias = "ls")]
    List,
    /// Shows details of a target node.
    Get { id: String },
    /// Enrolls a new target node.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        region: Option<String>,
    },
    /// Deletes a target node.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Drains a target node for maintenance.
    Drain { id: String },
    /// Undrains a target node, restoring it to traffic.
    Undrain { id: String },
    /// Sets or clears the geographical region of a target node (e.g. "eu", "na", "tr", "apac").
    UpdateRegion {
        id: String,
        #[arg(long)]
        region: Option<String>,
    },
    /// Replaces the enrollment token of an agent target; the old token stops working.
    CreateToken { id: String },
    /// Upgrades the agent binary on a target node.
    Upgrade { id: String },
    /// Upgrades the agent binary on all connected target nodes that run an older version.
    UpgradeAll,
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Lists all projects and their environments.
    #[command(alias = "ls")]
    List,
    /// Shows details of a project.
    Get { id: String },
    /// Creates a new project.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Deletes a project.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Synchronizes shared environment variables between project environments.
    SyncEnvironmentEnv {
        #[arg(long)]
        project: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Renames a project or changes its description.
    Update {
        id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Creates an environment in a project.
    CreateEnvironment {
        project: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Shows an environment of a project.
    GetEnvironment { project: String, env: String },
    /// Renames an environment or changes its description.
    UpdateEnvironment {
        project: String,
        env: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Deletes an environment of a project.
    DeleteEnvironment { project: String, env: String },
    /// Lists the variables of an environment; secret values are never shown.
    GetEnvironmentEnv { project: String, env: String },
    /// Replaces the variables of an environment from inline JSON/YAML, a file path, or stdin ('-').
    UpdateEnvironmentEnv {
        project: String,
        env: String,
        payload: String,
    },
    /// Compares the variables of two environments of a project.
    DiffEnvironments {
        project: String,
        source: String,
        target: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CdnCommand {
    /// Shows the loaded CDN IP ranges per provider and the last download errors.
    GetStatus,
    /// Downloads the CDN IP ranges from every provider now and applies them.
    RefreshRanges,
}

#[derive(Debug, Subcommand)]
pub enum AppFilesCommand {
    /// Lists a directory inside a volume of the app.
    #[command(alias = "ls")]
    List {
        id: String,
        /// The absolute directory path inside the container.
        #[arg(long)]
        path: String,
    },
    /// Saves a file of the app to a local file.
    Download {
        id: String,
        /// The absolute file path inside the container.
        #[arg(long)]
        path: String,
        /// The local file to write; default: the file name of `--path`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Writes a local file into a writable volume of the app.
    Upload {
        id: String,
        /// The absolute file path inside the container.
        #[arg(long)]
        path: String,
        /// The local file to send.
        #[arg(long)]
        file: String,
    },
    /// Deletes a file or directory inside a writable volume of the app.
    #[command(alias = "rm")]
    Delete {
        id: String,
        #[arg(long)]
        path: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum AppVolumesCommand {
    /// Lists the stored backups of a volume.
    ListBackups { id: String, volume: String },
    /// Stores a snapshot backup of a volume now.
    CreateBackup { id: String, volume: String },
    /// Replaces the content of a volume with a stored backup.
    RestoreBackup {
        id: String,
        volume: String,
        backup_id: String,
    },
    /// Deletes a stored volume backup.
    DeleteBackup {
        id: String,
        volume: String,
        backup_id: String,
    },
    /// Saves a stored volume backup (tar.gz) to a local file.
    DownloadBackup {
        id: String,
        volume: String,
        backup_id: String,
        /// The file to write; default: `<volume>-<backup_id>.tar.gz`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Saves the whole content of a volume as a tar.gz archive.
    ExportArchive {
        id: String,
        volume: String,
        /// The file to write; default: `<volume>-export.tar.gz`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Extracts a local tar or tar.gz archive into a volume.
    ImportArchive {
        id: String,
        volume: String,
        /// The local archive to send.
        #[arg(long)]
        file: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum GrpcCommand {
    /// Runs grpc.health.v1.Health/Check; the payload (inline JSON/YAML, a file path, or stdin
    /// '-') holds `target_url` and `service`.
    CheckHealth { payload: String },
    /// Calls a unary method; the payload holds `target_url`, `service`, `method`, `payload`
    /// and `metadata`.
    Invoke { payload: String },
    /// Lists services through server reflection; the payload holds `target_url` and
    /// `service_name`.
    Reflect { payload: String },
}

#[derive(Debug, Subcommand)]
pub enum DiscoveryCommand {
    /// Lists the discovery sources with their state and last sync.
    #[command(alias = "ls")]
    ListStatus,
}

#[derive(Debug, Subcommand)]
pub enum AuditCommand {
    /// Lists audit records as JSON, newest first.
    #[command(alias = "ls")]
    ListLog {
        /// Only records after this time, as Unix milliseconds.
        #[arg(long)]
        since: Option<u64>,
        /// Only records before this time, as Unix milliseconds.
        #[arg(long)]
        until: Option<u64>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        resource_id: Option<String>,
        /// Only records of this action, for example `create_proxy`.
        #[arg(long)]
        action: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvGroupCommand {
    /// Lists the environment variable groups.
    #[command(alias = "ls")]
    List,
    /// Shows a group; secret values are never shown.
    Get { id: String },
    /// Adds a group from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Replaces a group from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes a group.
    #[command(alias = "rm")]
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum StoreCommand {
    /// Lists available applications in the App Store catalog.
    #[command(alias = "ls")]
    Get,
    /// Refreshes the local App Store catalog from the upstream repository.
    Refresh,
    /// Installs and routes an application from the App Store catalog.
    InstallApp {
        #[arg(long)]
        app_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        domain: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecurityCommand {
    /// Lists all banned IP addresses.
    #[command(alias = "ls")]
    ListBannedIps,
    /// Unbans an IP address.
    UnbanIp { ip: String },
    /// Lists all quarantined IP addresses.
    ListQuarantinedIps,
    /// Quarantines an IP address manually.
    QuarantineIp {
        /// Target IP address to quarantine.
        ip: String,
        /// Reason for quarantine.
        #[arg(long, short = 'r')]
        reason: Option<String>,
        /// Duration in seconds.
        #[arg(long, short = 'd')]
        duration_seconds: Option<u64>,
    },
    /// Releases an IP address from quarantine.
    UnquarantineIp {
        /// Target IP address to release.
        ip: String,
    },
    /// Shows auto-quarantine threat detection configuration.
    GetQuarantineConfig,
    /// Updates auto-quarantine threat detection configuration.
    UpdateQuarantineConfig {
        /// Whether threat detection and quarantine is enabled.
        #[arg(long)]
        enabled: Option<bool>,
        /// Maximum violations allowed in sliding window before ban.
        #[arg(long)]
        max_violations: Option<u32>,
        /// Sliding window in seconds.
        #[arg(long)]
        window_seconds: Option<u64>,
        /// Ban duration in seconds.
        #[arg(long)]
        ban_duration_seconds: Option<u64>,
        /// Comma-separated status codes of r3v3rs3 responses that count as violations.
        #[arg(long)]
        block_status_codes: Option<String>,
        /// Comma-separated scanner paths, matched on whole path segments; each match is one
        /// violation (e.g. "/.env,/.git").
        #[arg(long)]
        scanner_patterns: Option<String>,
        /// Comma-separated addresses or CIDR networks that are never quarantined; "" clears it.
        #[arg(long)]
        allowed_ips: Option<String>,
    },
    /// Manage GeoIP MMDB database, MaxMind licensing, and automated updates.
    #[command(subcommand)]
    Geoip(GeoipCommand),
    /// Show or change the host firewall table (nftables) that r3v3rs3 keeps.
    #[command(subcommand)]
    Firewall(FirewallCommand),
    /// Shows the current system anomalies.
    GetSystemAnomalies,
    /// Shows the anomaly alert rules.
    GetAnomalyRules,
    /// Replaces the anomaly alert rules from inline JSON/YAML, a file path, or stdin ('-').
    UpdateAnomalyRules { payload: String },
    /// Dismisses every current anomaly alert.
    DismissAnomalies,
    /// Grades response header rules against the OWASP secure header recommendations. The
    /// payload (inline JSON/YAML, a file path, or stdin '-') holds `rules`.
    AnalyzeHeaders { payload: String },
}

#[derive(Debug, Subcommand)]
pub enum FirewallCommand {
    /// Shows whether the table is enabled, its open ports, warnings and the last error.
    GetStatus,
    /// Turns the table on or off and sets the extra ports.
    Update {
        /// Whether r3v3rs3 keeps the table.
        #[arg(long)]
        enabled: Option<bool>,
        /// Comma-separated extra ports such as "udp/51820,tcp/8443"; "" clears them.
        #[arg(long)]
        extra_ports: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum GeoipCommand {
    /// Shows GeoIP MMDB database status, build timestamp, and auto-update configuration.
    GetStatus,
    /// Downloads and hot-reloads the latest GeoLite2-Country database from MaxMind.
    UpdateDatabase,
    /// Updates GeoIP configuration, MaxMind license key, and auto-update interval.
    UpdateConfig {
        /// MaxMind account ID.
        #[arg(long)]
        account_id: Option<String>,
        /// MaxMind license key for GeoLite2-Country downloads.
        #[arg(long)]
        license_key: Option<String>,
        /// Custom path to the MMDB file.
        #[arg(long)]
        database: Option<String>,
        /// Enable or disable automatic periodic background updates.
        #[arg(long)]
        auto_update: Option<bool>,
        /// Background update interval in days (1 to 90).
        #[arg(long)]
        interval_days: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
pub enum WebhookCommand {
    /// Lists configured outbound webhooks.
    #[command(alias = "ls")]
    List,
    /// Shows details of an outbound webhook.
    Get { id: String },
    /// Adds an outbound webhook from inline JSON/YAML, a file path, or stdin ('-').
    Create { payload: String },
    /// Updates an outbound webhook from inline JSON/YAML, a file path, or stdin ('-').
    Update { id: String, payload: String },
    /// Deletes an outbound webhook.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Sends a test ping to an outbound webhook.
    Test { id: String },
}

#[derive(Debug, Subcommand)]
pub enum RegistryCommand {
    /// Lists configured container registries.
    #[command(alias = "ls")]
    List,
    /// Adds container registry credentials.
    Create {
        /// Server URL (e.g. docker.io, ghcr.io).
        #[arg(long)]
        server: Option<String>,
        /// Username for registry authentication.
        #[arg(short, long)]
        username: Option<String>,
        /// Password or personal access token.
        #[arg(short, long)]
        password: Option<String>,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Updates container registry credentials.
    Update {
        /// Registry ID to update.
        id: String,
        /// Server URL (e.g. docker.io, ghcr.io).
        #[arg(long)]
        server: Option<String>,
        /// Username for registry authentication.
        #[arg(short, long)]
        username: Option<String>,
        /// Password or personal access token.
        #[arg(short, long)]
        password: Option<String>,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Deletes a container registry.
    #[command(alias = "rm")]
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum GitCommand {
    /// Lists configured Git provider connections.
    #[command(alias = "ls")]
    List,
    /// Shows details of a Git provider connection.
    Get { id: String },
    /// Adds a Git provider connection (GitLab or Gitea).
    Create {
        /// Connection name (e.g. gitlab-work).
        #[arg(long)]
        name: Option<String>,
        /// Git provider type: gitlab or gitea.
        #[arg(long)]
        provider: Option<String>,
        /// Server URL for Gitea (or self-hosted GitLab).
        #[arg(long)]
        url: Option<String>,
        /// OAuth client ID.
        #[arg(long)]
        client_id: Option<String>,
        /// OAuth client secret.
        #[arg(long)]
        client_secret: Option<String>,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Deletes a Git provider connection.
    #[command(alias = "rm")]
    Delete { id: String },
    /// Lists accessible Git repositories for a connection.
    ListRepositories {
        /// Connection ID.
        id: String,
        /// Filter repositories by keyword search.
        #[arg(long)]
        search: Option<String>,
        /// Page number (starting at 1).
        #[arg(long)]
        page: Option<u32>,
    },
    /// Lists remote branches for a repository.
    ListBranches {
        /// Connection ID.
        id: String,
        /// Full repository name (e.g. owner/repo).
        #[arg(long)]
        repo: String,
    },
    /// Replaces a connection from inline JSON/YAML, a file path, or stdin ('-'); the client
    /// secret changes only when the payload holds `client_secret`.
    Update { id: String, payload: String },
    /// Prints the provider URL that grants the connection access in a browser.
    Authorize {
        id: String,
        /// The `/oauth/git/callback` URL of this panel.
        #[arg(long)]
        redirect_uri: String,
    },
    /// Prints the manifest form that registers a private GitHub App.
    CreateGithubApp {
        #[arg(long)]
        name: String,
        /// The `/oauth/git/callback` URL of this panel; GitHub returns the browser there.
        #[arg(long)]
        redirect_uri: String,
        /// The GitHub Enterprise URL.
        #[arg(long)]
        url: Option<String>,
        /// The organization that owns the app; without it the account of the admin owns it.
        #[arg(long)]
        organization: Option<String>,
    },
    /// Reads and stores the installation of a GitHub App connection.
    InstallGithubApp { id: String },
}

#[derive(Debug, Subcommand)]
pub enum AccountCommand {
    /// Lists all user accounts.
    #[command(alias = "ls")]
    List,
    /// Creates a new user account.
    Create {
        /// Username for the new account.
        #[arg(short, long)]
        username: Option<String>,
        /// Password for the new account.
        #[arg(short, long)]
        password: Option<String>,
        /// Role: admin, editor, or viewer.
        #[arg(short, long, default_value = "editor")]
        role: String,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Updates an existing user account.
    Update {
        /// Username of the account to update.
        username: String,
        /// New password. It also deletes the passkeys of the account.
        #[arg(short, long)]
        password: Option<String>,
        /// New role: admin, editor, or viewer. Without it the account keeps its role.
        #[arg(short, long)]
        role: Option<String>,
        /// Your current password. Required when you change the password of your own account.
        #[arg(long)]
        current_password: Option<String>,
        /// The TOTP code of your own account. Required with --current-password when TOTP is on.
        #[arg(long)]
        totp_code: Option<String>,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Deletes a user account.
    #[command(alias = "rm")]
    Delete { username: String },
}

#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Lists API tokens for the authenticated account.
    #[command(alias = "ls")]
    List,
    /// Creates a persistent API token.
    Create {
        /// Human-readable token name or label.
        #[arg(short, long)]
        name: Option<String>,
        /// Permission scope: read or edit.
        #[arg(short, long, default_value = "read")]
        scope: String,
        /// Inline JSON/YAML payload, file path, or '-' for stdin.
        payload: Option<String>,
    },
    /// Deletes an API token.
    #[command(alias = "rm")]
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum CronCommand {
    /// Lists scheduled background commands for an application.
    #[command(alias = "ls")]
    List { app_id: String },
    /// Adds a scheduled command to an application.
    Create {
        app_id: String,
        #[arg(long)]
        cron: String,
        #[arg(long)]
        command: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Updates a scheduled command on an application.
    Update {
        app_id: String,
        id: String,
        #[arg(long)]
        cron: Option<String>,
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        payload: Option<String>,
    },
    /// Deletes a scheduled command.
    #[command(alias = "rm")]
    Delete { app_id: String, id: String },
    /// Runs a scheduled command immediately.
    Run { app_id: String, id: String },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Shows the current application settings.
    Get,
    /// Replaces the application settings with a JSON or YAML file, or '-' for standard input.
    Update { payload: String },
    /// Exports all configuration to a backup file (secrets masked, accounts excluded).
    Backup {
        /// File path to save the backup to, or standard output if omitted.
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
    },
    /// Restores configuration from a backup file.
    Restore {
        /// File path of the backup to restore, or '-' to read from standard input.
        #[arg(short = 'f', long = "file")]
        file: String,
    },
    /// Sends a test notification to the saved notification webhook.
    TestNotification,
}

#[derive(Debug, Subcommand)]
pub enum PlatformCommand {
    /// Shows server status and runtime version.
    GetAppInfo,
    /// Shows the worker processes that serve the ports and their state.
    GetWorkers,
    /// Shows Prometheus system metrics and health.
    GetMetrics,
    /// Runs disk hygiene pruning (containers, unused images, build cache).
    RunPrune,
    /// Shows the Docker disk hygiene and garbage collector prune policy.
    GetPrunePolicy,
    /// Updates the Docker disk hygiene and garbage collector prune policy.
    UpdatePrunePolicy {
        /// Enable or disable automated scheduled pruning.
        #[arg(long)]
        enable: Option<bool>,
        /// Prune interval expression (e.g. 24h, 7days).
        #[arg(long)]
        interval: Option<String>,
        /// Emergency disk pressure threshold percentage (10-99).
        #[arg(long)]
        disk_pressure: Option<u8>,
        /// Prune unused/dangling container images.
        #[arg(long)]
        prune_images: Option<bool>,
        /// Prune unreferenced/anonymous volumes.
        #[arg(long)]
        prune_volumes: Option<bool>,
        /// Prune BuildKit build cache stages.
        #[arg(long)]
        prune_build_cache: Option<bool>,
        /// Prune stopped containers.
        #[arg(long)]
        prune_containers: Option<bool>,
        /// Auto-vacuum container log files.
        #[arg(long)]
        prune_logs: Option<bool>,
        /// Log file size threshold in MB before vacuuming.
        #[arg(long)]
        log_threshold_mb: Option<u64>,
        /// Largest log file of a newly deployed container, such as 50m.
        #[arg(long)]
        log_max_size: Option<String>,
        /// Number of log files kept for a newly deployed container.
        #[arg(long)]
        log_max_file: Option<u32>,
        /// Build cache retention limit in MB.
        #[arg(long)]
        keep_cache_mb: Option<u64>,
        /// Number of newest built images kept per app for rollback protection.
        #[arg(long)]
        kept_builds: Option<u32>,
        /// Prune dangling image layers only without untagging active versions.
        #[arg(long)]
        dangling_layers_only: Option<bool>,
    },
    /// Rotates the platform encryption key and re-encrypts all stored secrets.
    RotateKey,
    /// Lists the MCP sessions that hold a valid token.
    ListMcpSessions,
    /// Revokes an MCP session and its tokens.
    RevokeMcpSession { id: String },
    /// Saves the Grafana dashboard for the Prometheus metrics to a file.
    GetGrafanaDashboard {
        /// The file to write; default: `r3v3rs3-grafana.json`.
        #[arg(long)]
        output: Option<String>,
    },
    /// Deletes the rotated container log files across the platform.
    VacuumLogs {
        /// Optional minimum size threshold in MB for vacuuming.
        #[arg(long)]
        threshold_mb: Option<u64>,
    },
    /// Shows the host node resource threshold alert rules.
    GetNodeAlerts,
    /// Replaces the host node resource threshold alert rules: a threshold that is not given is
    /// removed, and the alerts are on unless `--enabled false` is given.
    UpdateNodeAlerts {
        /// `--enabled false` turns the node alerts off; a bare bool flag could only turn them on.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true")]
        enabled: bool,
        /// Minimum free disk space percentage threshold (e.g. 10).
        #[arg(long)]
        min_disk_percent: Option<u8>,
        /// Bandwidth spike threshold in bytes/sec (e.g. 104857600 for 100 MB/s).
        #[arg(long)]
        bandwidth_spike: Option<u64>,
        /// Maximum open file descriptor ratio percentage threshold (e.g. 80).
        #[arg(long)]
        max_fd_percent: Option<u8>,
        /// Maximum TCP TIME_WAIT socket count threshold (e.g. 10000).
        #[arg(long)]
        max_time_wait: Option<u32>,
    },
    /// Upgrades the server binary to the latest release and starts it.
    UpgradeServer,
    /// Shows the current progress of a running server upgrade.
    GetUpgradeStatus,
}

/// The client of every request to a r3v3rs3 server. Only the connection has a time limit: many
/// operations of the admin API answer after their work ended, and a transfer takes as long as its
/// file needs. The TCP keepalive of reqwest ends the wait for a server that is gone.
fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .context("failed to build the HTTP client")
}

/// The client of `r3 update`. The release files come at once, so a server that sends nothing for 30
/// seconds has stopped; a slow download that still moves goes on.
fn release_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(30))
        .build()
        .context("failed to build the HTTP client")
}

/// The origin of the server URL, without a trailing slash.
fn origin(server: &str) -> anyhow::Result<String> {
    let url: url::Url = server
        .parse()
        .map_err(|err| anyhow::anyhow!("invalid server URL: {err}"))?;
    Ok(url.origin().ascii_serialization())
}

/// The explicit `--token` of the command, or the stored tokens refreshed when needed.
async fn access_token_of(
    client: &reqwest::Client,
    server: &str,
    token: Option<String>,
) -> anyhow::Result<String> {
    match token {
        Some(token) => Ok(token),
        None => Ok(oauth::valid_tokens(client, server).await?.access_token),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The reqwest client of the transport builds on rustls without a default provider.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("failed to install the rustls crypto provider");
    let args = Args::parse();
    if let Command::Update = args.command {
        return update(&release_client()?).await;
    }
    let client = http_client()?;
    let server =
        origin(args.server.as_deref().context(
            "this command needs the server origin, for example http://127.0.0.1:46492",
        )?)?;
    if let Command::Login = args.command {
        return login(&client, &server).await;
    }
    run_with_token(&client, &server, args.token, args.command).await
}

async fn run_with_token(
    client: &reqwest::Client,
    server: &str,
    token: Option<String>,
    cmd: Command,
) -> anyhow::Result<()> {
    let access_token = access_token_of(client, server, token).await?;
    let api = api_client::ApiClient::new(client.clone(), server.to_string(), access_token);
    run_api(&api, cmd).await
}

async fn run_api(api: &api_client::ApiClient, cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Port(c) => run_port(api, c).await,
        Command::Proxy(c) => run_proxy(api, c).await,
        Command::Traffic(c) => run_traffic(api, c).await,
        Command::Cert(c) => run_cert(api, c).await,
        Command::Acme(c) => run_acme(api, c).await,
        Command::Acl(c) => run_acl(api, c).await,
        Command::ErrorPageTheme(c) => run_error_page_theme(api, c).await,
        Command::Dns(c) => run_dns(api, c).await,
        other => run_api_platform(api, other).await,
    }
}

async fn run_traffic(api: &api_client::ApiClient, cmd: TrafficCommand) -> anyhow::Result<()> {
    match cmd {
        TrafficCommand::Connections(conn_cmd) => run_traffic_connections(api, conn_cmd).await,
        TrafficCommand::GetPriorityStats => api.get_traffic_priority_stats().await,
        TrafficCommand::GetGeo => api.traffic_geo().await,
        TrafficCommand::Get {
            resource_id,
            status,
            search,
            country,
            limit,
        } => {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            let pairs = [
                ("resource_id", resource_id),
                ("status", status.map(|s| s.to_string())),
                ("search", search),
                ("country", country),
                ("limit", limit.map(|l| l.to_string())),
            ];
            for (key, value) in pairs {
                if let Some(value) = value {
                    query.append_pair(key, &value);
                }
            }
            api.print_get(&format!("/api/traffic?{}", query.finish()))
                .await
        }
        TrafficCommand::GetEntry { id } => api.print_get(&format!("/api/traffic/{id}")).await,
        TrafficCommand::Stream {
            resource_id,
            status,
            search,
            country,
        } => {
            let query = query_string(&[
                ("resource_id", resource_id),
                ("status", status.map(|s| s.to_string())),
                ("search", search),
                ("country", country),
            ]);
            api.stream_events(&format!("/api/traffic/live?{query}"))
                .await
        }
        TrafficCommand::ReplayRequest {
            entry: Some(id), ..
        } => api.traffic_replay(id).await,
        TrafficCommand::ReplayRequest {
            payload: Some(payload),
            ..
        } => {
            let body = api_client::load_payload(&payload)?;
            api.print_post("/api/traffic/replay", &body).await
        }
        TrafficCommand::ReplayRequest { .. } => bail!("give a payload or --entry <id>"),
    }
}

async fn run_traffic_connections(
    api: &api_client::ApiClient,
    cmd: ConnectionsCommand,
) -> anyhow::Result<()> {
    match cmd {
        ConnectionsCommand::List { proxy } => api.list_active_connections(proxy.as_deref()).await,
        ConnectionsCommand::Terminate { id } => api.terminate_active_connection(&id).await,
    }
}

async fn run_api_platform(api: &api_client::ApiClient, cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::App(c) => run_app(api, c).await,
        Command::Db(c) => run_db(api, c).await,
        Command::Backup(c) => run_backup(api, c).await,
        Command::Dr(c) => run_dr(api, c).await,
        Command::Cron(c) => run_cron(api, c).await,
        Command::Target(c) => run_target(api, c).await,
        Command::Registry(c) => run_registry(api, c).await,
        other => run_api_auth(api, other).await,
    }
}

async fn run_api_auth(api: &api_client::ApiClient, cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Account(c) => run_account(api, c).await,
        Command::Token(c) => run_token(api, c).await,
        Command::Git(c) => run_git(api, c).await,
        Command::Webhook(c) => run_webhook(api, c).await,
        other => run_api_system(api, other).await,
    }
}

async fn run_api_system(api: &api_client::ApiClient, cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Project(c) => run_project(api, c).await,
        Command::EnvGroup(c) => run_env_group(api, c).await,
        Command::Store(c) => run_store(api, c).await,
        Command::Security(c) => run_security(api, c).await,
        Command::Config(c) => run_config(api, c).await,
        Command::Platform(c) => run_platform(api, c).await,
        Command::Apply { file } => run_apply(api, &file).await,
        other => run_api_status(api, other).await,
    }
}

/// The read commands for CDN ranges, discovery, logs, the dashboard and the audit log.
async fn run_api_status(api: &api_client::ApiClient, cmd: Command) -> anyhow::Result<()> {
    match cmd {
        Command::Cdn(CdnCommand::GetStatus) => api.print_get("/api/cdn").await,
        Command::Cdn(CdnCommand::RefreshRanges) => {
            api.print_post("/api/cdn/refresh", &serde_json::json!({}))
                .await
        }
        Command::Discovery(DiscoveryCommand::ListStatus) => api.print_get("/api/discovery").await,
        Command::GetLogs {
            id,
            since,
            until,
            limit,
        } => {
            let query = query_string(&[
                ("since", since.map(|v| v.to_string())),
                ("until", until.map(|v| v.to_string())),
                ("limit", limit.map(|v| v.to_string())),
            ]);
            api.print_get(&format!("/api/logs/{id}?{query}")).await
        }
        Command::GetDashboard => api.print_get("/api/dashboard").await,
        Command::Grpc(cmd) => {
            let (path, payload) = match cmd {
                GrpcCommand::CheckHealth { payload } => ("/api/grpc/health", payload),
                GrpcCommand::Invoke { payload } => ("/api/grpc/invoke", payload),
                GrpcCommand::Reflect { payload } => ("/api/grpc/reflect", payload),
            };
            api.print_post(path, &api_client::load_payload(&payload)?)
                .await
        }
        Command::Audit(AuditCommand::ListLog {
            since,
            until,
            username,
            resource_id,
            action,
            search,
            limit,
        }) => {
            let query = query_string(&[
                ("since", since.map(|v| v.to_string())),
                ("until", until.map(|v| v.to_string())),
                ("username", username),
                ("resource_id", resource_id),
                ("action", action),
                ("search", search),
                ("limit", limit.map(|v| v.to_string())),
            ]);
            api.print_get(&format!("/api/audit?{query}")).await
        }
        other => anyhow::bail!("{other:?} has no handler"),
    }
}

/// The commands for the files inside the volumes of an app.
async fn run_app_files(api: &api_client::ApiClient, cmd: AppFilesCommand) -> anyhow::Result<()> {
    let at = |id: &str, suffix: &str, path: &str| {
        let query = query_string(&[("path", Some(path.to_string()))]);
        format!("/api/apps/{id}/files{suffix}?{query}")
    };
    match cmd {
        AppFilesCommand::List { id, path } => api.print_get(&at(&id, "", &path)).await,
        AppFilesCommand::Download { id, path, output } => {
            let name = path.rsplit('/').next().filter(|n| !n.is_empty());
            let target = output
                .or_else(|| name.map(str::to_string))
                .context("--path names no file; give --output")?;
            api.download_to(&at(&id, "/download", &path), &target).await
        }
        AppFilesCommand::Upload { id, path, file } => {
            api.send_file(reqwest::Method::PUT, &at(&id, "", &path), &file)
                .await
        }
        AppFilesCommand::Delete { id, path } => api.print_delete(&at(&id, "", &path)).await,
    }
}

/// The commands for the volume backups and archives of an app.
async fn run_app_volumes(
    api: &api_client::ApiClient,
    cmd: AppVolumesCommand,
) -> anyhow::Result<()> {
    let base = |id: &str, volume: &str| format!("/api/apps/{id}/volumes/{volume}");
    match cmd {
        AppVolumesCommand::ListBackups { id, volume } => {
            api.print_get(&format!("{}/backups", base(&id, &volume)))
                .await
        }
        AppVolumesCommand::CreateBackup { id, volume } => {
            let path = format!("{}/backups", base(&id, &volume));
            api.print_post(&path, &serde_json::json!({})).await
        }
        AppVolumesCommand::RestoreBackup {
            id,
            volume,
            backup_id,
        } => {
            let path = format!("{}/backups/{backup_id}/restore", base(&id, &volume));
            api.print_post(&path, &serde_json::json!({})).await
        }
        AppVolumesCommand::DeleteBackup {
            id,
            volume,
            backup_id,
        } => {
            let path = format!("{}/backups/{backup_id}", base(&id, &volume));
            api.print_delete(&path).await
        }
        other => run_app_volume_files(api, other).await,
    }
}

/// The volume commands that move archives between the server and local files.
async fn run_app_volume_files(
    api: &api_client::ApiClient,
    cmd: AppVolumesCommand,
) -> anyhow::Result<()> {
    let base = |id: &str, volume: &str| format!("/api/apps/{id}/volumes/{volume}");
    match cmd {
        AppVolumesCommand::DownloadBackup {
            id,
            volume,
            backup_id,
            output,
        } => {
            let target = output.unwrap_or_else(|| format!("{volume}-{backup_id}.tar.gz"));
            let path = format!("{}/backups/{backup_id}/download", base(&id, &volume));
            api.download_to(&path, &target).await
        }
        AppVolumesCommand::ExportArchive { id, volume, output } => {
            let target = output.unwrap_or_else(|| format!("{volume}-export.tar.gz"));
            api.download_to(&format!("{}/archive", base(&id, &volume)), &target)
                .await
        }
        AppVolumesCommand::ImportArchive { id, volume, file } => {
            let path = format!("{}/archive", base(&id, &volume));
            api.send_file(reqwest::Method::POST, &path, &file).await
        }
        other => anyhow::bail!("{other:?} is not a volume archive command"),
    }
}

/// A URL query string from the pairs that hold a value.
fn query_string(pairs: &[(&str, Option<String>)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        if let Some(value) = value {
            query.append_pair(key, value);
        }
    }
    query.finish()
}

async fn run_platform_node_alerts(
    api: &api_client::ApiClient,
    cmd: PlatformCommand,
) -> anyhow::Result<()> {
    match cmd {
        PlatformCommand::GetNodeAlerts => api.get_node_alerts().await,
        PlatformCommand::UpdateNodeAlerts {
            enabled,
            min_disk_percent,
            bandwidth_spike,
            max_fd_percent,
            max_time_wait,
        } => {
            api.set_node_alerts(
                enabled,
                min_disk_percent,
                bandwidth_spike,
                max_fd_percent,
                max_time_wait,
            )
            .await
        }
        _ => unreachable!(),
    }
}

async fn run_platform(api: &api_client::ApiClient, cmd: PlatformCommand) -> anyhow::Result<()> {
    match cmd {
        PlatformCommand::RotateKey => api.rotate_platform_key().await,
        PlatformCommand::ListMcpSessions => api.print_get("/api/mcp/sessions").await,
        PlatformCommand::RevokeMcpSession { id } => {
            api.print_delete(&format!("/api/mcp/sessions/{id}")).await
        }
        PlatformCommand::GetGrafanaDashboard { output } => {
            let target = output.unwrap_or_else(|| "r3v3rs3-grafana.json".to_string());
            api.download_to("/api/metrics/grafana", &target).await
        }
        PlatformCommand::GetAppInfo => api.platform_status().await,
        PlatformCommand::GetWorkers => api.print_get("/api/workers").await,
        PlatformCommand::GetMetrics => api.platform_metrics().await,
        PlatformCommand::RunPrune => api.platform_prune().await,
        PlatformCommand::GetPrunePolicy => api.get_prune_policy().await,
        PlatformCommand::UpdatePrunePolicy {
            enable,
            interval,
            disk_pressure,
            prune_images,
            prune_volumes,
            prune_build_cache,
            prune_containers,
            prune_logs,
            log_threshold_mb,
            log_max_size,
            log_max_file,
            keep_cache_mb,
            kept_builds,
            dangling_layers_only,
        } => {
            let args = api_client::SetPrunePolicyArgs {
                enabled: enable,
                interval,
                disk_pressure,
                prune_images,
                prune_volumes,
                prune_build_cache,
                prune_containers,
                prune_logs,
                log_threshold_mb,
                log_max_size,
                log_max_file,
                keep_cache_mb,
                kept_builds,
                dangling_layers_only,
            };
            api.set_prune_policy(&args).await
        }
        PlatformCommand::VacuumLogs { threshold_mb } => {
            api.vacuum_platform_logs(threshold_mb).await
        }
        alerts @ (PlatformCommand::GetNodeAlerts | PlatformCommand::UpdateNodeAlerts { .. }) => {
            run_platform_node_alerts(api, alerts).await
        }
        PlatformCommand::UpgradeServer => api.upgrade_server().await,
        PlatformCommand::GetUpgradeStatus => api.get_server_upgrade_status().await,
    }
}

async fn run_port(api: &api_client::ApiClient, cmd: PortCommand) -> anyhow::Result<()> {
    match cmd {
        PortCommand::List => api.list_ports().await,
        PortCommand::Get { id } => api.get_port(&id).await,
        PortCommand::Create { payload } => api.add_port(&payload).await,
        PortCommand::Update { id, payload } => api.update_port(&id, &payload).await,
        PortCommand::Delete { id } => api.delete_port(&id).await,
        PortCommand::Reset { id } => api.reset_port(&id).await,
        PortCommand::UpdateEarlyData { id, enable } => {
            api.update_port_early_data(&id, enable).await
        }
        PortCommand::UpdateTransparent { id, enable } => {
            api.update_port_transparent(&id, enable).await
        }
        PortCommand::GetStatus { id } => api.print_get(&format!("/api/ports/{id}/status")).await,
        PortCommand::ListNetworkInterfaces => api.print_get("/api/ports/interfaces").await,
    }
}

async fn run_proxy(api: &api_client::ApiClient, cmd: ProxyCommand) -> anyhow::Result<()> {
    match cmd {
        ProxyCommand::List => api.list_proxies().await,
        ProxyCommand::Get { id } => api.get_proxy(&id).await,
        ProxyCommand::Create { payload } => api.add_proxy(&payload).await,
        ProxyCommand::Update { id, payload } => api.update_proxy(&id, &payload).await,
        ProxyCommand::GetStatus { id } => api.proxy_status(&id).await,
        ProxyCommand::Delete { id } => api.delete_proxy(&id).await,
        ProxyCommand::PurgeCache { id, path } => api.purge_cache(&id, path.as_deref()).await,
        ProxyCommand::CheckGrpcHealth {
            id,
            service,
            target_url,
        } => {
            api.check_proxy_grpc_health(&id, service.as_deref(), target_url.as_deref())
                .await
        }
        ProxyCommand::Dictionary(dict_cmd) => run_proxy_dictionary(api, dict_cmd).await,
        ProxyCommand::SecurityHeaders(sec_cmd) => run_proxy_security_headers(api, sec_cmd).await,
        ProxyCommand::GetStreamPriority { id } => api.get_stream_priority(&id).await,
        ProxyCommand::UpdateStreamPriority {
            id,
            enable,
            inject_header,
            adaptive_concurrency,
        } => {
            api.set_stream_priority(&id, enable, inject_header, adaptive_concurrency)
                .await
        }
        ProxyCommand::InvokeGrpc { id, payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_post(&format!("/api/proxies/{id}/grpc/invoke"), &body)
                .await
        }
        ProxyCommand::ReflectGrpc { id, payload } => {
            let body = match payload {
                Some(payload) => api_client::load_payload(&payload)?,
                None => serde_json::json!({}),
            };
            api.print_post(&format!("/api/proxies/{id}/grpc/reflect"), &body)
                .await
        }
        ProxyCommand::Preview { payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_post("/api/proxies/dry-run", &body).await
        }
    }
}

async fn run_proxy_security_headers(
    api: &api_client::ApiClient,
    cmd: ProxySecurityHeadersCommand,
) -> anyhow::Result<()> {
    match cmd {
        ProxySecurityHeadersCommand::Get { id } => api.audit_proxy_security_headers(&id).await,
        ProxySecurityHeadersCommand::ApplyProfile { id, profile } => {
            api.apply_proxy_security_profile(&id, &profile).await
        }
        ProxySecurityHeadersCommand::ListProfiles => api.list_security_profiles().await,
    }
}

async fn run_proxy_dictionary(
    api: &api_client::ApiClient,
    dict_cmd: ProxyDictionaryCommand,
) -> anyhow::Result<()> {
    match dict_cmd {
        ProxyDictionaryCommand::List { proxy_id } => api.list_proxy_dictionaries(&proxy_id).await,
        ProxyDictionaryCommand::Get { proxy_id, dict_id } => {
            api.get_proxy_dictionary(&proxy_id, &dict_id).await
        }
        ProxyDictionaryCommand::Create {
            proxy_id,
            name,
            match_pattern,
            path,
            data,
        } => {
            api.create_proxy_dictionary(&proxy_id, &name, &match_pattern, &path, &data)
                .await
        }
        ProxyDictionaryCommand::Delete { proxy_id, dict_id } => {
            api.delete_proxy_dictionary(&proxy_id, &dict_id).await
        }
    }
}

async fn run_cert(api: &api_client::ApiClient, cmd: CertCommand) -> anyhow::Result<()> {
    match cmd {
        CertCommand::List => api.list_certs().await,
        CertCommand::Get { id } => api.get_cert(&id).await,
        CertCommand::Upload { cert, key, kind } => {
            api.upload_cert(&cert, &key, kind.as_deref()).await
        }
        CertCommand::Delete { id } => api.delete_cert(&id).await,
        CertCommand::CheckCoverage => api.cert_coverage().await,
        CertCommand::Ct(ct_cmd) => run_ct(api, ct_cmd).await,
        other => run_cert_more(api, other).await,
    }
}

/// The certificate commands that sign, save, delete in bulk or check DNS.
async fn run_cert_more(api: &api_client::ApiClient, cmd: CertCommand) -> anyhow::Result<()> {
    match cmd {
        CertCommand::CreateSelfSigned { san, ca, kind } => {
            let body = serde_json::json!({ "san": san, "ca_cert": ca,
                "kind": kind.unwrap_or_else(|| "server".to_string()) });
            api.print_post("/api/certs/self_sign", &body).await
        }
        CertCommand::Download { id, output } => {
            let target = output.unwrap_or_else(|| format!("{id}.tar.gz"));
            api.download_to(&format!("/api/certs/{id}/download"), &target)
                .await
        }
        CertCommand::DeleteMany { ids } => {
            let body = serde_json::json!({ "ids": ids });
            api.print_post("/api/certs/delete", &body).await
        }
        CertCommand::VerifyCname {
            domain,
            expected_target,
        } => {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("domain", &domain);
            if let Some(target) = &expected_target {
                query.append_pair("expected_target", target);
            }
            api.print_get(&format!("/api/certs/verify_cname?{}", query.finish()))
                .await
        }
        other => anyhow::bail!("{other:?} is not a certificate command"),
    }
}

async fn run_ct(api: &api_client::ApiClient, cmd: CtCommand) -> anyhow::Result<()> {
    match cmd {
        CtCommand::GetStatus => api.get_ct_status().await,
        CtCommand::GetConfig => api.get_ct_config().await,
        CtCommand::UpdateConfig {
            enable,
            domains,
            auto_discover,
            allowed_issuers,
            alert_unknown,
            interval,
            api_url,
        } => {
            api.set_ct_config(api_client::SetCtConfigArgs {
                enable,
                domains: domains.as_deref(),
                auto_discover,
                allowed_issuers: allowed_issuers.as_deref(),
                alert_unknown,
                interval,
                api_url: api_url.as_deref(),
            })
            .await
        }
        CtCommand::CheckNow { domain } => api.check_ct_logs(domain.as_deref()).await,
        CtCommand::ListEntries {
            domain,
            rogue_only,
            limit,
        } => {
            api.list_ct_entries(domain.as_deref(), rogue_only, limit)
                .await
        }
        CtCommand::DismissAlert { id, status } => {
            api.dismiss_ct_alert(&id, status.as_deref()).await
        }
    }
}

async fn run_acme(api: &api_client::ApiClient, cmd: AcmeCommand) -> anyhow::Result<()> {
    match cmd {
        AcmeCommand::List => api.list_acme().await,
        AcmeCommand::Get { id } => api.get_acme(&id).await,
        AcmeCommand::Create { payload } => api.add_acme(&payload).await,
        AcmeCommand::Update { id, payload } => api.update_acme(&id, &payload).await,
        AcmeCommand::Delete { id } => api.delete_acme(&id).await,
        AcmeCommand::Request { id } => api.order_acme(&id).await,
        AcmeCommand::GetCnameInstructions { id } => api.get_acme_cname_instructions(&id).await,
    }
}

async fn run_acl(api: &api_client::ApiClient, cmd: AclCommand) -> anyhow::Result<()> {
    match cmd {
        AclCommand::List => api.list_acls().await,
        AclCommand::Get { id } => api.get_acl(&id).await,
        AclCommand::Create { payload } => api.add_acl(&payload).await,
        AclCommand::Update { id, payload } => api.update_acl(&id, &payload).await,
        AclCommand::Delete { id } => api.delete_acl(&id).await,
    }
}

async fn run_error_page_theme(
    api: &api_client::ApiClient,
    cmd: ErrorPageThemeCommand,
) -> anyhow::Result<()> {
    match cmd {
        ErrorPageThemeCommand::List => api.list_error_page_themes().await,
        ErrorPageThemeCommand::Get { id } => api.get_error_page_theme(&id).await,
        ErrorPageThemeCommand::Create { payload } => api.add_error_page_theme(&payload).await,
        ErrorPageThemeCommand::Update { id, payload } => {
            api.update_error_page_theme(&id, &payload).await
        }
        ErrorPageThemeCommand::Delete { id } => api.delete_error_page_theme(&id).await,
        ErrorPageThemeCommand::Reset => api.reset_error_page_themes().await,
    }
}

async fn run_dns(api: &api_client::ApiClient, cmd: DnsCommand) -> anyhow::Result<()> {
    match cmd {
        DnsCommand::List => api.list_dns().await,
        DnsCommand::Get { id } => api.get_dns(&id).await,
        DnsCommand::Create { payload } => api.add_dns(&payload).await,
        DnsCommand::Update { id, payload } => api.update_dns(&id, &payload).await,
        DnsCommand::Delete { id } => api.delete_dns(&id).await,
    }
}

async fn run_app(api: &api_client::ApiClient, cmd: AppCommand) -> anyhow::Result<()> {
    match cmd {
        AppCommand::List => api.list_apps().await,
        AppCommand::Files(cmd) => run_app_files(api, cmd).await,
        AppCommand::Volumes(cmd) => run_app_volumes(api, cmd).await,
        AppCommand::OpenTerminal { id, shell } => terminal::run(api, &id, shell.as_deref()).await,
        AppCommand::StreamLogs { id, tail, service } => {
            let query =
                query_string(&[("tail", tail.map(|t| t.to_string())), ("service", service)]);
            api.stream_websocket(&format!("/api/apps/{id}/logs/live?{query}"))
                .await
        }
        AppCommand::Get { id } => api.get_app(&id).await,
        AppCommand::GetDashboard { id } => api.app_dashboard(&id).await,
        AppCommand::Create { payload } => api.add_app(&payload).await,
        AppCommand::Update { id, payload } => api.update_app(&id, &payload).await,
        AppCommand::Deploy { id } => api.deploy_app(&id).await,
        AppCommand::CancelDeployment { id } => api.cancel_deployment(&id).await,
        AppCommand::RollbackDeployment { id } => api.rollback_app(&id).await,
        AppCommand::Start { id } => api.start_app(&id).await,
        AppCommand::Stop { id } => api.stop_app(&id).await,
        AppCommand::Restart { id } => api.restart_app(&id).await,
        AppCommand::Delete { id } => api.delete_app(&id).await,
        AppCommand::GetLogs { id, tail } => api.app_logs(&id, tail).await,
        AppCommand::GetEnv { id } => api.get_app_env(&id).await,
        AppCommand::UpdateEnv { id, pairs } => api.set_app_env(&id, &pairs).await,
        AppCommand::GenerateEnvSecrets {
            id,
            save,
            overwrite,
        } => api.generate_app_env(&id, save, overwrite).await,
        AppCommand::ResolveComposeEnvTemplate {
            template,
            file,
            overwrite,
        } => {
            api.resolve_env_template(template.as_deref(), file.as_deref(), overwrite)
                .await
        }
        AppCommand::GetLogSize { id } => api.app_log_size(&id).await,
        AppCommand::VacuumLogs { id } => api.vacuum_app_logs(&id).await,
        AppCommand::GetResourceDiagnostics { id } => api.app_diagnostics(&id).await,
        AppCommand::GetHooks { id } => api.print_get(&format!("/api/apps/{id}/hooks")).await,
        AppCommand::UpdateHooks {
            id,
            pre_deploy,
            post_deploy,
        } => api.update_app_hooks(&id, pre_deploy, post_deploy).await,
        other => run_app_more(api, other).await,
    }
}

/// The app commands that read deployments and state or manage the Git and webhook secrets.
async fn run_app_more(api: &api_client::ApiClient, cmd: AppCommand) -> anyhow::Result<()> {
    let empty = serde_json::json!({});
    match cmd {
        AppCommand::CheckUpdate { id } => {
            api.print_post(&format!("/api/apps/{id}/check_update"), &empty)
                .await
        }
        AppCommand::ListDeployments { id } => {
            api.print_get(&format!("/api/apps/{id}/deployments")).await
        }
        AppCommand::GetDeployment { id } => api.print_get(&format!("/api/deployments/{id}")).await,
        AppCommand::ApproveDeployment { id } => {
            api.print_post(&format!("/api/deployments/{id}/approve"), &empty)
                .await
        }
        AppCommand::RejectDeployment { id } => {
            api.print_post(&format!("/api/deployments/{id}/reject"), &empty)
                .await
        }
        AppCommand::GetMetrics { id, hours } => {
            let query = hours.map(|h| format!("?hours={h}")).unwrap_or_default();
            api.print_get(&format!("/api/apps/{id}/metrics{query}"))
                .await
        }
        AppCommand::GetServices { id } => api.print_get(&format!("/api/apps/{id}/services")).await,
        AppCommand::GetTopology { id } => api.print_get(&format!("/api/apps/{id}/topology")).await,
        other => run_app_secrets(api, other).await,
    }
}

/// The app commands that change the catalog entry, the Git token or the push webhook.
async fn run_app_secrets(api: &api_client::ApiClient, cmd: AppCommand) -> anyhow::Result<()> {
    let empty = serde_json::json!({});
    match cmd {
        AppCommand::UpgradeCatalog { id } => {
            api.print_post(&format!("/api/apps/{id}/upgrade-catalog"), &empty)
                .await
        }
        AppCommand::UpdateGitToken { id } => api.set_app_git_token(&id).await,
        AppCommand::DeleteGitToken { id } => {
            api.print_delete(&format!("/api/apps/{id}/git_token")).await
        }
        AppCommand::CreateWebhookSecret { id } => {
            api.print_post(&format!("/api/apps/{id}/webhook_secret"), &empty)
                .await
        }
        AppCommand::DeleteWebhookSecret { id } => {
            api.print_delete(&format!("/api/apps/{id}/webhook_secret"))
                .await
        }
        AppCommand::InstallHook { id } => {
            api.print_post(&format!("/api/apps/{id}/hook"), &empty)
                .await
        }
        other => anyhow::bail!("{other:?} is not an app command"),
    }
}

async fn run_db(api: &api_client::ApiClient, cmd: DbCommand) -> anyhow::Result<()> {
    match cmd {
        DbCommand::List => api.list_dbs().await,
        DbCommand::GetApp { id } => api.get_db(&id).await,
        DbCommand::Create {
            name,
            engine,
            version,
        } => api.create_db(&name, &engine, version.as_deref()).await,
        DbCommand::Delete { id } => api.delete_db(&id).await,
        DbCommand::Clone { id, name } => api.clone_db(&id, &name).await,
        DbCommand::CreateReplica { id, name } => api.replica_db(&id, &name).await,
        DbCommand::GetAppLogs { id, tail } => api.db_logs(&id, tail).await,
        DbCommand::ListReplicas { id } => {
            api.print_get(&format!("/api/databases/{id}/replicas"))
                .await
        }
        DbCommand::RefreshEngines => {
            api.print_post("/api/databases/engines/refresh", &serde_json::json!({}))
                .await
        }
        DbCommand::ListEngines => api.print_get("/api/databases/engines").await,
        accounts => run_db_accounts(api, accounts).await,
    }
}

/// The commands of the accounts and the tenants of a database.
async fn run_db_accounts(api: &api_client::ApiClient, cmd: DbCommand) -> anyhow::Result<()> {
    match cmd {
        DbCommand::GetCredentials { id } => api.db_credentials(&id).await,
        DbCommand::ListTenants { id } => api.db_tenants(&id).await,
        DbCommand::ResetPassword { id, tenant } => {
            api.reset_db_password(&id, tenant.as_deref()).await
        }
        DbCommand::DeleteTenant { id, tenant } => api.delete_db_tenant(&id, &tenant).await,
        other => anyhow::bail!("{other:?} is not an account command"),
    }
}

async fn run_backup_pitr_wal(
    api: &api_client::ApiClient,
    cmd: BackupCommand,
) -> anyhow::Result<()> {
    match cmd {
        BackupCommand::GetPitrRange { database_id } => {
            api.get_database_pitr_range(&database_id).await
        }
        BackupCommand::RestorePitr {
            database_id,
            target_time,
            new_name,
            host_port,
        } => {
            api.restore_database_pitr(&database_id, target_time, new_name.as_deref(), host_port)
                .await
        }
        BackupCommand::ArchiveWal { database_id } => api.archive_database_wal(&database_id).await,
        BackupCommand::ListWalSegments { database_id } => {
            api.list_database_wal_segments(&database_id).await
        }
        _ => unreachable!(),
    }
}

async fn run_backup(api: &api_client::ApiClient, cmd: BackupCommand) -> anyhow::Result<()> {
    match cmd {
        BackupCommand::List { database_id } => api.list_backups(&database_id).await,
        BackupCommand::Create { database_id } => api.create_backup(&database_id).await,
        BackupCommand::Restore {
            database_id,
            backup_id,
        } => api.restore_backup(&database_id, &backup_id).await,
        BackupCommand::Delete {
            database_id,
            backup_id,
        } => api.delete_backup(&database_id, &backup_id).await,
        BackupCommand::Test {
            database_id,
            backup_id,
        } => api.test_database_backup(&database_id, &backup_id).await,
        BackupCommand::GetConfig => api.backup_config().await,
        BackupCommand::UpdateConfig { payload } => {
            api.print_put("/api/backup-config", &api_client::load_payload(&payload)?)
                .await
        }
        pitr_wal @ (BackupCommand::GetPitrRange { .. }
        | BackupCommand::RestorePitr { .. }
        | BackupCommand::ArchiveWal { .. }
        | BackupCommand::ListWalSegments { .. }) => run_backup_pitr_wal(api, pitr_wal).await,
        all @ (BackupCommand::ListAll
        | BackupCommand::GetOverview
        | BackupCommand::RunNow { .. }
        | BackupCommand::ListS3 { .. }
        | BackupCommand::RestoreS3 { .. }) => run_backup_all(api, all).await,
        BackupCommand::Download {
            database_id,
            backup_id,
            output,
        } => {
            let path = format!("/api/databases/{database_id}/backups/{backup_id}/download");
            api.download_to(&path, &output.unwrap_or(backup_id)).await
        }
        BackupCommand::DownloadS3 { key, output } => {
            let name = key.rsplit('/').next().filter(|n| !n.is_empty());
            let target = output
                .or_else(|| name.map(str::to_string))
                .context("--key names no file; give --output")?;
            let query = query_string(&[("key", Some(key))]);
            api.download_to(&format!("/api/databases/s3/download?{query}"), &target)
                .await
        }
    }
}

/// The commands that cover the backups of every database and the S3 snapshots.
async fn run_backup_all(api: &api_client::ApiClient, cmd: BackupCommand) -> anyhow::Result<()> {
    match cmd {
        BackupCommand::ListAll => api.print_get("/api/backups").await,
        BackupCommand::GetOverview => api.print_get("/api/backups/overview").await,
        BackupCommand::RunNow { database_id } => api.run_backup_now(&database_id).await,
        BackupCommand::ListS3 { database } => api.list_s3_backups(database.as_deref()).await,
        BackupCommand::RestoreS3 {
            key,
            target_db,
            new_name,
            engine,
        } => {
            let request = serde_json::json!({
                "key": key,
                "target_db_id": target_db,
                "new_database_name": new_name,
                "engine": engine,
            });
            api.print_post("/api/databases/s3/restore", &request).await
        }
        other => anyhow::bail!("{other:?} is not a backup overview command"),
    }
}

async fn run_dr(api: &api_client::ApiClient, cmd: DrCommand) -> anyhow::Result<()> {
    match cmd {
        DrCommand::List => api.list_dr_backups().await,
        DrCommand::Create {
            passphrase,
            no_s3,
            include_backups,
        } => {
            api.create_dr_backup(Some(&passphrase), !no_s3, include_backups)
                .await
        }
        DrCommand::Restore {
            backup_id,
            passphrase,
        } => api.restore_dr_backup(&backup_id, Some(&passphrase)).await,
        DrCommand::Delete { backup_id } => api.delete_dr_backup(&backup_id).await,
        DrCommand::Download { backup_id, output } => {
            api.download_dr_backup(&backup_id, output.as_deref()).await
        }
        DrCommand::RestoreUpload { file, passphrase } => {
            api.restore_dr_file(&file, Some(&passphrase)).await
        }
        DrCommand::ListS3 => api.list_s3_dr_backups().await,
        DrCommand::DownloadS3 { backup_id, output } => {
            api.download_s3_dr_backup(&backup_id, output.as_deref())
                .await
        }
        DrCommand::RestoreS3 {
            backup_id,
            passphrase,
        } => api.restore_s3_dr_backup(&backup_id, &passphrase).await,
        DrCommand::DeleteS3 { backup_id } => api.delete_s3_dr_backup(&backup_id).await,
    }
}

async fn run_target(api: &api_client::ApiClient, cmd: TargetCommand) -> anyhow::Result<()> {
    match cmd {
        TargetCommand::List => api.list_targets().await,
        TargetCommand::Get { id } => api.get_target(&id).await,
        TargetCommand::Create { name, region } => api.add_target(&name, region.as_deref()).await,
        TargetCommand::Delete { id } => api.delete_target(&id).await,
        TargetCommand::Drain { id } => api.drain_target(&id).await,
        TargetCommand::Undrain { id } => api.undrain_target(&id).await,
        TargetCommand::UpdateRegion { id, region } => {
            api.set_target_region(&id, region.as_deref()).await
        }
        TargetCommand::CreateToken { id } => api.new_target_token(&id).await,
        TargetCommand::Upgrade { id } => api.upgrade_target(&id).await,
        TargetCommand::UpgradeAll => api.upgrade_all_targets().await,
    }
}

async fn run_project(api: &api_client::ApiClient, cmd: ProjectCommand) -> anyhow::Result<()> {
    match cmd {
        ProjectCommand::List => api.list_projects().await,
        ProjectCommand::Get { id } => api.get_project(&id).await,
        ProjectCommand::Create { name, description } => {
            api.create_project(&name, description.as_deref()).await
        }
        ProjectCommand::Delete { id } => api.delete_project(&id).await,
        ProjectCommand::SyncEnvironmentEnv { project, from, to } => {
            api.sync_project_env(&project, &from, &to).await
        }
        ProjectCommand::Update {
            id,
            name,
            description,
        } => {
            let spec = serde_json::json!({ "name": name, "description": description });
            api.print_put(&format!("/api/projects/{id}"), &spec).await
        }
        environment => run_project_env(api, environment).await,
    }
}

/// The commands of the environments of a project.
async fn run_project_env(api: &api_client::ApiClient, cmd: ProjectCommand) -> anyhow::Result<()> {
    let env_path = |project: &str, env: &str| format!("/api/projects/{project}/environments/{env}");
    match cmd {
        ProjectCommand::CreateEnvironment {
            project,
            name,
            description,
        } => {
            let spec = serde_json::json!({ "name": name, "description": description });
            api.print_post(&format!("/api/projects/{project}/environments"), &spec)
                .await
        }
        ProjectCommand::GetEnvironment { project, env } => {
            api.print_get(&env_path(&project, &env)).await
        }
        ProjectCommand::UpdateEnvironment {
            project,
            env,
            name,
            description,
        } => {
            let spec = serde_json::json!({ "name": name, "description": description });
            api.print_put(&env_path(&project, &env), &spec).await
        }
        ProjectCommand::DeleteEnvironment { project, env } => {
            api.print_delete(&env_path(&project, &env)).await
        }
        other => run_project_vars(api, other).await,
    }
}

/// The commands of the variables of project environments.
async fn run_project_vars(api: &api_client::ApiClient, cmd: ProjectCommand) -> anyhow::Result<()> {
    match cmd {
        ProjectCommand::GetEnvironmentEnv { project, env } => {
            api.print_get(&format!("/api/projects/{project}/environments/{env}/env"))
                .await
        }
        ProjectCommand::UpdateEnvironmentEnv {
            project,
            env,
            payload,
        } => {
            let body = api_client::load_payload(&payload)?;
            api.print_put(
                &format!("/api/projects/{project}/environments/{env}/env"),
                &body,
            )
            .await
        }
        ProjectCommand::DiffEnvironments {
            project,
            source,
            target,
        } => {
            api.print_get(&format!(
                "/api/projects/{project}/environments/{source}/diff/{target}"
            ))
            .await
        }
        other => anyhow::bail!("{other:?} is not a project environment command"),
    }
}

async fn run_env_group(api: &api_client::ApiClient, cmd: EnvGroupCommand) -> anyhow::Result<()> {
    match cmd {
        EnvGroupCommand::List => api.list_env_groups().await,
        EnvGroupCommand::Get { id } => api.print_get(&format!("/api/env-groups/{id}")).await,
        EnvGroupCommand::Create { payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_post("/api/env-groups", &body).await
        }
        EnvGroupCommand::Update { id, payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_put(&format!("/api/env-groups/{id}"), &body).await
        }
        EnvGroupCommand::Delete { id } => api.print_delete(&format!("/api/env-groups/{id}")).await,
    }
}

async fn run_store(api: &api_client::ApiClient, cmd: StoreCommand) -> anyhow::Result<()> {
    match cmd {
        StoreCommand::Get => api.list_store().await,
        StoreCommand::Refresh => api.refresh_store().await,
        StoreCommand::InstallApp {
            app_id,
            name,
            domain,
        } => api.install_store(&app_id, &name, domain.as_deref()).await,
    }
}

async fn run_security(api: &api_client::ApiClient, cmd: SecurityCommand) -> anyhow::Result<()> {
    match cmd {
        SecurityCommand::ListBannedIps => api.list_banned_ips().await,
        SecurityCommand::UnbanIp { ip } => api.unban_ip(&ip).await,
        SecurityCommand::ListQuarantinedIps => api.list_quarantined_ips().await,
        SecurityCommand::QuarantineIp {
            ip,
            reason,
            duration_seconds,
        } => {
            api.quarantine_ip(&ip, reason.as_deref(), duration_seconds)
                .await
        }
        SecurityCommand::UnquarantineIp { ip } => api.unquarantine_ip(&ip).await,
        SecurityCommand::GetQuarantineConfig => api.get_quarantine_config().await,
        SecurityCommand::UpdateQuarantineConfig {
            enabled,
            max_violations,
            window_seconds,
            ban_duration_seconds,
            block_status_codes,
            scanner_patterns,
            allowed_ips,
        } => {
            api.set_quarantine_config(api_client::SetQuarantineConfigArgs {
                enabled,
                max_violations,
                window_seconds,
                ban_duration_seconds,
                block_status_codes,
                scanner_patterns,
                allowed_ips,
            })
            .await
        }
        SecurityCommand::Geoip(cmd) => run_geoip(api, cmd).await,
        SecurityCommand::Firewall(FirewallCommand::GetStatus) => api.get_firewall_status().await,
        SecurityCommand::Firewall(FirewallCommand::Update {
            enabled,
            extra_ports,
        }) => api.set_firewall(enabled, extra_ports.as_deref()).await,
        other => run_security_checks(api, other).await,
    }
}

/// The security commands for anomalies and response header analysis.
async fn run_security_checks(
    api: &api_client::ApiClient,
    cmd: SecurityCommand,
) -> anyhow::Result<()> {
    let rules_path = "/api/system/anomalies/rules";
    match cmd {
        SecurityCommand::GetSystemAnomalies => api.print_get("/api/system/anomalies").await,
        SecurityCommand::GetAnomalyRules => api.print_get(rules_path).await,
        SecurityCommand::UpdateAnomalyRules { payload } => {
            api.print_put(rules_path, &api_client::load_payload(&payload)?)
                .await
        }
        SecurityCommand::DismissAnomalies => {
            api.print_post("/api/system/anomalies/dismiss", &serde_json::json!({}))
                .await
        }
        SecurityCommand::AnalyzeHeaders { payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_post("/api/security/headers/analyze", &body).await
        }
        other => anyhow::bail!("{other:?} is not a security check command"),
    }
}

async fn run_geoip(api: &api_client::ApiClient, cmd: GeoipCommand) -> anyhow::Result<()> {
    match cmd {
        GeoipCommand::GetStatus => api.get_geoip_status().await,
        GeoipCommand::UpdateDatabase => api.update_geoip_database().await,
        GeoipCommand::UpdateConfig {
            account_id,
            license_key,
            database,
            auto_update,
            interval_days,
        } => {
            api.set_geoip_config(
                account_id,
                license_key,
                database,
                auto_update,
                interval_days,
            )
            .await
        }
    }
}

async fn run_webhook(api: &api_client::ApiClient, cmd: WebhookCommand) -> anyhow::Result<()> {
    match cmd {
        WebhookCommand::List => api.list_webhooks().await,
        WebhookCommand::Get { id } => api.get_webhook(&id).await,
        WebhookCommand::Create { payload } => api.add_webhook(&payload).await,
        WebhookCommand::Update { id, payload } => api.update_webhook(&id, &payload).await,
        WebhookCommand::Delete { id } => api.delete_webhook(&id).await,
        WebhookCommand::Test { id } => api.test_webhook(&id).await,
    }
}

async fn run_registry(api: &api_client::ApiClient, cmd: RegistryCommand) -> anyhow::Result<()> {
    match cmd {
        RegistryCommand::List => api.list_registries().await,
        RegistryCommand::Create {
            server,
            username,
            password,
            payload,
        } => api.add_registry(server, username, password, payload).await,
        RegistryCommand::Update {
            id,
            server,
            username,
            password,
            payload,
        } => {
            api.update_registry(&id, server, username, password, payload)
                .await
        }
        RegistryCommand::Delete { id } => api.delete_registry(&id).await,
    }
}

async fn run_git(api: &api_client::ApiClient, cmd: GitCommand) -> anyhow::Result<()> {
    match cmd {
        GitCommand::List => api.list_git_connections().await,
        GitCommand::Get { id } => api.get_git_connection(&id).await,
        GitCommand::Create {
            name,
            provider,
            url,
            client_id,
            client_secret,
            payload,
        } => {
            api.add_git_connection(name, provider, url, client_id, client_secret, payload)
                .await
        }
        GitCommand::Delete { id } => api.delete_git_connection(&id).await,
        GitCommand::ListRepositories { id, search, page } => {
            api.list_git_repos(&id, search.as_deref(), page).await
        }
        GitCommand::ListBranches { id, repo } => api.list_git_branches(&id, &repo).await,
        other => run_git_setup(api, other).await,
    }
}

/// The commands that change a Git connection or connect it to its provider.
async fn run_git_setup(api: &api_client::ApiClient, cmd: GitCommand) -> anyhow::Result<()> {
    let base = "/api/git/connections";
    match cmd {
        GitCommand::Update { id, payload } => {
            let body = api_client::load_payload(&payload)?;
            api.print_put(&format!("{base}/{id}"), &body).await
        }
        GitCommand::Authorize { id, redirect_uri } => {
            let body = serde_json::json!({ "redirect_uri": redirect_uri });
            api.print_post(&format!("{base}/{id}/authorize"), &body)
                .await
        }
        GitCommand::CreateGithubApp {
            name,
            redirect_uri,
            url,
            organization,
        } => {
            let body = serde_json::json!({ "name": name, "redirect_uri": redirect_uri,
                "url": url, "organization": organization });
            api.print_post("/api/git/github_apps", &body).await
        }
        GitCommand::InstallGithubApp { id } => {
            api.print_post(&format!("{base}/{id}/installation"), &serde_json::json!({}))
                .await
        }
        other => anyhow::bail!("{other:?} is not a Git setup command"),
    }
}

async fn run_account(api: &api_client::ApiClient, cmd: AccountCommand) -> anyhow::Result<()> {
    match cmd {
        AccountCommand::List => api.list_accounts().await,
        AccountCommand::Create {
            username,
            password,
            role,
            payload,
        } => api.create_account(username, password, &role, payload).await,
        AccountCommand::Update {
            username,
            password,
            role,
            current_password,
            totp_code,
            payload,
        } => {
            let confirmation = r3v3rs3_api::auth::Reauthentication {
                current_password,
                totp_code,
            };
            api.update_account(&username, password, role, confirmation, payload)
                .await
        }
        AccountCommand::Delete { username } => api.delete_account(&username).await,
    }
}

async fn run_token(api: &api_client::ApiClient, cmd: TokenCommand) -> anyhow::Result<()> {
    match cmd {
        TokenCommand::List => api.list_tokens().await,
        TokenCommand::Create {
            name,
            scope,
            payload,
        } => api.create_token(name, &scope, payload).await,
        TokenCommand::Delete { id } => api.delete_token(&id).await,
    }
}

async fn run_cron(api: &api_client::ApiClient, cmd: CronCommand) -> anyhow::Result<()> {
    match cmd {
        CronCommand::List { app_id } => api.list_cron(&app_id).await,
        CronCommand::Create {
            app_id,
            cron,
            command,
            name,
        } => {
            api.add_cron(&app_id, &cron, &command, name.as_deref())
                .await
        }
        CronCommand::Update {
            app_id,
            id,
            cron,
            command,
            name,
            payload,
        } => {
            api.update_cron(
                &app_id,
                &id,
                cron.as_deref(),
                command.as_deref(),
                name.as_deref(),
                payload.as_deref(),
            )
            .await
        }
        CronCommand::Delete { app_id, id } => api.delete_cron(&app_id, &id).await,
        CronCommand::Run { app_id, id } => api.run_cron(&app_id, &id).await,
    }
}

async fn run_config(api: &api_client::ApiClient, cmd: ConfigCommand) -> anyhow::Result<()> {
    match cmd {
        ConfigCommand::Get => api.get_config().await,
        ConfigCommand::Update { payload } => api.update_config(&payload).await,
        ConfigCommand::Backup { output } => api.export_config_backup(output.as_deref()).await,
        ConfigCommand::Restore { file } => api.restore_config_backup(&file).await,
        ConfigCommand::TestNotification => api.test_notification().await,
    }
}

async fn run_apply(api: &api_client::ApiClient, file: &str) -> anyhow::Result<()> {
    let content = if file == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .context("failed to read manifest from stdin")?;
        buf
    } else {
        std::fs::read_to_string(file)
            .with_context(|| format!("failed to read manifest file: {file}"))?
    };
    api.apply_manifest(&content).await
}

/// Runs the OAuth flow and stores the tokens.
async fn login(client: &reqwest::Client, server: &str) -> anyhow::Result<()> {
    let tokens = oauth::login(client, server, oauth::SCOPES).await?;
    println!(
        "Signed in to {server}. The tokens are in {}.",
        oauth::token_path(server)?.display()
    );
    println!(
        "The access token is valid until the Unix time {}.",
        tokens.expires_at
    );
    Ok(())
}

/// The GitHub repository that ships the releases of this client.
const RELEASES_API: &str = "https://api.github.com/repos/KilimcininKorOglu/r3v3rs3/releases/latest";

/// The release archive of this platform. The Linux archives hold the static musl build,
/// so they run on every distribution regardless of the installed libc.
fn asset_name() -> anyhow::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("r3-x86_64-unknown-linux-musl.tar.gz"),
        ("linux", "aarch64") => Ok("r3-aarch64-unknown-linux-musl.tar.gz"),
        ("macos", "x86_64") => Ok("r3-x86_64-apple-darwin.tar.gz"),
        ("macos", "aarch64") => Ok("r3-aarch64-apple-darwin.tar.gz"),
        ("windows", "x86_64") => Ok("r3-x86_64-pc-windows-msvc.zip"),
        (os, arch) => bail!("no release archive exists for {os}/{arch}"),
    }
}

/// The name of the executable inside the archive of this platform.
fn binary_name() -> &'static str {
    if std::env::consts::OS == "windows" {
        "r3.exe"
    } else {
        "r3"
    }
}

/// Compares two `major.minor.patch` version strings without a semver crate.
fn newer_than(latest: &str, current: &str) -> Option<bool> {
    let parse = |text: &str| -> Option<Vec<u64>> {
        text.split('.')
            .map(|part| part.parse().ok())
            .collect::<Option<Vec<_>>>()
    };
    let (latest, current) = (parse(latest)?, parse(current)?);
    Some(latest > current)
}

/// The `tag_name` of the newest release, without its `v` prefix.
async fn latest_version(client: &reqwest::Client) -> anyhow::Result<String> {
    let release: serde_json::Value = client
        .get(RELEASES_API)
        .header(reqwest::header::USER_AGENT, "r3")
        .send()
        .await
        .context("the release API did not answer")?
        .error_for_status()
        .context("the release API answered with an error")?
        .json()
        .await
        .context("the release API did not answer with JSON")?;
    let tag = release["tag_name"]
        .as_str()
        .context("the release API named no tag")?;
    Ok(tag.trim_start_matches('v').to_string())
}

/// Reads the sha256 digest of `asset` out of the SHA256SUMS file of the release.
fn digest_of(sums: &str, asset: &str) -> anyhow::Result<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(digest), Some(name)) = (parts.next(), parts.next()) {
            // The sum file lists the names as `./r3v3rs3-cli-...`.
            if name.trim_start_matches("./") == asset {
                return Ok(digest.to_string());
            }
        }
    }
    bail!("{asset} is not in the checksums of the release")
}

/// Installs the newest release of this client over the running binary.
async fn update(client: &reqwest::Client) -> anyhow::Result<()> {
    let asset = asset_name()?;
    let latest = latest_version(client).await?;
    let current = env!("CARGO_PKG_VERSION");
    match newer_than(&latest, current) {
        Some(false) => {
            println!("r3 {current} is the newest release.");
            return Ok(());
        }
        None => bail!("the release version {latest} is not three numbers"),
        Some(true) => {}
    }
    println!("Downloading r3 {latest}...");
    let base = format!("https://github.com/KilimcininKorOglu/r3v3rs3/releases/download/v{latest}");
    let sums = download(client, &format!("{base}/SHA256SUMS")).await?;
    let archive = download(client, &format!("{base}/{asset}")).await?;
    let sums = String::from_utf8(sums).context("the checksums are not UTF-8 text")?;
    let expected = digest_of(&sums, asset)?;
    let actual = hex::encode(sha2::Sha256::digest(&archive));
    if actual != expected {
        bail!("the sha256 digest of {asset} does not match the checksums of the release");
    }
    install(&archive)?;
    println!("r3 {latest} is installed. The next run uses it.");
    Ok(())
}

/// Downloads one release file as bytes.
async fn download(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<u8>> {
    client
        .get(url)
        .header(reqwest::header::USER_AGENT, "r3")
        .send()
        .await
        .with_context(|| format!("{url} did not answer"))?
        .error_for_status()
        .with_context(|| format!("{url} answered with an error"))?
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .with_context(|| format!("{url} could not be read"))
}

/// Extracts the binary from the archive and replaces the running file atomically.
fn install(archive: &[u8]) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("the path of the running binary is unknown")?;
    let dir = exe
        .parent()
        .context("the running binary has no directory")?
        .to_path_buf();
    let temporary = dir.join(format!(".r3.new.{}", std::process::id()));
    let bytes = unpack(archive)?;
    std::fs::write(&temporary, &bytes)
        .context("the binary could not be written next to the running one")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))
            .context("the new binary could not be made executable")?;
    }
    // A rename over the running binary is allowed on Unix, and the old file keeps serving
    // this process until it exits. Windows locks the running file, so the old binary
    // moves aside first and the next update removes it.
    if std::fs::rename(&temporary, &exe).is_err() {
        let aside = dir.join("r3.old");
        let _ = std::fs::remove_file(&aside);
        std::fs::rename(&exe, &aside).context("the old binary could not be moved aside")?;
        std::fs::rename(&temporary, &exe).context("the running binary could not be replaced")?;
    }
    Ok(())
}

fn unpack_zip(archive: &[u8], name: &str) -> anyhow::Result<Vec<u8>> {
    let reader = std::io::Cursor::new(archive);
    let mut zip = zip::ZipArchive::new(reader).context("the archive is not readable")?;
    let mut file = zip
        .by_name(name)
        .context("the archive holds no r3 binary")?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)
        .context("the archive could not be unpacked")?;
    Ok(bytes)
}

fn unpack_tar_gz(archive: &[u8], name: &str) -> anyhow::Result<Vec<u8>> {
    let reader = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(reader);
    for entry in tar.entries().context("the archive is not readable")? {
        let mut entry = entry.context("the archive is not readable")?;
        if entry
            .path()
            .map_err(|err| anyhow::anyhow!("{err}"))?
            .to_string_lossy()
            == name
        {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut bytes)
                .context("the archive could not be unpacked")?;
            return Ok(bytes);
        }
    }
    bail!("the archive holds no r3 binary")
}

/// Reads the executable out of the tar.gz or the zip archive of this platform.
fn unpack(archive: &[u8]) -> anyhow::Result<Vec<u8>> {
    let name = binary_name();
    if std::env::consts::OS == "windows" {
        unpack_zip(archive, name)
    } else {
        unpack_tar_gz(archive, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operations::{COMMAND_OPERATIONS, MCP_ONLY_OPERATIONS};
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    /// The operation id words that each command group stands for.
    const GROUP_NOUNS: &[(&str, &[&str])] = &[
        ("", &[]),
        ("account", &["account", "accounts"]),
        ("acl", &["access", "list", "lists"]),
        ("acme", &["acme"]),
        ("app", &["app", "apps"]),
        ("app files", &["app", "file", "files"]),
        ("app volumes", &["app", "volume", "volumes"]),
        ("audit", &["audit"]),
        ("backup", &["database", "databases", "backup", "backups"]),
        ("cdn", &["cdn"]),
        ("cert", &["cert", "certs"]),
        ("cert ct", &["cert", "certs", "ct"]),
        ("config", &["config"]),
        ("cron", &["app", "scheduled", "command", "commands"]),
        ("db", &["database", "databases"]),
        ("discovery", &["discovery"]),
        ("dns", &["dns", "credential", "credentials"]),
        ("dr", &["disaster", "recovery", "backup", "backups"]),
        ("env-group", &["env", "group", "groups"]),
        ("error-page-theme", &["error", "page", "theme", "themes"]),
        ("git", &["git", "connection", "connections"]),
        ("grpc", &["grpc"]),
        ("platform", &["platform"]),
        ("port", &["port", "ports"]),
        ("project", &["project", "projects"]),
        ("proxy", &["proxy", "proxies"]),
        (
            "proxy dictionary",
            &["proxy", "compression", "dictionary", "dictionaries"],
        ),
        (
            "proxy security-headers",
            &["proxy", "security", "header", "headers"],
        ),
        ("registry", &["registry", "registries"]),
        ("security", &["security"]),
        ("security firewall", &["firewall"]),
        ("security geoip", &["geoip"]),
        ("store", &["store"]),
        ("target", &["target", "targets"]),
        ("token", &["token", "tokens"]),
        ("traffic", &["traffic"]),
        (
            "traffic connections",
            &["traffic", "connection", "connections"],
        ),
        ("webhook", &["outbound", "webhook", "webhooks"]),
    ];

    /// Commands without an API operation of their own, with the reason.
    const COMMANDS_WITHOUT_OPERATION: &[(&str, &str)] = &[
        (
            "login",
            "signs in with OAuth and stores the token on this machine",
        ),
        (
            "apply",
            "applies a manifest with several create and update operations",
        ),
        ("update", "replaces the r3 binary with the latest release"),
    ];

    /// Collects the path of every command that has no subcommand of its own.
    fn leaf_paths(command: &clap::Command, prefix: &str, out: &mut BTreeSet<String>) {
        let subcommands: Vec<_> = command
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();
        if subcommands.is_empty() {
            out.insert(prefix.to_string());
        }
        for sub in subcommands {
            let path = format!("{prefix} {}", sub.get_name());
            leaf_paths(sub, path.trim(), out);
        }
    }

    /// The leaf name that the naming rule gives an operation id in a group: the verb, then the
    /// words that the group does not stand for, joined with `-`.
    fn rule_name(group: &str, operation: &str) -> Option<String> {
        let nouns = GROUP_NOUNS.iter().find(|(name, _)| *name == group)?.1;
        let mut words = operation.split('_');
        let verb = words.next()?;
        let rest = words.filter(|word| !nouns.contains(word));
        Some(
            std::iter::once(verb)
                .chain(rest)
                .collect::<Vec<_>>()
                .join("-"),
        )
    }

    /// Every command is either named after an API operation or listed with the reason it has
    /// none, and the table names no command that does not exist.
    #[test]
    fn every_command_has_an_operation_or_a_reason() {
        let mut leaves = BTreeSet::new();
        leaf_paths(&Args::command(), "", &mut leaves);
        let listed: BTreeSet<String> = COMMAND_OPERATIONS
            .iter()
            .map(|(path, _)| path.to_string())
            .chain(
                COMMANDS_WITHOUT_OPERATION
                    .iter()
                    .map(|(path, _)| path.to_string()),
            )
            .collect();
        let unlisted: Vec<_> = leaves.difference(&listed).collect();
        let unknown: Vec<_> = listed.difference(&leaves).collect();
        assert!(
            unlisted.is_empty(),
            "commands without a table row: {unlisted:?}"
        );
        assert!(
            unknown.is_empty(),
            "table rows without a command: {unknown:?}"
        );
        let unused: Vec<_> = MCP_ONLY_OPERATIONS
            .iter()
            .filter(|id| !COMMAND_OPERATIONS.iter().any(|(_, op)| op == *id))
            .collect();
        assert!(
            unused.is_empty(),
            "MCP-only operations without a command: {unused:?}"
        );
    }

    /// `r3 <group> <leaf>`: the leaf is the operation id without the nouns of the group, so the
    /// CLI, the MCP tool and the API operation share one name.
    #[test]
    fn every_command_is_named_after_its_operation() {
        let wrong: Vec<String> = COMMAND_OPERATIONS
            .iter()
            .filter_map(|(path, operation)| {
                let (group, leaf) = path.rsplit_once(' ').unwrap_or(("", path));
                let expected = rule_name(group, operation);
                (expected.as_deref() != Some(leaf))
                    .then(|| format!("r3 {path} ({operation}) should be {expected:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// `--save false` must let a user preview the generated secrets without saving them; the
    /// default stays saving.
    #[test]
    fn generate_env_can_be_told_not_to_save() {
        let parse = |extra: &[&str]| {
            let mut argv = vec![
                "r3",
                "http://127.0.0.1:1",
                "app",
                "generate-env-secrets",
                "abc",
            ];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).map(|a| a.command) {
                Ok(Command::App(AppCommand::GenerateEnvSecrets { save, .. })) => Ok(save),
                other => Err(format!("{other:?}")),
            }
        };
        assert_eq!(parse(&[]), Ok(true));
        assert_eq!(parse(&["--save", "false"]), Ok(false));
        assert_eq!(parse(&["--save", "true"]), Ok(true));
        assert_eq!(parse(&["--save"]), Ok(true));
    }

    /// A DR backup or restore cannot run without a passphrase, so the command refuses to start
    /// instead of sending a request the server must reject.
    #[test]
    fn dr_commands_require_a_passphrase() {
        let commands: [&[&str]; 4] = [
            &["dr", "create"],
            &["dr", "restore", "abc"],
            &["dr", "restore-s3", "abc"],
            &["dr", "restore-upload", "--file", "b.r3bundle"],
        ];
        for command in commands {
            let argv = [&["r3", "http://127.0.0.1:1"][..], command].concat();
            assert!(
                Args::try_parse_from(&argv).is_err(),
                "{command:?} ran without a passphrase"
            );
            let with = [&argv[..], &["--passphrase", "p"]].concat();
            assert!(
                Args::try_parse_from(&with).is_ok(),
                "{command:?} refused a passphrase"
            );
        }
    }

    /// Source: CLI parity with the panel and MCP, which can turn the node alerts off. A bare
    /// `--enabled` (as older scripts write it) still turns them on.
    #[test]
    fn the_node_alerts_can_be_turned_off() {
        let parse = |extra: &[&str]| {
            let mut argv = vec!["r3", "http://127.0.0.1:1", "platform", "update-node-alerts"];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).map(|a| a.command) {
                Ok(Command::Platform(PlatformCommand::UpdateNodeAlerts { enabled, .. })) => {
                    Ok(enabled)
                }
                other => Err(format!("{other:?}")),
            }
        };
        assert_eq!(parse(&["--enabled", "false"]), Ok(false));
        assert_eq!(parse(&["--enabled=false"]), Ok(false));
        assert_eq!(parse(&["--min-disk-percent", "25"]), Ok(true));
        assert_eq!(parse(&["--enabled"]), Ok(true));
    }

    /// The port switches take `--enable false`, and a bare `--enable` (as the docs and older
    /// scripts write it) still turns the option on.
    #[test]
    fn the_port_switches_take_a_bare_or_an_explicit_value() {
        let parse = |command: &str, extra: &[&str]| {
            let mut argv = vec!["r3", "http://127.0.0.1:1", "port", command, "abc"];
            argv.extend_from_slice(extra);
            match Args::try_parse_from(argv).map(|a| a.command) {
                Ok(Command::Port(PortCommand::UpdateEarlyData { enable, .. }))
                | Ok(Command::Port(PortCommand::UpdateTransparent { enable, .. })) => Ok(enable),
                other => Err(format!("{other:?}")),
            }
        };
        for command in ["update-early-data", "update-transparent"] {
            assert_eq!(parse(command, &[]), Ok(true), "{command}");
            assert_eq!(parse(command, &["--enable"]), Ok(true), "{command}");
            assert_eq!(
                parse(command, &["--enable", "false"]),
                Ok(false),
                "{command}"
            );
        }
    }

    /// Accepts one connection, reads its first bytes, and then lets `silence` pass on the paused
    /// clock before it writes `answer`. The clock stops only after the client sent something, so
    /// the jump in time cannot end the TCP connect.
    async fn answer_after(
        listener: tokio::net::TcpListener,
        silence: Duration,
        answer: &str,
    ) -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await?;
        let mut request = [0u8; 4096];
        anyhow::ensure!(
            stream.read(&mut request).await? > 0,
            "the client sent nothing"
        );
        tokio::time::pause();
        tokio::time::sleep(silence).await;
        stream.write_all(answer.as_bytes()).await?;
        Ok(())
    }

    /// The API client of the real commands for a local server at `scheme`.
    async fn local_api(
        scheme: &str,
    ) -> anyhow::Result<(tokio::net::TcpListener, api_client::ApiClient)> {
        // Another test may have installed the provider already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let api = api_client::ApiClient {
            client: http_client()?,
            server: format!("{scheme}://{}", listener.local_addr()?),
            token: "token".to_string(),
        };
        Ok((listener, api))
    }

    /// Source: `POST /api/upgrade` answers after the server downloaded and installed the release,
    /// and the server allows more than ten minutes for that. A client that gives up earlier
    /// reports a failure for an upgrade that goes on.
    #[tokio::test]
    async fn a_command_waits_for_a_server_that_works_for_minutes() -> anyhow::Result<()> {
        let (listener, api) = local_api("http").await?;
        let answer = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
        let server = answer_after(listener, Duration::from_secs(20 * 60), answer);
        let (served, upgraded) = tokio::join!(server, api.upgrade_server());
        upgraded?;
        served
    }

    /// Source: the command must end when no connection comes up. This server accepts the TCP
    /// connection and never answers the TLS handshake.
    #[tokio::test]
    async fn a_command_gives_up_on_a_connection_that_never_comes_up() -> anyhow::Result<()> {
        let (listener, api) = local_api("https").await?;
        let hour = Duration::from_secs(60 * 60);
        tokio::select! {
            served = answer_after(listener, hour, "") => {
                served?;
                bail!("the command still waits after an hour");
            }
            upgraded = api.upgrade_server() => assert!(upgraded.is_err()),
        }
        Ok(())
    }

    /// Source: `r3 update` must end when the release server stops in the middle of a file. This
    /// server announces a file and sends no byte of it.
    #[tokio::test]
    async fn a_download_that_stops_ends_the_update() -> anyhow::Result<()> {
        let (listener, api) = local_api("http").await?;
        let client = release_client()?;
        let url = format!("{}/r3.tar.gz", api.server);
        let stopped = async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut stream, _) = listener.accept().await?;
            let mut request = [0u8; 4096];
            anyhow::ensure!(
                stream.read(&mut request).await? > 0,
                "the client sent nothing"
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000\r\n\r\n")
                .await?;
            tokio::time::pause();
            tokio::time::sleep(Duration::from_secs(60 * 60)).await;
            anyhow::Ok(())
        };
        tokio::select! {
            served = stopped => {
                served?;
                bail!("the download still waits after an hour");
            }
            file = download(&client, &url) => assert!(file.is_err()),
        }
        Ok(())
    }

    /// A directory for the files of one test.
    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(name: &str) -> anyhow::Result<Self> {
            let dir = std::env::temp_dir().join(format!("r3-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        /// The name and the size of every file, sorted by name.
        fn files(&self) -> anyhow::Result<Vec<(String, u64)>> {
            let mut files = Vec::new();
            for entry in std::fs::read_dir(&self.0)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                files.push((name, entry.metadata()?.len()));
            }
            files.sort();
            Ok(files)
        }

        /// Waits for a file of `size` bytes.
        async fn wait_for_size(&self, size: u64) -> anyhow::Result<()> {
            for _ in 0..200 {
                if self.files()?.iter().any(|(_, stored)| *stored == size) {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            bail!("no file holds {size} bytes: {:?}", self.files()?)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                eprintln!("{} stays: {err}", self.0.display());
            }
        }
    }

    /// Reads the head of a request. Returns it with the first bytes of the body.
    async fn read_head(stream: &mut tokio::net::TcpStream) -> anyhow::Result<(String, Vec<u8>)> {
        use tokio::io::AsyncReadExt;
        let mut head = Vec::new();
        loop {
            anyhow::ensure!(stream.read_buf(&mut head).await? > 0, "no whole head");
            if let Some(end) = head.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let body = head.split_off(end + 4);
                return Ok((String::from_utf8(head)?.to_lowercase(), body));
            }
        }
    }

    /// Source: a file can be larger than the memory, so a command must read it while it sends it.
    /// The last byte changes after the server got the first one, and only a command that has not
    /// read the whole file yet sends the new value. The length must be announced, because without
    /// it a server cannot tell a file that ends early (RFC 9112 section 8).
    async fn check_streamed_upload(
        name: &str,
        upload: impl AsyncFnOnce(api_client::ApiClient, String) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const SIZE: usize = 64 * 1024 * 1024;
        let dir = TestDir::new(name)?;
        let path = dir.0.join("upload.bin");
        let mut file = std::fs::File::create(&path)?;
        file.set_len(SIZE as u64)?;
        let (listener, api) = local_api("http").await?;
        let server = async {
            let (mut stream, _) = listener.accept().await?;
            let (head, mut body) = read_head(&mut stream).await?;
            file.seek(SeekFrom::Start(SIZE as u64 - 1))?;
            file.write_all(b"x")?;
            anyhow::ensure!(
                head.contains(&format!("content-length: {SIZE}\r\n")),
                "{head}"
            );
            while body.len() < SIZE {
                anyhow::ensure!(
                    stream.read_buf(&mut body).await? > 0,
                    "the upload ended early"
                );
            }
            let answer = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
            stream.write_all(answer.as_bytes()).await?;
            anyhow::Ok(body)
        };
        let file = path.to_string_lossy().into_owned();
        let (body, uploaded) = tokio::join!(server, upload(api, file));
        let body = body?;
        uploaded?;
        assert_eq!((body.len(), body.last()), (SIZE, Some(&b'x')));
        Ok(())
    }

    #[tokio::test]
    async fn a_bundle_is_read_while_it_is_uploaded() -> anyhow::Result<()> {
        check_streamed_upload("dr-upload", async |api, file| {
            api.restore_dr_file(&file, Some("secret")).await
        })
        .await
    }

    #[tokio::test]
    async fn an_app_file_is_read_while_it_is_uploaded() -> anyhow::Result<()> {
        check_streamed_upload("file-upload", async |api, file| {
            let (id, path) = ("app".to_string(), "/data/upload.bin".to_string());
            run_app_files(&api, AppFilesCommand::Upload { id, path, file }).await
        })
        .await
    }

    #[tokio::test]
    async fn a_volume_archive_is_read_while_it_is_uploaded() -> anyhow::Result<()> {
        check_streamed_upload("archive-upload", async |api, file| {
            let (id, volume) = ("app".to_string(), "data".to_string());
            run_app_volumes(&api, AppVolumesCommand::ImportArchive { id, volume, file }).await
        })
        .await
    }

    /// Serves a download of two pieces. `between` runs once the client can have the first piece,
    /// and tells whether the second one follows.
    async fn serve_pieces(
        listener: tokio::net::TcpListener,
        piece: &[u8],
        between: impl AsyncFnOnce() -> anyhow::Result<bool>,
    ) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        let (mut stream, _) = listener.accept().await?;
        read_head(&mut stream).await?;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            2 * piece.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(piece).await?;
        if between().await? {
            stream.write_all(piece).await?;
        }
        Ok(())
    }

    /// Source: a bundle can be larger than the memory, so the command must write it to the disk
    /// while it arrives. The name of the target may show only a complete file.
    #[tokio::test]
    async fn a_download_goes_to_the_disk_while_it_arrives() -> anyhow::Result<()> {
        let dir = TestDir::new("download")?;
        let target = dir.0.join("state.r3bundle");
        let piece = vec![7u8; 1024 * 1024];
        let (listener, api) = local_api("http").await?;
        let first_piece_is_stored = async || {
            dir.wait_for_size(piece.len() as u64).await?;
            anyhow::ensure!(!target.exists(), "half a file has the final name");
            Ok(true)
        };
        let path = target.to_string_lossy();
        let (served, saved) = tokio::join!(
            serve_pieces(listener, &piece, first_piece_is_stored),
            api.download_to("/file", &path)
        );
        served?;
        saved?;
        assert_eq!(std::fs::read(&target)?, piece.repeat(2));
        assert_eq!(dir.files()?.len(), 1);
        Ok(())
    }

    /// Source: a download that breaks must keep the earlier file and leave no part of the new one.
    #[tokio::test]
    async fn a_broken_download_keeps_the_earlier_file() -> anyhow::Result<()> {
        let dir = TestDir::new("broken-download")?;
        let target = dir.0.join("state.r3bundle");
        std::fs::write(&target, b"earlier")?;
        let (listener, api) = local_api("http").await?;
        let path = target.to_string_lossy();
        let (served, saved) = tokio::join!(
            serve_pieces(listener, &[7u8; 1024], async || Ok(false)),
            api.download_to("/file", &path)
        );
        served?;
        assert!(saved.is_err());
        assert_eq!(std::fs::read(&target)?, b"earlier");
        assert_eq!(dir.files()?.len(), 1);
        Ok(())
    }

    #[test]
    fn a_newer_version_is_detected_by_number_not_by_text() {
        assert_eq!(newer_than("1.7.4", "1.7.3"), Some(true));
        assert_eq!(newer_than("1.8.0", "1.7.99"), Some(true));
        assert_eq!(newer_than("1.7.3", "1.7.3"), Some(false));
        assert_eq!(newer_than("1.7.2", "1.7.10"), Some(false));
        assert_eq!(newer_than("unknown", "1.7.3"), None);
    }

    #[test]
    fn the_digest_is_read_from_the_sum_file_with_or_without_a_dot_prefix() {
        let sums = "abc123  ./r3-x86_64-unknown-linux-musl.tar.gz\ndef456  SHA256SUMS\n";
        assert_eq!(
            digest_of(sums, "r3-x86_64-unknown-linux-musl.tar.gz").unwrap(),
            "abc123"
        );
        assert!(digest_of(sums, "r3-aarch64-unknown-linux-musl.tar.gz").is_err());
    }
}
