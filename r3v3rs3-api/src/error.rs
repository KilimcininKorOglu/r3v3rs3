use serde_derive::{Deserialize, Serialize};
use thiserror::Error;
use utoipa::ToSchema;

use crate::{id::ShortId, multiaddr::Multiaddr};

#[derive(Serialize, Deserialize, ToSchema)]
pub struct ErrorMessage {
    pub message: String,
    pub error: Option<Error>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Error, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "message")]
#[non_exhaustive]
pub enum Error {
    #[error("invalid listening address: {addr}")]
    InvalidListeningAddress {
        #[schema(value_type = String)]
        addr: Multiaddr,
    },

    #[error("invalid server address: {addr}")]
    InvalidServerAddress {
        #[schema(value_type = String)]
        addr: Multiaddr,
    },

    #[error("invalid subject name: {name}")]
    InvalidSubjectName { name: String },

    #[error("invalid virtual host: {host}")]
    InvalidVirtualHost { host: String },

    #[error("invalid server url: {url}")]
    InvalidServerUrl { url: String },

    #[error("invalid CIDR block: {cidr}")]
    InvalidCidr { cidr: String },

    #[error("failed to refresh CDN IP ranges")]
    FailedToRefreshCdnRanges,

    #[error("failed to refresh the app store catalog")]
    FailedToRefreshAppStore,

    #[error("failed to refresh the engine catalog")]
    FailedToRefreshEngines,

    #[error("no release newer than the running version is available")]
    NoNewRelease,

    #[error("failed to install the server upgrade")]
    UpgradeFailed,

    #[error("a server upgrade is already running")]
    UpgradeRunning,

    #[error("failed to build the DNS resolver: {reason}")]
    FailedToBuildDnsResolver { reason: String },

    #[error("invalid multiaddr: {addr}")]
    InvalidMultiaddr { addr: String },

    #[error("invalid host port {value}: use tcp/<port> or udp/<first>-<last> with ports 1-65535")]
    InvalidHostPort { value: String },

    #[error("the port {addr} cannot be transparent: only a TCP or UDP port can")]
    TransparentNotSupported { addr: String },

    #[error("the ports of {addr} overlap the port {other}")]
    PortRangeOverlap { addr: String, other: String },

    #[error("the upstream servers must name as many ports as the port {addr}")]
    UpstreamRangeMismatch { addr: String },

    #[error("a transparent port cannot send to the loopback upstream server {addr}")]
    TransparentLoopbackUpstream { addr: String },

    #[error("missing TLS termination config")]
    TlsTerminationConfigMissing,

    #[error("a disaster recovery backup needs a passphrase")]
    DisasterRecoveryPassphraseRequired,

    #[error("the passphrase is wrong, or the file is no intact disaster recovery bundle")]
    DisasterRecoveryBundleRefused,

    #[error("PROXY protocol works only on TCP, TLS, HTTP and HTTPS ports")]
    ProxyProtocolNotSupported,

    #[error("PROXY protocol needs at least one trusted address block")]
    ProxyProtocolTrustedMissing,

    #[error("certificate is in use: {id}")]
    CertificateInUse { id: ShortId },

    #[error("a request can delete at most {max} certificates")]
    TooManyCertificates { max: usize },

    #[error("client CA certificate must be a root certificate: {id}")]
    InvalidClientCaCert { id: ShortId },

    #[error("client authentication needs at least one root certificate")]
    ClientCaCertsMissing,

    #[error("upstream client certificate must be a client certificate with a private key: {id}")]
    InvalidClientCert { id: ShortId },

    #[error("failed to generate self-signed certificate")]
    FailedToGenerateSelfSignedCertificate,

    #[error("failed to read certificate")]
    FailedToReadCertificate,

    #[error("failed to read private key")]
    FailedToReadPrivateKey,

    #[error("invalid short id: {id}")]
    InvalidShortId { id: String },

    #[error("id not found: {id}")]
    IdNotFound { id: String },

    #[error("port id already exists: {id}")]
    IdAlreadyExists { id: ShortId },

    #[error("proxy is managed by service discovery and cannot be changed: {id}")]
    ProxyReadOnly { id: ShortId },

    #[error("the field comes from the app settings and cannot be changed in the proxy: {field}")]
    AppProxyFieldLocked { field: String },

    #[error("the proxy is not an HTTP proxy: {id}")]
    NotHttpProxy { id: ShortId },

    #[error("certificate is managed by service discovery and cannot be deleted: {id}")]
    CertificateReadOnly { id: ShortId },

    #[error("invalid service discovery settings: {reason}")]
    InvalidDiscoveryConfig { reason: String },

    #[error("invalid container settings: {reason}")]
    InvalidContainerSpec { reason: String },

    #[error("invalid OIDC settings: {reason}")]
    InvalidOidcConfig { reason: String },

    #[error("the deployment platform is not enabled")]
    PlatformDisabled,

    #[error("the deployment platform failed to start")]
    PlatformFailed,

    #[error("an app with this name already exists: {name}")]
    AppNameExists { name: String },

    #[error("a deployment of the app is in progress: {name}")]
    AppBusy { name: String },

    #[error("the app has no running deployment to stop or start: {name}")]
    AppNotDeployed { name: String },

    #[error("the deployment has no image to roll back to: {id}")]
    RollbackUnavailable { id: ShortId },

    #[error("the target of the app does not support a terminal")]
    TerminalUnsupported,

    #[error("the app has no running deployment: {name}")]
    AppNotRunning { name: String },

    #[error("service {service} not found")]
    ServiceNotFound { service: String },

    #[error("the path is not inside a volume of the app: {path}")]
    InvalidFilePath { path: String },

    #[error("the volume is read-only: {path}")]
    VolumeReadOnly { path: String },

    #[error("the port is in use already: {port}")]
    HostPortUnavailable { port: u16 },

    #[error("an app uses the database: {name}")]
    DatabaseInUse { name: String },

    #[error("the backup failed: {reason}")]
    BackupFailed { reason: String },

    #[error("the restore failed: {reason}")]
    RestoreFailed { reason: String },

    #[error(
        "the transfer stopped: the disk of the server would keep less than {reserve} bytes free"
    )]
    ServerDiskFull { reserve: u64 },

    #[error("point-in-time recovery target is out of range: {reason}")]
    PitrTargetOutOfRange { reason: String },

    #[error("point-in-time recovery is not available for the engine {engine}")]
    PitrUnsupported { engine: String },

    #[error("the backup does not exist: {id}")]
    BackupNotFound { id: String },

    #[error("the S3 backup target is not configured")]
    S3NotConfigured,

    #[error("the S3 operation failed: {reason}")]
    S3OperationFailed { reason: String },

    #[error("the enrollment token is invalid or was used already")]
    InvalidEnrollmentToken,

    #[error("the agent port is not set in the [platform] section of config.toml")]
    AgentPortMissing,

    #[error("a target with this name already exists: {name}")]
    TargetNameExists { name: String },

    #[error("an app runs on the target: {id}")]
    TargetInUse { id: ShortId },

    #[error("the local target cannot be changed or deleted: {id}")]
    TargetReadOnly { id: ShortId },

    #[error("the agent of the target is not connected: {id}")]
    AgentOffline { id: ShortId },

    #[error("the target of an app with deployments cannot change: {name}")]
    AppTargetFixed { name: String },

    #[error("the webhook request is not a JSON event of the Git provider: {reason}")]
    InvalidWebhookPayload { reason: String },

    #[error("invalid Git provider connection: {reason}")]
    InvalidGitConnection { reason: String },

    #[error("a Git provider connection with this name already exists: {name}")]
    GitConnectionNameExists { name: String },

    #[error("the public address must be an http or https URL without a trailing slash: {url}")]
    InvalidPublicUrl { url: String },

    #[error("the authorization expired or was used already, start it again")]
    OauthStateInvalid,

    #[error("the Git provider connection is not connected: {id}")]
    GitConnectionNotConnected { id: ShortId },

    #[error("the GitHub App is not installed on an account yet")]
    GithubAppNotInstalled,

    #[error("the Git provider failed: {reason}")]
    GitProviderFailed { reason: String },

    #[error("the app {name} uses the Git provider connection")]
    GitConnectionInUse { name: String },

    #[error("the platform needs a public address before it installs a webhook")]
    PublicUrlMissing,

    #[error("acme account creation failed")]
    AcmeAccountCreationFailed,

    #[error("unsupported acme challenge: {challenge}")]
    AcmeUnsupportedChallenge { challenge: String },

    #[error("acme request needs at least one domain name")]
    AcmeIdentifiersMissing,

    #[error("invalid acme domain name: {identifier}")]
    AcmeInvalidIdentifier { identifier: String },

    #[error("wildcard domain name needs the dns-01 challenge: {identifier}")]
    AcmeWildcardNeedsDnsChallenge { identifier: String },

    #[error("dns-01 challenge needs a dns provider with credentials")]
    AcmeDnsProviderRequired,

    #[error("an ACME entry names a dns provider and a dns credential, not both")]
    AcmeCredentialConflict,

    #[error("the renewal interval must be between {min} and {max} days: {days}")]
    AcmeRenewalDaysInvalid { min: u64, max: u64, days: u64 },

    #[error("the dns credential {name} does not exist")]
    DnsCredentialNotFound { name: String },

    #[error("the dns credential {name} is in use by an ACME entry")]
    DnsCredentialInUse { name: String },

    #[error("a dns credential with the name {name} exists already")]
    DnsCredentialNameTaken { name: String },

    #[error("a dns credential needs a name")]
    DnsCredentialNameRequired,

    #[error("the dns credentials could not be read")]
    FailedToLoadDnsCredentials,

    #[error("the webhook url must use https, or http on a loopback address: {url}")]
    AcmeWebhookUrlInvalid { url: String },

    #[error("the notification webhook url must use https, or http on a loopback address: {url}")]
    NotificationWebhookUrlInvalid { url: String },

    #[error("no notification webhook is set")]
    NotificationWebhookMissing,

    #[error("the notification webhook failed: {reason}")]
    NotificationFailed { reason: String },

    #[error("the dns exec program is not in the acme_exec programs of config.toml: {program}")]
    AcmeExecProgramNotAllowed { program: String },

    #[error("the {field} value of the dns provider is invalid")]
    AcmeDnsProviderInvalid { field: String },

    #[error("the ACME DNS alias configuration is invalid: {reason}")]
    AcmeDnsAliasInvalid { reason: String },

    #[error("unauthorized")]
    Unauthorized,

    #[error("the MCP server is disabled in config.toml")]
    McpDisabled,

    #[error("unknown MCP client: {id}")]
    McpClientUnknown { id: String },

    #[error("the redirect URI does not belong to the MCP client")]
    McpRedirectInvalid,

    #[error("the MCP authorization request is invalid or was used already, start it again")]
    McpGrantInvalid,

    #[error(
        "the access of the MCP session ended, but the database keeps its record; revoke it again"
    )]
    FailedToDeleteMcpSession,

    #[error("the role of the account does not allow this action")]
    Forbidden,

    #[error("failed to create account")]
    FailedToCreateAccount,

    #[error("failed to load the accounts")]
    FailedToLoadAccounts,

    #[error("failed to load the proxy settings of the apps")]
    FailedToLoadAppProxySettings,

    #[error("invalid login credentials")]
    InvalidLoginCredentials,

    #[error("too many login attempts")]
    TooManyLoginAttempts,

    #[error(
        "the client IP is temporarily banned due to too many failed sign-in attempts: {seconds}s remaining"
    )]
    IpBanned { seconds: u64 },

    #[error("invalid username: {username}")]
    InvalidUsername { username: String },

    #[error("password is required for user: {username}")]
    PasswordRequired { username: String },

    #[error("the password needs at least {min} characters")]
    PasswordTooShort { min: usize },

    #[error("an account with this username already exists: {username}")]
    AccountExists { username: String },

    #[error("account not found: {username}")]
    AccountNotFound { username: String },

    #[error("an account cannot delete itself or change its own role")]
    CannotChangeOwnAccount,

    #[error("an admin account sees every proxy and cannot have a proxy list")]
    InvalidAccountScope,

    #[error("the proxy list of the account names a proxy that does not exist: {id}")]
    UnknownScopeProxy { id: String },

    #[error("at least one admin account must remain")]
    LastAdmin,

    #[error("invalid token name: {name}")]
    InvalidTokenName { name: String },

    #[error("token is missing or shorter than 16 characters: {name}")]
    InvalidToken { name: String },

    #[error("invalid header name: {name}")]
    InvalidHeaderName { name: String },

    #[error("header cannot be changed: {name}")]
    ProtectedHeader { name: String },

    #[error("invalid header value: {value}")]
    InvalidHeaderValue { value: String },

    #[error("invalid header rule: {rule}")]
    InvalidHeaderRule { rule: String },

    #[error("invalid media type: {mime}")]
    InvalidMimeType { mime: String },

    #[error("compression algorithm is listed more than once: {algorithm}")]
    DuplicateCompressionAlgorithm { algorithm: String },

    #[error("stream priority urgency must be from 0 to 7: {urgency}")]
    InvalidPriorityUrgency { urgency: u8 },

    #[error("maximum response size must be from 1 byte to the memory limit")]
    InvalidCacheSize,

    #[error("timeout must be greater than zero")]
    InvalidTimeout,

    #[error("the {name} setting must be longer than zero")]
    ZeroDuration { name: String },

    #[error("maximum datagram size must be between 512 and 65527 bytes")]
    InvalidDatagramSize,

    #[error("health check path must start with / and only HTTP proxies use it: {path}")]
    InvalidHealthCheckPath { path: String },

    #[error("active health check interval must be at least one second")]
    InvalidHealthCheckInterval,

    #[error("at least one upstream server must have a weight above 0")]
    AllServersDrained,

    #[error(
        "circuit breaker needs a failure ratio from 1 to 100, at least one request, and a window and an open duration above zero"
    )]
    InvalidCircuitBreaker,

    #[error("retry attempts must be from 1 to 10")]
    InvalidRetryAttempts,

    #[error("the {name} limit must be from {min} to {max}")]
    InvalidHttpLimits { name: String, min: u64, max: u64 },

    #[error("unknown display time zone: {timezone}")]
    InvalidDisplayTimezone { timezone: String },

    #[error("sticky cookie name must be a cookie token: {name}")]
    InvalidStickyCookieName { name: String },

    #[error("invalid path regex: {pattern}")]
    InvalidPathRegex { pattern: String },

    #[error("path prefix must start with / and cannot contain ? or #: {prefix}")]
    InvalidPathPrefix { prefix: String },

    #[error("route path cannot contain ;, ?, #, a space or a character outside a URL path: {path}")]
    InvalidRoutePath { path: String },

    #[error("invalid redirect rule: {rule}")]
    InvalidRedirectRule { rule: String },

    #[error("redirect status must be 301, 302, 307 or 308: {status}")]
    InvalidRedirectStatus { status: u16 },

    #[error("redirect target cannot be empty or contain a control character: {target}")]
    InvalidRedirectTarget { target: String },

    #[error("mirror percent must be from 1 to 100: {percent}")]
    InvalidMirrorPercent { percent: u8 },

    #[error("a route cannot have both servers and a fixed response")]
    RouteResponseConflict,

    #[error("the main domain must be one of the domains, written as a DNS name: {domain}")]
    InvalidCanonicalDomain { domain: String },

    #[error(
        "fixed response status must be 200, 400, 403, 404, 410, 429, 451, 500, 502 or 503: {status}"
    )]
    InvalidFixedStatus { status: u16 },

    #[error("maintenance status must be an HTTP status code from 100 to 599: {status}")]
    InvalidMaintenanceStatus { status: u16 },

    #[error("fixed response body cannot be longer than {max} bytes")]
    FixedBodyTooLarge { max: usize },

    #[error("an uploaded certificate field cannot be larger than {max} bytes")]
    CertFieldTooLarge { max: usize },

    #[error("custom error page status must be an HTTP error code from 400 to 599: {status}")]
    InvalidErrorPageStatus { status: u16 },

    #[error("custom error page body cannot be longer than {max} bytes")]
    ErrorPageBodyTooLarge { max: usize },

    #[error("an access list needs a name")]
    AccessListNameRequired,

    #[error(
        "an access list replaces the IP filter and the authentication, so they cannot be set together"
    )]
    AccessListConflict,

    #[error("access list not found: {id}")]
    AccessListNotFound { id: ShortId },

    #[error("a proxy uses the access list: {id}")]
    AccessListInUse { id: ShortId },

    #[error("failed to hash password")]
    FailedToHashPassword,

    #[error("failed to fetch log")]
    FailedToFetchLog,

    #[error("failed to save the configuration")]
    FailedToSaveConfig,

    #[error("failed to invoke rpc")]
    FailedToInvokeRpc,

    #[error("the release version of the binary is not set")]
    ReleaseVersionNotSet,

    #[error("failed to list network interfaces")]
    FailedToListNetworkInterfaces,

    #[error("failed to create the certificate archive")]
    FailedToCreateCertificateArchive,

    #[error("scheduled command not found: {id}")]
    ScheduledCommandNotFound {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("deployment not pending approval: {id}")]
    DeploymentNotPendingApproval {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("deployment not active: {id}")]
    DeploymentNotActive {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("invalid passkey")]
    InvalidPasskey,

    #[error("registry already exists: {server}")]
    RegistryExists { server: String },

    #[error("invalid registry: {reason}")]
    InvalidRegistry { reason: String },

    #[error("invalid environment variable group: {reason}")]
    InvalidEnvGroup { reason: String },

    #[error("invalid project: {reason}")]
    InvalidProject { reason: String },

    #[error("invalid environment: {reason}")]
    InvalidEnvironment { reason: String },

    #[error("webhook not found: {id}")]
    WebhookNotFound {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("invalid webhook: {reason}")]
    InvalidWebhook { reason: String },

    #[error("webhook delivery failed: {reason}")]
    WebhookDeliveryFailed { reason: String },

    #[error("invalid replay request: {reason}")]
    InvalidReplayRequest { reason: String },

    #[error("grpc operation failed: {reason}")]
    GrpcError { reason: String },

    #[error("invalid backup settings: {reason}")]
    InvalidBackupConfig { reason: String },

    #[error("invalid anomaly alert rules: {reason}")]
    InvalidAnomalyAlertRules { reason: String },

    #[error("invalid auto-quarantine configuration: {reason}")]
    InvalidAutoQuarantineConfig { reason: String },

    #[error("invalid IP address: {ip}")]
    InvalidIpAddress { ip: String },

    #[error("the request body is larger than this operation accepts")]
    RequestBodyTooLarge,

    #[error("{ip} is on the allowed list of the quarantine")]
    QuarantineAllowedIp { ip: String },

    #[error("invalid GeoIP configuration: {reason}")]
    InvalidGeoIpConfig { reason: String },

    #[error("GeoIP database update failed: {reason}")]
    GeoIpUpdateFailed { reason: String },

    #[error("MaxMind license key is required to download GeoIP database updates")]
    GeoIpLicenseKeyRequired,

    #[error("error page theme not found: {id}")]
    ErrorPageThemeNotFound {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("invalid error page theme: {reason}")]
    InvalidErrorPageTheme { reason: String },

    #[error("a proxy uses the error page theme: {id}")]
    ErrorPageThemeInUse {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("invalid compression dictionary: {reason}")]
    InvalidCompressionDictionary { reason: String },

    #[error("invalid scheduled command: {reason}")]
    InvalidScheduledCommand { reason: String },

    #[error("the scheduled command is already running: {id}")]
    ScheduledCommandRunning {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("the app has no image update to check: {reason}")]
    ImageUpdateUnsupported { reason: String },

    #[error("invalid certificate transparency configuration: {reason}")]
    InvalidCtConfig { reason: String },

    #[error("invalid prune policy: {reason}")]
    InvalidPrunePolicy { reason: String },

    #[error("compression dictionary not found: {id}")]
    CompressionDictionaryNotFound {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("active connection not found: {id}")]
    ConnectionNotFound {
        #[schema(value_type = String)]
        id: ShortId,
    },

    #[error("certificate transparency check failed: {reason}")]
    CtCheckFailed { reason: String },

    #[error("a certificate transparency check is already running")]
    CtCheckRunning,

    #[error("certificate transparency entry not found: {id}")]
    CtEntryNotFound { id: String },
}

/// Every HTTP status that [`Error::status_code`] returns. The OpenAPI document lists them for
/// each operation, so a status that the function gains goes here too.
pub const ERROR_STATUSES: [u16; 11] = [400, 401, 403, 404, 409, 413, 429, 500, 502, 503, 507];

impl Error {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::RegistryExists { .. } => 409,
            Self::IdNotFound { .. }
            | Self::AccountNotFound { .. }
            | Self::AppNotRunning { .. }
            | Self::ServiceNotFound { .. }
            | Self::BackupNotFound { .. }
            | Self::ScheduledCommandNotFound { .. }
            | Self::WebhookNotFound { .. }
            | Self::ErrorPageThemeNotFound { .. }
            | Self::CompressionDictionaryNotFound { .. }
            | Self::ConnectionNotFound { .. }
            | Self::CtEntryNotFound { .. } => 404,
            Self::Unauthorized => 401,
            Self::Forbidden
            | Self::ProxyReadOnly { .. }
            | Self::CertificateReadOnly { .. }
            | Self::TargetReadOnly { .. } => 403,
            Self::TooManyLoginAttempts | Self::IpBanned { .. } => 429,
            Self::CertFieldTooLarge { .. } | Self::RequestBodyTooLarge => 413,
            // RFC 4918 section 11.5: the server cannot store what the request needs.
            Self::ServerDiskFull { .. } => 507,
            Self::AccountExists { .. }
            | Self::IdAlreadyExists { .. }
            | Self::DnsCredentialNameTaken { .. }
            | Self::CertificateInUse { .. }
            | Self::AccessListInUse { .. }
            | Self::DnsCredentialInUse { .. }
            | Self::AppNotDeployed { .. }
            | Self::RollbackUnavailable { .. }
            | Self::DeploymentNotPendingApproval { .. }
            | Self::DeploymentNotActive { .. }
            | Self::AppNameExists { .. }
            | Self::AppBusy { .. }
            | Self::UpgradeRunning
            | Self::CtCheckRunning
            | Self::ScheduledCommandRunning { .. }
            | Self::TargetNameExists { .. }
            | Self::GitConnectionNameExists { .. }
            | Self::GitConnectionNotConnected { .. }
            | Self::GithubAppNotInstalled
            | Self::GitConnectionInUse { .. }
            | Self::PublicUrlMissing
            | Self::TargetInUse { .. }
            | Self::AppTargetFixed { .. }
            | Self::HostPortUnavailable { .. }
            | Self::DatabaseInUse { .. }
            | Self::ErrorPageThemeInUse { .. }
            | Self::QuarantineAllowedIp { .. } => 409,
            Self::AgentOffline { .. }
            | Self::PlatformDisabled
            | Self::PlatformFailed
            | Self::FailedToInvokeRpc => 503,
            Self::NotificationFailed { .. }
            | Self::AcmeAccountCreationFailed
            | Self::GitProviderFailed { .. }
            | Self::FailedToRefreshAppStore
            | Self::FailedToRefreshEngines
            | Self::FailedToRefreshCdnRanges
            | Self::GrpcError { .. }
            | Self::GeoIpUpdateFailed { .. }
            | Self::WebhookDeliveryFailed { .. }
            | Self::CtCheckFailed { .. } => 502,
            Self::FailedToFetchLog
            | Self::FailedToSaveConfig
            | Self::ReleaseVersionNotSet
            | Self::FailedToHashPassword
            | Self::FailedToLoadAccounts
            | Self::FailedToDeleteMcpSession
            | Self::FailedToCreateAccount
            | Self::FailedToLoadDnsCredentials
            | Self::FailedToBuildDnsResolver { .. }
            | Self::FailedToLoadAppProxySettings
            | Self::FailedToCreateCertificateArchive
            | Self::FailedToListNetworkInterfaces
            | Self::FailedToGenerateSelfSignedCertificate
            | Self::UpgradeFailed
            | Self::BackupFailed { .. }
            | Self::RestoreFailed { .. }
            | Self::S3OperationFailed { .. } => 500,
            _ => 400,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_status_codes() {
        assert_eq!(Error::FailedToRefreshCdnRanges.status_code(), 502);
        assert_eq!(Error::FailedToListNetworkInterfaces.status_code(), 500);
        assert_eq!(
            Error::FailedToGenerateSelfSignedCertificate.status_code(),
            500
        );
        assert_eq!(Error::UpgradeFailed.status_code(), 500);
        // The request conflicts with the current state (RFC 9110 section 15.5.10).
        assert_eq!(Error::UpgradeRunning.status_code(), 409);
        assert_eq!(Error::FailedToSaveConfig.status_code(), 500);
        // The server cannot handle the request at the moment (RFC 9110 section 15.6.4).
        assert_eq!(Error::FailedToInvokeRpc.status_code(), 503);
        assert_eq!(Error::FailedToRefreshAppStore.status_code(), 502);
        assert_eq!(Error::Unauthorized.status_code(), 401);
        assert_eq!(Error::Forbidden.status_code(), 403);
    }

    /// RFC 9110 section 15.5.10: 409 tells that the request conflicts with the current state, so
    /// the client can solve the conflict and send it again. A name that is taken, a resource in
    /// use and an app or a deployment in another state are such conflicts.
    #[test]
    fn a_conflict_with_the_current_state_answers_409() {
        let (id, name) = (ShortId::new(), || "main".to_string());
        for err in [
            Error::IdAlreadyExists { id },
            Error::DnsCredentialNameTaken { name: name() },
            Error::CertificateInUse { id },
            Error::AccessListInUse { id },
            Error::DnsCredentialInUse { name: name() },
            Error::AppNotDeployed { name: name() },
            Error::RollbackUnavailable { id },
            Error::DeploymentNotPendingApproval { id },
            Error::DeploymentNotActive { id },
        ] {
            assert_eq!(err.status_code(), 409, "{err}");
        }
    }

    /// RFC 9110 sections 15.6.1 and 15.6.3: a failure of the server itself is 500, and a failure
    /// of the server behind it, here the certificate authority, is 502. Neither is the fault of
    /// the request.
    #[test]
    fn a_failure_of_the_server_is_no_client_error() {
        let reason = "no nameserver".to_string();
        for (err, status) in [
            (Error::FailedToLoadDnsCredentials, 500),
            (Error::FailedToCreateAccount, 500),
            (Error::FailedToBuildDnsResolver { reason }, 500),
            (Error::AcmeAccountCreationFailed, 502),
        ] {
            assert_eq!(err.status_code(), status, "{err}");
        }
    }

    /// `IdNotFound` answers for tokens, proxies, apps and every other resource, so its message
    /// must not name one resource type, the same as `error.id_not_found` in the locale files.
    #[test]
    fn a_missing_id_message_names_no_resource_type() {
        let message = Error::IdNotFound { id: "abc".into() }.to_string();
        assert!(!message.contains("port"), "{message}");
        assert!(message.contains("abc"), "{message}");
    }
}
