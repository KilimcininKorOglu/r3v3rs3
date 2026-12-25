//! Certificate Transparency (CT) log monitor and rogue certificate detection models.

use crate::error::Error;
use serde_derive::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use utoipa::{IntoParams, ToSchema};

/// The alert/investigation status of a Certificate Transparency log entry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CtAlertStatus {
    #[default]
    Investigating,
    Dismissed,
    ConfirmedRogue,
}

/// A Certificate Transparency log record discovered for a monitored domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CtLogEntry {
    /// Unique identifier (e.g. crt.sh ID or fingerprint).
    pub id: String,
    /// The domain queried or matched.
    pub domain: String,
    /// Distinguished name of the issuing CA.
    pub issuer_name: String,
    /// Common name (CN) on the certificate.
    pub common_name: String,
    /// Subject Alternative Names (SANs) on the certificate.
    #[serde(default)]
    pub san: Vec<String>,
    /// Serial number of the certificate in hex format.
    pub serial_number: String,
    /// Unix timestamp when logged into CT (if known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logged_at: Option<i64>,
    /// Unix timestamp when certificate validity begins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    /// Unix timestamp when certificate validity expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<i64>,
    /// Whether this entry is flagged as suspicious or rogue.
    pub is_rogue: bool,
    /// Reason explaining why the certificate was flagged as rogue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rogue_reason: Option<String>,
    /// Current alert resolution status.
    pub status: CtAlertStatus,
}

/// Configuration for the background Certificate Transparency log monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CtMonitorConfig {
    /// Whether the background CT log monitor is active.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Periodic check interval in seconds (default: 21600 = 6 hours, min: 300).
    #[serde(default = "default_interval")]
    pub check_interval_secs: u64,
    /// Explicit list of domains to monitor in CT logs.
    #[serde(default)]
    pub monitored_domains: Vec<String>,
    /// Automatically discover domains from server certificates and ACME orders.
    #[serde(default = "default_true")]
    pub auto_discover_domains: bool,
    /// Allowed or trusted CA issuer substrings (e.g. "Let's Encrypt", "DigiCert", "Google Trust Services").
    #[serde(default = "default_allowed_issuers")]
    pub allowed_issuers: Vec<String>,
    /// Whether to flag certificates from unknown/unauthorized CAs as rogue.
    #[serde(default = "default_true")]
    pub alert_on_unknown_issuer: bool,
    /// Custom CT API template (e.g. "https://crt.sh/?q={domain}&output=json").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ct_api_url: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_interval() -> u64 {
    21600
}

/// Predefined list of commonly trusted public CAs.
pub fn default_allowed_issuers() -> Vec<String> {
    vec![
        "Let's Encrypt".to_string(),
        "Google Trust Services".to_string(),
        "DigiCert".to_string(),
        "Sectigo".to_string(),
        "ZeroSSL".to_string(),
        "Cloudflare".to_string(),
    ]
}

impl Default for CtMonitorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_secs: default_interval(),
            monitored_domains: Vec::new(),
            auto_discover_domains: true,
            allowed_issuers: default_allowed_issuers(),
            alert_on_unknown_issuer: true,
            ct_api_url: None,
        }
    }
}

impl CtMonitorConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(ref template) = self.ct_api_url {
            validate_ct_api_url(template)?;
        }
        self.monitored_domains
            .iter()
            .try_for_each(|domain| ensure_dns_name(domain))
    }
}

/// Whether a domain of the CT monitor is a DNS name. An IP address, a name with a port or a path,
/// and an empty value are none. The first label may be the wildcard `*` or `%` of a CT log query.
pub fn is_dns_name(domain: &str) -> bool {
    let name = domain.trim();
    let name = name
        .strip_prefix("*.")
        .or_else(|| name.strip_prefix("%."))
        .unwrap_or(name);
    match url::Host::parse(name) {
        Ok(url::Host::Domain(name)) => name.split('.').all(is_dns_label),
        _ => false,
    }
}

/// Whether a label holds only letters, digits and hyphens (RFC 1123 section 2.1).
fn is_dns_label(label: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-';
    !label.is_empty() && label.len() <= 63 && label.chars().all(allowed)
}

fn ensure_dns_name(domain: &str) -> Result<(), Error> {
    if is_dns_name(domain) {
        return Ok(());
    }
    Err(Error::InvalidCtConfig {
        reason: "a monitored domain must be a DNS name".to_string(),
    })
}

/// Validates a custom Certificate Transparency API URL template.
///
/// Ensures the template contains `{domain}`, uses the HTTPS scheme, and does not target
/// loopback, RFC 1918 private subnets, link-local addresses, or cloud metadata endpoints.
pub fn validate_ct_api_url(template: &str) -> Result<(), Error> {
    let trimmed = template.trim();
    if !trimmed.contains("{domain}") {
        return Err(Error::InvalidCtConfig {
            reason: "CT API URL template must contain '{domain}' placeholder".to_string(),
        });
    }
    let sample = trimmed.replace("{domain}", "example.com");
    let parsed = url::Url::parse(&sample).map_err(|err| Error::InvalidCtConfig {
        reason: format!("invalid CT API URL template: {err}"),
    })?;

    if is_local_ct_allowed() {
        return Ok(());
    }
    validate_public_https_target(&parsed)
}

/// The address of the CT log query for one domain. The domain is a value of the settings or of a
/// check request, so it must be a DNS name, and it is encoded as one value that cannot add a
/// parameter or a path. The address that results is checked again, because a template such as
/// `https://{domain}/` turns the domain into the host.
pub fn ct_query_url(template: &str, domain: &str) -> Result<url::Url, Error> {
    validate_ct_api_url(template)?;
    ensure_dns_name(domain)?;
    let encoded: String = url::form_urlencoded::byte_serialize(domain.as_bytes()).collect();
    let address = template.trim().replace("{domain}", &encoded);
    let parsed = url::Url::parse(&address).map_err(|err| Error::InvalidCtConfig {
        reason: format!("invalid CT API URL: {err}"),
    })?;
    if !is_local_ct_allowed() {
        validate_public_https_target(&parsed)?;
    }
    Ok(parsed)
}

/// Set by the integration tests, which serve the CT API from a local mock server.
#[cfg(feature = "test-util")]
static ALLOW_LOCAL_CT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets the CT API URL point at a local mock server. Only the `test-util` feature, a
/// dev-dependency feature, compiles it, so a release build has no switch for the SSRF check.
#[cfg(feature = "test-util")]
pub fn allow_local_ct_urls_for_tests() {
    ALLOW_LOCAL_CT.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-util")]
fn is_local_ct_allowed() -> bool {
    ALLOW_LOCAL_CT.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(feature = "test-util"))]
fn is_local_ct_allowed() -> bool {
    false
}

fn validate_public_https_target(parsed: &url::Url) -> Result<(), Error> {
    if parsed.scheme() != "https" {
        return Err(Error::InvalidCtConfig {
            reason: "CT API URL must use https scheme".to_string(),
        });
    }
    let host = parsed.host().ok_or_else(|| Error::InvalidCtConfig {
        reason: "CT API URL must have a host".to_string(),
    })?;
    if crate::webhook::is_restricted_host(&host) {
        return Err(Error::InvalidCtConfig {
            reason: "CT API URL cannot target private, loopback, or restricted addresses"
                .to_string(),
        });
    }
    Ok(())
}

/// Overall runtime status of the Certificate Transparency monitor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CtMonitorStatus {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_at: Option<i64>,
    pub monitored_domains: Vec<String>,
    pub total_entries_count: usize,
    pub active_rogue_alerts_count: usize,
    pub last_check_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Request body for updating CT monitor configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateCtConfigRequest {
    pub config: CtMonitorConfig,
}

/// Query parameters for triggering an immediate CT log check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
pub struct CheckCtQuery {
    pub domain: Option<String>,
}

/// Request body for dismissing or resolving a rogue certificate alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DismissCtAlertRequest {
    pub id: String,
    pub status: Option<CtAlertStatus>,
}

/// Query parameters for listing CT log entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
pub struct CtEntriesQuery {
    pub domain: Option<String>,
    pub rogue_only: Option<bool>,
    pub limit: Option<usize>,
}

fn dn_attribute_matches(val: &str, pattern: &str) -> bool {
    let val_trimmed = val.trim();
    let pat_trimmed = pattern.trim();
    if val_trimmed.eq_ignore_ascii_case(pat_trimmed) {
        return true;
    }
    let val_lower = val_trimmed.to_lowercase();
    let pat_lower = pat_trimmed.to_lowercase();
    if let Some(rest) = val_lower.strip_prefix(&pat_lower)
        && rest.starts_with(|c: char| c.is_whitespace() || c == ',' || c == '.' || c == '-')
    {
        return true;
    }
    false
}

fn issuer_matches_pattern(issuer: &str, pattern: &str) -> bool {
    let pat_parts: Vec<&str> = pattern.splitn(2, '=').collect();
    for part in issuer.split([',', '/']) {
        let attr: Vec<&str> = part.splitn(2, '=').collect();
        if attr.len() == 2 {
            let attr_key = attr[0].trim();
            let attr_val = attr[1].trim();
            if pat_parts.len() == 2 {
                if attr_key.eq_ignore_ascii_case(pat_parts[0].trim())
                    && dn_attribute_matches(attr_val, pat_parts[1].trim())
                {
                    return true;
                }
            } else if dn_attribute_matches(attr_val, pattern) {
                return true;
            }
        }
    }
    dn_attribute_matches(issuer, pattern)
}

/// Checks whether an issuer matches any of the allowed CA issuer patterns using structured DN attributes.
pub fn is_issuer_allowed(issuer: &str, allowed_issuers: &[String]) -> bool {
    allowed_issuers.iter().any(|allowed| {
        let pattern = allowed.trim();
        !pattern.is_empty() && issuer_matches_pattern(issuer, pattern)
    })
}

/// Parses an ISO 8601 or RFC 3339 UTC timestamp string into Unix timestamp seconds.
pub fn parse_ct_timestamp(s: &str) -> Option<i64> {
    let clean = s.trim();
    if clean.is_empty() {
        return None;
    }
    if let Ok(odt) = OffsetDateTime::parse(clean, &Rfc3339) {
        return Some(odt.unix_timestamp());
    }
    let mut normalized = clean.replace(' ', "T");
    // The text comes from the CT API, so byte 10 can be inside a multi-byte character.
    let after_date = normalized.get(10..).unwrap_or_default();
    if !after_date.ends_with('Z') && !after_date.contains('+') && !after_date.contains('-') {
        normalized.push('Z');
    }
    OffsetDateTime::parse(&normalized, &Rfc3339)
        .ok()
        .map(|odt| odt.unix_timestamp())
}

/// Parses a crt.sh JSON item into a `CtLogEntry`.
pub fn parse_crt_sh_entry(
    value: &serde_json::Value,
    domain: &str,
    allowed_issuers: &[String],
    alert_on_unknown: bool,
) -> Option<CtLogEntry> {
    let id_val = value.get("id")?;
    let id = match id_val {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        _ => return None,
    };
    let issuer_name = value
        .get("issuer_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let common_name = value
        .get("common_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let name_value = value
        .get("name_value")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let serial_number = value
        .get("serial_number")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let san: Vec<String> = name_value
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    let logged_at = value
        .get("entry_timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_ct_timestamp);
    let not_before = value
        .get("not_before")
        .and_then(|v| v.as_str())
        .and_then(parse_ct_timestamp);
    let not_after = value
        .get("not_after")
        .and_then(|v| v.as_str())
        .and_then(parse_ct_timestamp);

    let allowed = is_issuer_allowed(&issuer_name, allowed_issuers);
    let is_rogue = alert_on_unknown && !allowed && !issuer_name.is_empty();
    let rogue_reason = if is_rogue {
        Some(format!(
            "Untrusted or unauthorized CA issuer: {issuer_name}"
        ))
    } else {
        None
    };

    Some(CtLogEntry {
        id,
        domain: domain.to_string(),
        issuer_name,
        common_name,
        san,
        serial_number,
        logged_at,
        not_before,
        not_after,
        is_rogue,
        rogue_reason,
        status: CtAlertStatus::Investigating,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_issuer_allowed() {
        let allowed = vec![
            "Let's Encrypt".to_string(),
            "Google Trust Services".to_string(),
        ];
        assert!(is_issuer_allowed("C=US, O=Let's Encrypt, CN=R3", &allowed));
        assert!(is_issuer_allowed("O=google trust services", &allowed));
        assert!(!is_issuer_allowed("C=CN, O=Suspicious Authority", &allowed));
        assert!(!is_issuer_allowed(
            "C=US, O=Untrusted Authority - Fake Let's Encrypt, CN=R3",
            &allowed
        ));
    }

    /// A CT API is an outside server: a timestamp that is no RFC 3339 time must read as no time,
    /// also when it holds multi-byte characters, and must not stop the monitor with a panic.
    #[test]
    fn a_hostile_ct_timestamp_reads_as_no_time() {
        for text in [
            "aéééééé",
            "2024-01-0é1T00:00:00",
            "2024-01-01é00:00:00",
            "😀😀😀",
            "not a timestamp",
        ] {
            assert_eq!(parse_ct_timestamp(text), None, "{text}");
        }
    }

    #[test]
    fn test_parse_ct_timestamp() {
        let ts = parse_ct_timestamp("2024-01-01T00:00:00").unwrap();
        assert_eq!(ts, 1704067200);

        let ts_fract = parse_ct_timestamp("2024-01-01T00:00:00.123Z").unwrap();
        assert_eq!(ts_fract, 1704067200);

        let ts_space = parse_ct_timestamp("2024-01-01 00:00:00").unwrap();
        assert_eq!(ts_space, 1704067200);
    }

    #[test]
    fn test_parse_crt_sh_entry() {
        let json = serde_json::json!({
            "id": 123456,
            "issuer_name": "C=US, O=Let's Encrypt, CN=R3",
            "common_name": "example.com",
            "name_value": "example.com\nwww.example.com",
            "serial_number": "03deadbeef",
            "entry_timestamp": "2024-01-01T00:00:00",
            "not_before": "2024-01-01T00:00:00",
            "not_after": "2024-04-01T00:00:00"
        });
        let allowed = default_allowed_issuers();
        let entry = parse_crt_sh_entry(&json, "example.com", &allowed, true).unwrap();
        assert_eq!(entry.id, "123456");
        assert_eq!(entry.domain, "example.com");
        assert_eq!(entry.san.len(), 2);
        assert!(!entry.is_rogue);

        let rogue_json = serde_json::json!({
            "id": 999999,
            "issuer_name": "C=RU, O=Rogue CA, CN=Fake Root",
            "common_name": "example.com",
            "name_value": "example.com",
            "serial_number": "04badc0de"
        });
        let rogue_entry = parse_crt_sh_entry(&rogue_json, "example.com", &allowed, true).unwrap();
        assert!(rogue_entry.is_rogue);
        assert!(
            rogue_entry
                .rogue_reason
                .unwrap()
                .contains("Untrusted or unauthorized CA")
        );
    }

    #[test]
    fn test_validate_ct_api_url_blocks_ssrf() {
        // Valid HTTPS template with {domain}
        assert!(validate_ct_api_url("https://crt.sh/?q={domain}&output=json").is_ok());

        // Missing {domain}
        assert!(validate_ct_api_url("https://crt.sh/?q=all").is_err());

        // Plain HTTP
        assert!(validate_ct_api_url("http://crt.sh/?q={domain}").is_err());

        // Loopback addresses
        assert!(validate_ct_api_url("https://127.0.0.1:8443/?q={domain}").is_err());
        assert!(validate_ct_api_url("https://localhost:8443/?q={domain}").is_err());
        assert!(validate_ct_api_url("https://[::1]:8443/?q={domain}").is_err());

        // Private RFC 1918 subnets
        assert!(validate_ct_api_url("https://10.0.0.1/?q={domain}").is_err());
        assert!(validate_ct_api_url("https://192.168.1.5/?q={domain}").is_err());
        assert!(validate_ct_api_url("https://172.16.0.1/?q={domain}").is_err());

        // Cloud metadata & link-local
        assert!(validate_ct_api_url("https://169.254.169.254/latest/{domain}").is_err());

        // Blocked internal suffixes
        assert!(validate_ct_api_url("https://internal.corp/?q={domain}").is_err());
        assert!(validate_ct_api_url("https://host.local/?q={domain}").is_err());
    }

    /// The attack: an account with Edit permission names a monitored domain that changes the
    /// query, or a template that makes the domain the host of the request.
    /// Source: OWASP Server-Side Request Forgery Prevention and RFC 3986 section 2.2.
    #[test]
    fn a_monitored_domain_cannot_change_the_address_of_the_query() {
        let template = "https://crt.sh/?q={domain}&output=json";
        let plain = ct_query_url(template, "example.com").unwrap();
        assert_eq!(plain.as_str(), "https://crt.sh/?q=example.com&output=json");

        // The wildcard of a CT log query is one encoded value of the query.
        let wildcard = ct_query_url(template, "%.example.com").unwrap();
        let pairs: Vec<(String, String)> = wildcard.query_pairs().into_owned().collect();
        let expected =
            [("q", "%.example.com"), ("output", "json")].map(|(k, v)| (k.into(), v.into()));
        assert_eq!(pairs, expected);

        for internal in ["10.0.0.1", "127.0.0.1", "169.254.169.254", "localhost"] {
            let refused = ct_query_url("https://{domain}/?output=json", internal);
            assert!(refused.is_err(), "{internal}");
        }
    }

    /// The attack: the domain of a check request or of the settings is no DNS name but an address
    /// with a port, a path or a second parameter, which a template can turn into the host or the
    /// query of the request. Source: OWASP Server-Side Request Forgery Prevention (validate the
    /// input as the type it must have) and RFC 1123 section 2.1 for the form of a host name.
    #[test]
    fn a_ct_domain_must_be_a_dns_name() {
        let template = "https://crt.sh/?q={domain}&output=json";
        let config = |domain: &str| CtMonitorConfig {
            monitored_domains: vec![domain.to_string()],
            ..Default::default()
        };
        for name in ["example.com", "*.example.com", "xn--bcher-kva.example"] {
            assert!(ct_query_url(template, name).is_ok(), "{name}");
            assert!(config(name).validate().is_ok(), "{name}");
        }
        for hostile in [
            "127.0.0.1",
            "127.0.0.1:8443",
            "0x7f.1",
            "%31%32%37.0.0.1",
            "[::1]",
            "example.com:8443",
            "example.com/path",
            "example.com&output=html#x/../y",
            "example.com&output=html",
            "example.com;x",
            "exa_mple.com",
            "example..com",
            "a b.example",
            "",
        ] {
            assert!(ct_query_url(template, hostile).is_err(), "{hostile}");
            assert!(config(hostile).validate().is_err(), "{hostile}");
        }
    }

    /// The process environment of a server is no switch for the SSRF check: an environment
    /// variable that a deployment sets must not let the CT URL reach loopback or private hosts.
    #[test]
    fn an_environment_variable_does_not_turn_off_the_ssrf_check() {
        // SAFETY: only the standard library, which locks the environment, reads it in the tests of
        // this crate. No dependency calls the C getenv.
        unsafe { std::env::set_var("R3V3RS3_TEST_ALLOW_LOCAL_CT", "1") };
        let loopback = validate_ct_api_url("https://127.0.0.1:8443/?q={domain}");
        let private = validate_ct_api_url("https://10.0.0.1/?q={domain}");
        // SAFETY: as above.
        unsafe { std::env::remove_var("R3V3RS3_TEST_ALLOW_LOCAL_CT") };
        assert!(loopback.is_err());
        assert!(private.is_err());
    }
}
