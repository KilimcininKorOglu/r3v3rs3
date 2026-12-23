use crate::error::Error;
use crate::id::ShortId;
use serde_derive::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::net::IpAddr;
use utoipa::ToSchema;

/// What an account can change through the admin API.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Changes everything, including the settings and the accounts.
    #[default]
    Admin,
    /// Changes the proxies. Without a proxy list, also the ports, the certificates and the ACME
    /// entries.
    Editor,
    /// Reads the state and changes nothing.
    Viewer,
}

impl Role {
    pub fn is_admin(&self) -> bool {
        *self == Role::Admin
    }
}

/// The shortest password that a new account or a password change accepts.
pub const MIN_PASSWORD_LENGTH: usize = 8;

/// The longest username that an account accepts.
pub const MAX_USERNAME_LENGTH: usize = 64;

/// Validates an account username and rejects invalid characters and reserved names.
pub fn validate_username(username: &str) -> Result<(), Error> {
    let invalid_char = |c: char| c == ':' || c == '/' || c.is_control() || c.is_whitespace();
    if username.is_empty()
        || username.chars().count() > MAX_USERNAME_LENGTH
        || username.chars().any(invalid_char)
        || username.eq_ignore_ascii_case("version")
    {
        return Err(Error::InvalidUsername {
            username: username.to_string(),
        });
    }
    Ok(())
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Account {
    pub password: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<String>,

    /// The last accepted TOTP time step. Prevents token reuse within the validity window (RFC 6238).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub totp_step: u64,

    /// An account without a role is an admin.
    #[serde(default, skip_serializing_if = "Role::is_admin")]
    pub role: Role,

    /// The proxies that the account sees. `None` means every proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxies: Option<BTreeSet<ShortId>>,

    /// The Unix time in seconds of the last change of the role, the proxy list or the password. A
    /// session that started earlier is not valid.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub credentials_changed_at: u64,

    /// Registered passkeys for WebAuthn authentication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passkeys: Vec<PasskeyCredential>,

    /// Registered persistent API tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<ApiToken>,
}

/// The permission scope of an API token.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TokenScope {
    /// Read-only access to inspect state and configuration.
    #[default]
    Read,
    /// Read and write access to manage resources according to the account's role.
    Edit,
}

/// A stored API token credential of an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiToken {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    #[serde(default)]
    pub scope: TokenScope,
    #[serde(default)]
    pub created_at: u64,
}

/// Public information about an API token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiTokenInfo {
    pub id: String,
    pub name: String,
    pub scope: TokenScope,
    #[serde(default)]
    pub created_at: u64,
}

/// Request to create a new API token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreateApiTokenRequest {
    #[schema(example = "CI/CD Deployment")]
    pub name: String,
    #[serde(default)]
    pub scope: TokenScope,
}

/// Returned once when an API token is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiTokenCreated {
    pub id: String,
    pub name: String,
    pub scope: TokenScope,
    #[schema(example = "r3v_abcdef0123456789...")]
    pub token: String,
    pub created_at: u64,
}

/// A stored WebAuthn passkey credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyCredential {
    pub id: String,
    pub name: String,
    pub public_key: String,
    #[serde(default)]
    pub counter: u32,
    #[serde(default)]
    pub created_at: u64,
    /// The origin of the page that added the passkey, such as `https://panel.example.com`. A
    /// passkey of release 3.10.2 or older has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Public information about a registered passkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PasskeyInfo {
    pub id: String,
    pub name: String,
    pub created_at: u64,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The password hash and the TOTP secret are secrets.
        f.debug_struct("Account")
            .field("password", &"***")
            .field("totp", &self.totp.as_ref().map(|_| "***"))
            .field("role", &self.role)
            .field("proxies", &self.proxies)
            .field("credentials_changed_at", &self.credentials_changed_at)
            .field("passkeys", &self.passkeys)
            .field(
                "tokens",
                &self.tokens.iter().map(|t| &t.name).collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// An account without its secrets, which the admin API returns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccountInfo {
    #[schema(example = "admin")]
    pub username: String,
    pub role: Role,
    /// The proxies that the account sees. Absent means every proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    pub proxies: Option<BTreeSet<ShortId>>,
    /// Whether the account signs in with a TOTP token too.
    pub totp: bool,
    /// Registered passkeys for WebAuthn authentication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passkeys: Vec<PasskeyInfo>,
    /// Registered API tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<ApiTokenInfo>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct NewAccount {
    #[schema(example = "editor")]
    pub username: String,
    #[schema(example = "passw0rd!")]
    pub password: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    pub proxies: Option<BTreeSet<ShortId>>,
    #[serde(default)]
    pub totp: bool,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct AccountUpdate {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    pub proxies: Option<BTreeSet<ShortId>>,
    /// A new password. It also deletes the passkeys of the account. Absent keeps the password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Needed when an account changes its own password.
    #[serde(flatten)]
    pub confirmation: Reauthentication,
}

/// The result of a new account. The admin API shows the TOTP secret only once.
#[derive(Debug, Deserialize, Serialize, ToSchema)]
pub struct AccountCreated {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp_secret: Option<String>,
}

/// The account of the current admin session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub struct SessionInfo {
    #[schema(example = "admin")]
    pub username: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<String>>)]
    pub proxies: Option<BTreeSet<ShortId>>,
    /// The certificate list marks a certificate that expires within this time. Every role reads
    /// it, and only an admin reads the settings.
    #[serde(with = "crate::duration")]
    #[schema(value_type = String, example = "14days")]
    pub cert_expiry_warning: std::time::Duration,
    /// The IANA time zone that the panel renders the stored times in. An older server answers
    /// without this field, which the panel reads as UTC.
    #[serde(default)]
    #[schema(value_type = String, example = "UTC")]
    pub display_timezone: String,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct LoginRequest {
    #[schema(example = "admin")]
    pub username: String,
    #[schema(inline)]
    #[serde(flatten)]
    pub method: LoginMethod,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Deserialize, Serialize, ToSchema)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum LoginMethod {
    Password {
        #[schema(example = "passw0rd")]
        password: String,
    },
    Totp {
        #[schema(example = "234567")]
        token: String,
    },
    Passkey {
        #[schema(example = "credential-id")]
        credential_id: String,
        authenticator_data: String,
        client_data_json: String,
        signature: String,
    },
}

/// A WebAuthn challenge issued to a client.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PasskeyChallenge {
    pub challenge: String,
    pub rp_id: String,
}

/// The password and the TOTP code of the caller, which confirm a change of its own sign-in
/// methods. The type has no `Debug`, so no log holds the password.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Reauthentication {
    /// The current password of the account that sends the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_password: Option<String>,
    /// The TOTP code, when TOTP is on for the account. A code works only once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp_code: Option<String>,
}

/// Registration of a new passkey credential.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct PasskeyRegisterRequest {
    pub name: String,
    pub credential_id: String,
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_data_json: Option<String>,
    #[serde(flatten)]
    pub confirmation: Reauthentication,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoginResponse {
    Success,
    TotpRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BannedIpEntry {
    #[schema(value_type = String, example = "192.0.2.1")]
    pub ip: IpAddr,
    pub failures: u32,
    pub banned_until: u64,
    pub remaining_seconds: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_without_a_role_is_an_admin_of_every_proxy() {
        let account: Account = serde_json::from_value(serde_json::json!({
            "password": "$argon2id$hash",
        }))
        .unwrap();
        assert_eq!(account.role, Role::Admin);
        assert_eq!(account.proxies, None);
        assert_eq!(account.credentials_changed_at, 0);
        assert!(!format!("{account:?}").contains("argon2"));

        // An admin account keeps the stored form of older versions.
        assert_eq!(
            serde_json::to_value(&account).unwrap(),
            serde_json::json!({"password": "$argon2id$hash"})
        );
    }

    #[test]
    fn a_restricted_editor_keeps_its_role_and_proxies() {
        let proxy: ShortId = "a1b2c3d4e5f6a7".parse().unwrap();
        let account = Account {
            password: "$argon2id$hash".into(),
            role: Role::Editor,
            proxies: Some(BTreeSet::from([proxy])),
            credentials_changed_at: 1_700_000_000,
            ..Default::default()
        };
        let value = serde_json::to_value(&account).unwrap();
        assert_eq!(value["role"], "editor");
        let parsed: Account = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.role, Role::Editor);
        assert_eq!(parsed.proxies, Some(BTreeSet::from([proxy])));
        assert_eq!(parsed.credentials_changed_at, 1_700_000_000);
    }

    #[test]
    fn an_unknown_role_is_rejected() {
        let result = serde_json::from_value::<Account>(serde_json::json!({
            "password": "$argon2id$hash",
            "role": "owner",
        }));
        assert!(result.is_err());
    }

    #[test]
    fn api_token_round_trip_and_scope() {
        let token = ApiToken {
            id: "tok1".into(),
            name: "Deploy Key".into(),
            token_hash: "abcdef0123456789".into(),
            scope: TokenScope::Edit,
            created_at: 1_700_000_000,
        };
        let val = serde_json::to_value(&token).unwrap();
        assert_eq!(val["scope"], "edit");
        let parsed: ApiToken = serde_json::from_value(val).unwrap();
        assert_eq!(parsed, token);

        let read_token: ApiToken = serde_json::from_value(serde_json::json!({
            "id": "tok2",
            "name": "Read Key",
            "token_hash": "hash2",
            "scope": "read",
        }))
        .unwrap();
        assert_eq!(read_token.scope, TokenScope::Read);
        assert_eq!(read_token.created_at, 0);
    }
}
