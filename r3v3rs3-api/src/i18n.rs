//! Translations and display preferences shared by the WebUI and the pages that the server renders.

use crate::error::Error;
use serde_derive::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Name of the cookie that stores the language selected in the WebUI.
pub const LOCALE_COOKIE: &str = "r3v3rs3_lang";

/// Name of the cookie that stores the theme selected in the WebUI.
pub const THEME_COOKIE: &str = "r3v3rs3_theme";

type Table = HashMap<String, String>;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Locale {
    #[default]
    En,
    Tr,
}

impl Locale {
    pub const ALL: [Locale; 2] = [Locale::En, Locale::Tr];

    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Tr => "tr",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|locale| locale.code().eq_ignore_ascii_case(code.trim()))
    }

    /// Reads the language from a `Cookie` header value. A missing cookie or an unknown language
    /// gives the default language.
    pub fn from_cookie_header(header: &str) -> Self {
        cookie_value(header, LOCALE_COOKIE)
            .and_then(Self::from_code)
            .unwrap_or_default()
    }

    /// Returns the text of the key. A key that this language does not define falls back to
    /// English. A key that English does not define returns the key itself, so the gap is visible.
    pub fn t(self, key: &str) -> &str {
        table(self)
            .get(key)
            .or_else(|| table(Self::En).get(key))
            .map_or(key, String::as_str)
    }

    /// Returns the text of the key with every `{name}` placeholder replaced by its value.
    pub fn tf(self, key: &str, params: &[(&str, &str)]) -> String {
        params
            .iter()
            .fold(self.t(key).to_string(), |text, (name, value)| {
                text.replace(&format!("{{{name}}}"), value)
            })
    }

    /// Returns the message of an API error. The `error.<variant>` key selects the text, and the
    /// fields of the variant fill its placeholders.
    pub fn error_message(self, error: &Error) -> String {
        let Ok(Value::Object(fields)) = serde_json::to_value(error) else {
            return error.to_string();
        };
        let code = fields
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let values = fields
            .iter()
            .filter(|(name, _)| name.as_str() != "message")
            .map(|(name, value)| (name.as_str(), field_text(value)))
            .collect::<Vec<_>>();
        let params = values
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        self.tf(&format!("error.{code}"), &params)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Follows the color scheme of the operating system.
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub const ALL: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

    pub fn code(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|theme| theme.code().eq_ignore_ascii_case(code.trim()))
    }

    /// Reads the theme from a `Cookie` header value. A missing cookie or an unknown theme gives
    /// the system theme.
    pub fn from_cookie_header(header: &str) -> Self {
        cookie_value(header, THEME_COOKIE)
            .and_then(Self::from_code)
            .unwrap_or_default()
    }
}

/// Returns the value of the named cookie in a `Cookie` header value.
pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim())
}

fn field_text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

fn table(locale: Locale) -> &'static Table {
    static TABLES: OnceLock<[Table; 2]> = OnceLock::new();
    let tables = TABLES.get_or_init(|| {
        [
            parse(include_str!("../locales/en.json")),
            parse(include_str!("../locales/tr.json")),
        ]
    });
    match locale {
        Locale::En => &tables[0],
        Locale::Tr => &tables[1],
    }
}

/// The tests parse both files, so an invalid file fails the test suite before a release.
/// An empty table makes every text show its key.
fn parse(source: &str) -> Table {
    serde_json::from_str(source).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;
    use std::collections::BTreeSet;

    fn source(locale: Locale) -> &'static str {
        match locale {
            Locale::En => include_str!("../locales/en.json"),
            Locale::Tr => include_str!("../locales/tr.json"),
        }
    }

    fn placeholders(text: &str) -> BTreeSet<String> {
        let pattern = Regex::new(r"\{([a-z_]+)\}").unwrap();
        pattern
            .captures_iter(text)
            .map(|capture| capture[1].to_string())
            .collect()
    }

    fn all_errors() -> Vec<Error> {
        let addr = "/ip4/127.0.0.1/tcp/80".parse().unwrap();
        let text = || "value".to_string();
        vec![
            Error::InvalidListeningAddress { addr },
            Error::InvalidServerAddress {
                addr: "/ip4/127.0.0.1/tcp/80".parse().unwrap(),
            },
            Error::InvalidSubjectName { name: text() },
            Error::InvalidVirtualHost { host: text() },
            Error::InvalidServerUrl { url: text() },
            Error::InvalidCidr { cidr: text() },
            Error::FailedToRefreshCdnRanges,
            Error::FailedToRefreshAppStore,
            Error::FailedToRefreshEngines,
            Error::TerminalUnsupported,
            Error::AppNotRunning { name: text() },
            Error::ServiceNotFound { service: text() },
            Error::InvalidFilePath { path: text() },
            Error::VolumeReadOnly { path: text() },
            Error::HostPortUnavailable { port: 5432 },
            Error::DatabaseInUse { name: text() },
            Error::BackupFailed { reason: text() },
            Error::RestoreFailed { reason: text() },
            Error::ServerDiskFull { reserve: 1024 },
            Error::PitrTargetOutOfRange { reason: text() },
            Error::PitrUnsupported { engine: text() },
            Error::BackupNotFound { id: text() },
            Error::S3NotConfigured,
            Error::S3OperationFailed { reason: text() },
            Error::ScheduledCommandNotFound {
                id: "abc".parse().unwrap(),
            },
            Error::DeploymentNotPendingApproval {
                id: "abc".parse().unwrap(),
            },
            Error::DeploymentNotActive {
                id: "abc".parse().unwrap(),
            },
            Error::NoNewRelease,
            Error::UpgradeFailed,
            Error::UpgradeRunning,
            Error::FailedToBuildDnsResolver { reason: text() },
            Error::InvalidMultiaddr { addr: text() },
            Error::InvalidHostPort { value: text() },
            Error::TransparentNotSupported { addr: text() },
            Error::PortRangeOverlap {
                addr: text(),
                other: text(),
            },
            Error::UpstreamRangeMismatch { addr: text() },
            Error::TransparentLoopbackUpstream { addr: text() },
            Error::TlsTerminationConfigMissing,
            Error::DisasterRecoveryPassphraseRequired,
            Error::DisasterRecoveryBundleRefused,
            Error::ProxyProtocolNotSupported,
            Error::ProxyProtocolTrustedMissing,
            Error::CertificateInUse {
                id: "abc".parse().unwrap(),
            },
            Error::TooManyCertificates { max: 200 },
            Error::InvalidClientCaCert {
                id: "abc".parse().unwrap(),
            },
            Error::ClientCaCertsMissing,
            Error::InvalidClientCert {
                id: "abc".parse().unwrap(),
            },
            Error::FailedToGenerateSelfSignedCertificate,
            Error::FailedToReadCertificate,
            Error::FailedToReadPrivateKey,
            Error::InvalidShortId { id: text() },
            Error::IdNotFound { id: text() },
            Error::IdAlreadyExists {
                id: "abc".parse().unwrap(),
            },
            Error::ProxyReadOnly {
                id: "abc".parse().unwrap(),
            },
            Error::AppProxyFieldLocked { field: text() },
            Error::NotHttpProxy {
                id: "abc".parse().unwrap(),
            },
            Error::CertificateReadOnly {
                id: "abc".parse().unwrap(),
            },
            Error::InvalidDiscoveryConfig { reason: text() },
            Error::InvalidContainerSpec { reason: text() },
            Error::InvalidOidcConfig { reason: text() },
            Error::PlatformDisabled,
            Error::PlatformFailed,
            Error::AppNameExists { name: text() },
            Error::AppBusy { name: text() },
            Error::AppNotDeployed { name: text() },
            Error::RollbackUnavailable {
                id: "abc".parse().unwrap(),
            },
            Error::InvalidEnrollmentToken,
            Error::AgentPortMissing,
            Error::TargetNameExists { name: text() },
            Error::TargetInUse {
                id: "abc".parse().unwrap(),
            },
            Error::TargetReadOnly {
                id: "abc".parse().unwrap(),
            },
            Error::AgentOffline {
                id: "abc".parse().unwrap(),
            },
            Error::AppTargetFixed { name: text() },
            Error::InvalidWebhookPayload { reason: text() },
            Error::InvalidGitConnection { reason: text() },
            Error::GitConnectionNameExists { name: text() },
            Error::InvalidPublicUrl { url: text() },
            Error::OauthStateInvalid,
            Error::GitConnectionNotConnected {
                id: "abc".parse().unwrap(),
            },
            Error::GithubAppNotInstalled,
            Error::GitProviderFailed { reason: text() },
            Error::GitConnectionInUse { name: text() },
            Error::PublicUrlMissing,
            Error::AcmeAccountCreationFailed,
            Error::AcmeUnsupportedChallenge { challenge: text() },
            Error::AcmeIdentifiersMissing,
            Error::AcmeInvalidIdentifier { identifier: text() },
            Error::AcmeWildcardNeedsDnsChallenge { identifier: text() },
            Error::AcmeDnsProviderRequired,
            Error::AcmeCredentialConflict,
            Error::AcmeRenewalDaysInvalid {
                min: 1,
                max: 89,
                days: 0,
            },
            Error::DnsCredentialNotFound { name: text() },
            Error::DnsCredentialInUse { name: text() },
            Error::DnsCredentialNameTaken { name: text() },
            Error::DnsCredentialNameRequired,
            Error::FailedToLoadDnsCredentials,
            Error::AcmeWebhookUrlInvalid { url: text() },
            Error::NotificationWebhookUrlInvalid { url: text() },
            Error::NotificationWebhookMissing,
            Error::NotificationFailed { reason: text() },
            Error::AcmeExecProgramNotAllowed { program: text() },
            Error::AcmeDnsProviderInvalid { field: text() },
            Error::AcmeDnsAliasInvalid { reason: text() },
            Error::Unauthorized,
            Error::McpDisabled,
            Error::McpClientUnknown { id: text() },
            Error::McpRedirectInvalid,
            Error::McpGrantInvalid,
            Error::FailedToDeleteMcpSession,
            Error::Forbidden,
            Error::FailedToCreateAccount,
            Error::FailedToLoadAccounts,
            Error::FailedToLoadAppProxySettings,
            Error::InvalidLoginCredentials,
            Error::TooManyLoginAttempts,
            Error::IpBanned { seconds: 0 },
            Error::InvalidUsername { username: text() },
            Error::PasswordRequired { username: text() },
            Error::PasswordTooShort { min: 8 },
            Error::AccountExists { username: text() },
            Error::AccountNotFound { username: text() },
            Error::CannotChangeOwnAccount,
            Error::InvalidAccountScope,
            Error::UnknownScopeProxy { id: text() },
            Error::LastAdmin,
            Error::InvalidTokenName { name: text() },
            Error::InvalidToken { name: text() },
            Error::InvalidHeaderName { name: text() },
            Error::ProtectedHeader { name: text() },
            Error::InvalidHeaderValue { value: text() },
            Error::InvalidHeaderRule { rule: text() },
            Error::InvalidMimeType { mime: text() },
            Error::DuplicateCompressionAlgorithm { algorithm: text() },
            Error::InvalidPriorityUrgency { urgency: 0 },
            Error::InvalidCacheSize,
            Error::InvalidTimeout,
            Error::ZeroDuration { name: text() },
            Error::InvalidDatagramSize,
            Error::InvalidHealthCheckPath { path: text() },
            Error::InvalidHealthCheckInterval,
            Error::AllServersDrained,
            Error::InvalidCircuitBreaker,
            Error::InvalidRetryAttempts,
            Error::InvalidHttpLimits {
                name: text(),
                min: 1,
                max: 10,
            },
            Error::InvalidDisplayTimezone { timezone: text() },
            Error::InvalidStickyCookieName { name: text() },
            Error::InvalidPathRegex { pattern: text() },
            Error::InvalidPathPrefix { prefix: text() },
            Error::InvalidRoutePath { path: text() },
            Error::InvalidRedirectRule { rule: text() },
            Error::InvalidRedirectStatus { status: 303 },
            Error::InvalidRedirectTarget { target: text() },
            Error::InvalidMirrorPercent { percent: 0 },
            Error::RouteResponseConflict,
            Error::InvalidCanonicalDomain { domain: text() },
            Error::InvalidFixedStatus { status: 418 },
            Error::InvalidMaintenanceStatus { status: 600 },
            Error::FixedBodyTooLarge { max: 4096 },
            Error::CertFieldTooLarge { max: 1024 },
            Error::InvalidErrorPageStatus { status: 418 },
            Error::ErrorPageBodyTooLarge { max: 4096 },
            Error::AccessListNameRequired,
            Error::AccessListConflict,
            Error::AccessListNotFound {
                id: "abc".parse().unwrap(),
            },
            Error::AccessListInUse {
                id: "abc".parse().unwrap(),
            },
            Error::FailedToHashPassword,
            Error::FailedToFetchLog,
            Error::FailedToSaveConfig,
            Error::FailedToInvokeRpc,
            Error::ReleaseVersionNotSet,
            Error::FailedToListNetworkInterfaces,
            Error::FailedToCreateCertificateArchive,
            Error::InvalidPasskey,
            Error::RegistryExists { server: text() },
            Error::InvalidRegistry { reason: text() },
            Error::InvalidEnvGroup { reason: text() },
            Error::InvalidProject { reason: text() },
            Error::InvalidEnvironment { reason: text() },
            Error::WebhookNotFound {
                id: "wh".parse().unwrap(),
            },
            Error::InvalidWebhook { reason: text() },
            Error::WebhookDeliveryFailed { reason: text() },
            Error::InvalidReplayRequest { reason: text() },
            Error::GrpcError { reason: text() },
            Error::InvalidBackupConfig { reason: text() },
            Error::InvalidAnomalyAlertRules { reason: text() },
            Error::InvalidAutoQuarantineConfig { reason: text() },
            Error::InvalidIpAddress { ip: text() },
            Error::RequestBodyTooLarge,
            Error::QuarantineAllowedIp { ip: text() },
            Error::InvalidGeoIpConfig { reason: text() },
            Error::GeoIpUpdateFailed { reason: text() },
            Error::GeoIpLicenseKeyRequired,
            Error::ErrorPageThemeNotFound {
                id: "theme".parse().unwrap(),
            },
            Error::InvalidErrorPageTheme { reason: text() },
            Error::ErrorPageThemeInUse {
                id: "theme".parse().unwrap(),
            },
            Error::InvalidCompressionDictionary { reason: text() },
            Error::InvalidScheduledCommand { reason: text() },
            Error::ScheduledCommandRunning {
                id: "abc".parse().unwrap(),
            },
            Error::ImageUpdateUnsupported { reason: text() },
            Error::InvalidCtConfig { reason: text() },
            Error::InvalidPrunePolicy { reason: text() },
            Error::CompressionDictionaryNotFound {
                id: "dict".parse().unwrap(),
            },
            Error::ConnectionNotFound {
                id: "conn".parse().unwrap(),
            },
            Error::CtCheckFailed { reason: text() },
            Error::CtCheckRunning,
            Error::CtEntryNotFound { id: text() },
        ]
    }

    #[test]
    fn locale_files_parse() {
        for locale in Locale::ALL {
            let parsed: Table = serde_json::from_str(source(locale)).unwrap();
            assert!(!parsed.is_empty());
            assert_eq!(table(locale), &parsed);
        }
    }

    /// A JSON object keeps only the last of two equal keys, so a second definition silently
    /// replaces the text of the first one. The locale files hold one key on each line.
    #[test]
    fn locale_files_define_each_key_once() {
        for locale in Locale::ALL {
            let mut seen = BTreeSet::new();
            for line in source(locale).lines() {
                let Some((key, _)) = line
                    .trim()
                    .strip_prefix('"')
                    .and_then(|l| l.split_once("\":"))
                else {
                    continue;
                };
                assert!(seen.insert(key), "{key} twice in {}", locale.code());
            }
        }
    }

    #[test]
    fn locales_define_the_same_keys_and_placeholders() {
        let english = table(Locale::En);
        for locale in Locale::ALL {
            let other = table(locale);
            let english_keys = english.keys().collect::<BTreeSet<_>>();
            let other_keys = other.keys().collect::<BTreeSet<_>>();
            assert_eq!(english_keys, other_keys, "keys of {}", locale.code());
            for (key, text) in english {
                assert_eq!(
                    placeholders(text),
                    placeholders(&other[key]),
                    "placeholders of {key} in {}",
                    locale.code()
                );
            }
        }
    }

    /// The OpenAPI document lists `ERROR_STATUSES` for every operation, so a client knows each
    /// status that an error can carry. A status that is missing there is missing in the document.
    #[test]
    fn every_error_status_is_listed() {
        for error in all_errors() {
            let status = error.status_code();
            assert!(
                crate::error::ERROR_STATUSES.contains(&status),
                "{status} of {error:?}"
            );
        }
    }

    #[test]
    fn every_error_has_a_message() {
        for locale in Locale::ALL {
            for error in all_errors() {
                let message = locale.error_message(&error);
                assert!(!message.starts_with("error."), "{message}");
                assert!(!message.contains('{'), "{message}");
            }
        }
        assert_eq!(
            Locale::Tr.error_message(&Error::InvalidUsername {
                username: "bob".into()
            }),
            "Geçersiz kullanıcı adı: bob"
        );
    }

    #[test]
    fn text_falls_back_to_english_and_then_to_the_key() {
        assert_eq!(Locale::Tr.t("login.title"), "Giriş Yap");
        assert_eq!(Locale::En.t("login.title"), "Sign In");
        assert_eq!(Locale::Tr.t("missing.key"), "missing.key");
        assert_eq!(
            Locale::En.tf("error.id_not_found", &[("id", "p1")]),
            "ID not found: p1"
        );
    }

    #[test]
    fn preferences_are_read_from_the_cookie_header() {
        let header = "r3v3rs3_session=abc; r3v3rs3_lang=tr; r3v3rs3_theme=dark";
        assert_eq!(Locale::from_cookie_header(header), Locale::Tr);
        assert_eq!(Theme::from_cookie_header(header), Theme::Dark);
        assert_eq!(Locale::from_cookie_header("r3v3rs3_lang=xx"), Locale::En);
        assert_eq!(Theme::from_cookie_header(""), Theme::System);
        assert_eq!(cookie_value("a=1; b = 2", "b"), None);
        assert_eq!(cookie_value("a=1;b=2", "b"), Some("2"));
    }
}
