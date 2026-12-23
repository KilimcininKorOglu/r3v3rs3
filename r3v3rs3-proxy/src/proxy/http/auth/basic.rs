use crate::proxy::http::error::ProxyError;
use argon2::{Argon2, PasswordHasher, PasswordVerifier, password_hash::phc::PasswordHash};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyper::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use once_cell::sync::Lazy;
use r3v3rs3_api::client_ip::canonical_client_ip;
use r3v3rs3_api::policy::BasicAuth;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Read,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tracing::error;

const DEFAULT_REALM: &str = "r3v3rs3";

/// Maximum number of verified credentials kept in memory for each authenticator.
const MAX_VERIFIED_CREDENTIALS: usize = 1024;
const MAX_BASIC_ATTEMPTS: u32 = 10;
const BASIC_ATTEMPTS_RESET: Duration = Duration::from_secs(60);

/// Maximum size of a basic auth user file. A larger file is refused, so a `user_file` pointed at an
/// endless device such as `/dev/zero` cannot exhaust memory.
const MAX_USER_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Hash that the password of an unknown user is verified against, so the response time does not
/// reveal which usernames exist.
static UNKNOWN_USER_HASH: Lazy<Option<String>> =
    Lazy::new(|| match Argon2::default().hash_password(b"") {
        Ok(hash) => Some(hash.to_string()),
        Err(err) => {
            error!(%err, "failed to hash the unknown user password");
            None
        }
    });

#[derive(Clone, Debug, PartialEq, Eq)]
enum StoredPassword {
    Argon2(String),
    Plain(String),
}

#[derive(Clone, Debug)]
struct ClientAttempts {
    failures: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
}

#[derive(Default)]
struct FileUsers {
    last_modified: Option<std::time::SystemTime>,
    users: HashMap<String, StoredPassword>,
}

/// A basic auth user file: the server configuration directory and the validated relative path. The
/// path is resolved on every read, so a file created later is picked up and the confinement to the
/// configuration directory is rechecked each time.
#[derive(Debug)]
struct UserFile {
    base: PathBuf,
    relative: PathBuf,
}

impl UserFile {
    /// Resolves the user file inside the configuration directory. Returns the canonical path only
    /// when it stays inside the configuration directory and is a regular file. The path is never
    /// resolved against the process working directory.
    fn resolve(&self) -> Option<PathBuf> {
        let base = std::fs::canonicalize(&self.base).ok()?;
        let candidate = std::fs::canonicalize(base.join(&self.relative)).ok()?;
        if !candidate.starts_with(&base) {
            return None;
        }
        std::fs::metadata(&candidate)
            .ok()
            .filter(|meta| meta.is_file())
            .map(|_| candidate)
    }
}

/// HTTP Basic authentication (RFC 7617) with argon2 password hashes or user file.
pub struct BasicAuthenticator {
    /// Password hash of each username defined in configuration.
    users: HashMap<String, StoredPassword>,
    user_file: Option<UserFile>,
    file_users: Mutex<FileUsers>,
    challenge: HeaderValue,
    /// SHA-256 digests of credentials that passed verification.
    verified: Mutex<HashSet<[u8; 32]>>,
    attempts: Mutex<HashMap<IpAddr, ClientAttempts>>,
}

impl fmt::Debug for BasicAuthenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BasicAuthenticator")
            .field("users", &self.users.keys())
            .field("user_file", &self.user_file)
            .field("challenge", &self.challenge)
            .finish_non_exhaustive()
    }
}

fn parse_user_line(line: &str) -> Option<(String, StoredPassword)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (username, secret) = line.split_once(':')?;
    let username = username.trim();
    let secret = secret.trim();
    if username.is_empty() || secret.is_empty() {
        return None;
    }
    let password = if secret.starts_with("$argon2") {
        StoredPassword::Argon2(secret.to_string())
    } else {
        StoredPassword::Plain(secret.strip_prefix("{PLAIN}").unwrap_or(secret).to_string())
    };
    Some((username.to_string(), password))
}

fn parse_user_file(content: &str) -> HashMap<String, StoredPassword> {
    content.lines().filter_map(parse_user_line).collect()
}

/// Reads the user file resolved inside the configuration directory. Returns its modification time
/// and the parsed users, or `None` when the path is missing, escapes the directory, is not a
/// regular file, or exceeds the size limit.
fn read_user_file(
    file: &UserFile,
) -> Option<(
    Option<std::time::SystemTime>,
    HashMap<String, StoredPassword>,
)> {
    let path = file.resolve()?;
    let modified = std::fs::metadata(&path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let content = read_bounded(&path)?;
    Some((modified, parse_user_file(&content)))
}

/// Reads a file into a string, refusing one larger than `MAX_USER_FILE_BYTES`.
fn read_bounded(path: &Path) -> Option<String> {
    let mut content = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_USER_FILE_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if content.len() as u64 > MAX_USER_FILE_BYTES {
        error!(path = ?path, "basic auth user_file exceeds the size limit; ignoring it");
        return None;
    }
    Some(content)
}

/// Validates and resolves the configured `user_file`. An invalid or unsafe path is rejected with a
/// log line and leaves no file users.
fn build_user_file(config_dir: &Path, user_file: Option<String>) -> (Option<UserFile>, FileUsers) {
    let Some(path) = user_file else {
        return (None, FileUsers::default());
    };
    if r3v3rs3_api::policy::validate_user_file_path(&path).is_err() {
        error!(path = %path, "rejecting basic auth user_file with invalid or unsafe path");
        return (None, FileUsers::default());
    }
    let file = UserFile {
        base: config_dir.to_path_buf(),
        relative: PathBuf::from(path),
    };
    let mut users = FileUsers::default();
    if let Some((modified, parsed)) = read_user_file(&file) {
        users.last_modified = modified;
        users.users = parsed;
    }
    (Some(file), users)
}

impl BasicAuthenticator {
    pub fn new(config: BasicAuth, config_dir: &Path) -> Self {
        let users = config
            .users
            .into_iter()
            .filter(|user| match PasswordHash::new(&user.password_hash) {
                Ok(_) => true,
                Err(err) => {
                    error!(username = %user.username, %err, "ignoring basic auth user with an invalid password hash");
                    false
                }
            })
            .map(|user| (user.username, StoredPassword::Argon2(user.password_hash)))
            .collect();
        let (user_file, file_users) = build_user_file(config_dir, config.user_file);
        Self {
            users,
            user_file,
            file_users: Mutex::new(file_users),
            challenge: challenge(&config.realm),
            verified: Mutex::new(HashSet::new()),
            attempts: Mutex::new(HashMap::new()),
        }
    }

    fn check_blocked(&self, client_ip: &IpAddr, now: Instant) -> Result<(), ProxyError> {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        attempts.retain(|_, a| {
            a.blocked_until.map_or_else(
                || now.duration_since(a.window_start) < BASIC_ATTEMPTS_RESET,
                |until| until > now,
            )
        });
        if let Some(attempt) = attempts.get(client_ip)
            && let Some(blocked_until) = attempt.blocked_until
            && blocked_until > now
        {
            let retry_after = blocked_until.duration_since(now);
            return Err(ProxyError::TooManyRequests { retry_after });
        }
        Ok(())
    }

    fn record_failure(&self, client_ip: IpAddr, now: Instant) {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        let attempt = attempts.entry(client_ip).or_insert(ClientAttempts {
            failures: 0,
            window_start: now,
            blocked_until: None,
        });
        if now.duration_since(attempt.window_start) >= BASIC_ATTEMPTS_RESET {
            attempt.failures = 1;
            attempt.window_start = now;
            attempt.blocked_until = None;
        } else {
            attempt.failures = attempt.failures.saturating_add(1);
            if attempt.failures >= MAX_BASIC_ATTEMPTS {
                attempt.blocked_until = Some(now + BASIC_ATTEMPTS_RESET);
            }
        }
    }

    fn record_success(&self, client_ip: &IpAddr) {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        attempts.remove(client_ip);
    }

    pub async fn authorize(
        &self,
        headers: &mut HeaderMap,
        client_ip: IpAddr,
    ) -> Result<(), ProxyError> {
        let client_ip = canonical_client_ip(client_ip);
        let now = Instant::now();
        self.check_blocked(&client_ip, now)?;
        let Some((username, password)) = headers.get(AUTHORIZATION).and_then(parse_credentials)
        else {
            return Err(self.unauthorized());
        };
        if !self.verify(&username, password).await? {
            self.record_failure(client_ip, now);
            return Err(self.unauthorized());
        }
        self.record_success(&client_ip);
        headers.remove(AUTHORIZATION);
        Ok(())
    }

    fn unauthorized(&self) -> ProxyError {
        ProxyError::Unauthorized {
            challenge: self.challenge.clone(),
        }
    }

    fn get_user(&self, username: &str) -> Option<StoredPassword> {
        if let Some(user) = self.users.get(username) {
            return Some(user.clone());
        }
        let file = self.user_file.as_ref()?;
        self.reload_file_if_modified(file);
        let state = self
            .file_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.users.get(username).cloned()
    }

    fn reload_file_if_modified(&self, file: &UserFile) {
        let Some(path) = file.resolve() else {
            return;
        };
        let modified = std::fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        {
            let state = self
                .file_users
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.last_modified == modified && !state.users.is_empty() {
                return;
            }
        }
        let Some(content) = read_bounded(&path) else {
            return;
        };
        let mut state = self
            .file_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.last_modified = modified;
        state.users = parse_user_file(&content);
        self.lock_verified().clear();
    }

    async fn verify(&self, username: &str, password: String) -> Result<bool, ProxyError> {
        let Some(stored) = self.get_user(username) else {
            if let Some(hash) = UNKNOWN_USER_HASH.as_ref() {
                verify_password(hash.clone(), password).await?;
            }
            return Ok(false);
        };
        let digest = credential_digest(&stored, &password);
        if self.lock_verified().contains(&digest) {
            return Ok(true);
        }
        let valid = match stored {
            StoredPassword::Argon2(hash) => verify_password(hash, password).await?,
            StoredPassword::Plain(plain) => bool::from(plain.as_bytes().ct_eq(password.as_bytes())),
        };
        if valid {
            self.store_verified(digest);
        }
        Ok(valid)
    }

    fn store_verified(&self, digest: [u8; 32]) {
        let mut verified = self.lock_verified();
        if verified.len() >= MAX_VERIFIED_CREDENTIALS {
            verified.clear();
        }
        verified.insert(digest);
    }

    fn lock_verified(&self) -> std::sync::MutexGuard<'_, HashSet<[u8; 32]>> {
        self.verified.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Builds the `WWW-Authenticate` value. Control characters are removed from the realm and quotes
/// are escaped, so the value is always a valid header.
fn challenge(realm: &str) -> HeaderValue {
    let realm = if realm.is_empty() {
        DEFAULT_REALM
    } else {
        realm
    };
    let realm = realm
        .chars()
        .filter(|c| !c.is_control())
        .fold(String::new(), |mut quoted, c| {
            if c == '"' || c == '\\' {
                quoted.push('\\');
            }
            quoted.push(c);
            quoted
        });
    let value = format!("Basic realm=\"{realm}\", charset=\"UTF-8\"");
    HeaderValue::from_bytes(value.as_bytes()).unwrap_or_else(|err| {
        error!(%err, "invalid basic auth realm");
        HeaderValue::from_static("Basic realm=\"r3v3rs3\", charset=\"UTF-8\"")
    })
}

/// Returns the username and password of a `Basic` authorization header.
fn parse_credentials(value: &HeaderValue) -> Option<(String, String)> {
    let (scheme, token) = value.to_str().ok()?.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(token.trim()).ok()?).ok()?;
    let (username, password) = decoded.split_once(':')?;
    Some((username.to_owned(), password.to_owned()))
}

fn credential_digest(secret: &StoredPassword, password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match secret {
        StoredPassword::Argon2(hash) => {
            hasher.update(b"argon2:");
            hasher.update(hash.as_bytes());
        }
        StoredPassword::Plain(plain) => {
            hasher.update(b"plain:");
            hasher.update(plain.as_bytes());
        }
    }
    hasher.update([0]);
    hasher.update(password.as_bytes());
    hasher.finalize().into()
}

/// Verifies the password on a blocking thread, bounded by PASSWORD_HASH_SEMAPHORE.
async fn verify_password(hash: String, password: String) -> Result<bool, ProxyError> {
    let _permit = match tokio::time::timeout(
        super::HASH_PERMIT_TIMEOUT,
        super::PASSWORD_HASH_SEMAPHORE.acquire(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        _ => return Err(ProxyError::TooManyConcurrentRequests),
    };
    let ok = tokio::task::spawn_blocking(move || {
        Argon2::default()
            .verify_password(password.as_bytes(), hash.as_str())
            .is_ok()
    })
    .await
    .unwrap_or_else(|err| {
        error!(%err, "password verification task failed");
        false
    });
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use r3v3rs3_api::policy::BasicAuthUser;

    /// Creates a unique temporary configuration directory for a test.
    fn temp_config_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("r3-basic-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn authenticator(realm: &str) -> BasicAuthenticator {
        let hash = Argon2::default()
            .hash_password(b"s3cr:et")
            .unwrap()
            .to_string();
        BasicAuthenticator::new(
            BasicAuth {
                realm: realm.into(),
                users: vec![
                    BasicAuthUser {
                        username: "alice".into(),
                        password: String::new(),
                        password_hash: hash,
                        password_set: false,
                    },
                    BasicAuthUser {
                        username: "broken".into(),
                        password: String::new(),
                        password_hash: "not-a-hash".into(),
                        password_set: false,
                    },
                ],
                user_file: None,
            },
            Path::new("."),
        )
    }

    fn basic(credentials: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let value = format!("Basic {}", STANDARD.encode(credentials));
        headers.insert(AUTHORIZATION, value.parse().unwrap());
        headers
    }

    #[test]
    fn parse_credentials_accepts_basic_scheme_only() {
        let header = |value: &str| HeaderValue::from_str(value).unwrap();
        assert_eq!(
            parse_credentials(&header("basic YWxpY2U6czNjcjpldA==")),
            Some(("alice".into(), "s3cr:et".into()))
        );
        assert_eq!(
            parse_credentials(&header("Bearer YWxpY2U6czNjcjpldA==")),
            None
        );
        assert_eq!(parse_credentials(&header("Basic not base64!")), None);
        assert_eq!(parse_credentials(&header("Basic YWxpY2U=")), None);
    }

    #[test]
    fn challenge_escapes_the_realm() {
        assert_eq!(challenge(""), "Basic realm=\"r3v3rs3\", charset=\"UTF-8\"");
        assert_eq!(
            challenge("St\"aff\\\nZone"),
            "Basic realm=\"St\\\"aff\\\\Zone\", charset=\"UTF-8\""
        );
    }

    #[tokio::test]
    async fn authorize_checks_the_password_and_removes_the_header() {
        let auth = authenticator("Staff");
        let client_ip = IpAddr::from([127, 0, 0, 1]);
        assert!(auth.users.contains_key("alice"));
        assert!(!auth.users.contains_key("broken"));

        let mut headers = basic("alice:s3cr:et");
        assert!(auth.authorize(&mut headers, client_ip).await.is_ok());
        assert!(headers.get(AUTHORIZATION).is_none());
        assert_eq!(auth.lock_verified().len(), 1);

        let mut headers = basic("alice:s3cr:et");
        assert!(auth.authorize(&mut headers, client_ip).await.is_ok());

        for credentials in ["alice:wrong", "bob:s3cr:et", "broken:"] {
            let mut headers = basic(credentials);
            let err = auth.authorize(&mut headers, client_ip).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized { .. }));
            assert!(headers.get(AUTHORIZATION).is_some());
        }
        let err = auth
            .authorize(&mut HeaderMap::new(), client_ip)
            .await
            .unwrap_err();
        let ProxyError::Unauthorized { challenge } = err else {
            panic!("expected unauthorized");
        };
        assert_eq!(challenge, "Basic realm=\"Staff\", charset=\"UTF-8\"");
        assert_eq!(auth.lock_verified().len(), 1);
    }

    fn file_authenticator(config_dir: &Path, relative: &str) -> BasicAuthenticator {
        BasicAuthenticator::new(
            BasicAuth {
                realm: "FileRealm".into(),
                users: vec![],
                user_file: Some(relative.into()),
            },
            config_dir,
        )
    }

    #[tokio::test]
    async fn loads_a_user_file_inside_the_config_directory() {
        let config_dir = temp_config_dir("inside");
        let hash = Argon2::default()
            .hash_password(b"argonpass")
            .unwrap()
            .to_string();
        std::fs::write(
            config_dir.join("users.txt"),
            format!("# Comments\nplainuser:plainpass\nhashuser:{hash}\n"),
        )
        .unwrap();

        let auth = file_authenticator(&config_dir, "users.txt");
        let client_ip = IpAddr::from([127, 0, 0, 1]);

        let mut headers = basic("plainuser:plainpass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_ok());

        let mut headers = basic("hashuser:argonpass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_ok());

        let mut headers = basic("plainuser:wrong");
        assert!(auth.authorize(&mut headers, client_ip).await.is_err());
    }

    // A user_file whose real path leaves the config directory through a symlink must be refused,
    // so a proxy cannot read an arbitrary host file as a credential list.
    #[tokio::test]
    async fn refuses_a_user_file_symlinked_outside_the_config_directory() {
        let config_dir = temp_config_dir("escape-base");
        let outside = temp_config_dir("escape-outside");
        std::fs::write(outside.join("secrets.txt"), "root:rootpass\n").unwrap();
        let link = config_dir.join("link.txt");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(outside.join("secrets.txt"), &link).unwrap();

        let auth = file_authenticator(&config_dir, "link.txt");
        let client_ip = IpAddr::from([127, 0, 0, 1]);

        let mut headers = basic("root:rootpass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_err());
        assert!(auth.get_user("root").is_none());
    }

    // A user_file larger than the limit must be refused, so a user_file pointed at an endless
    // device cannot exhaust memory.
    #[tokio::test]
    async fn refuses_a_user_file_larger_than_the_limit() {
        let config_dir = temp_config_dir("oversize");
        let mut content = String::from("plainuser:plainpass\n");
        while (content.len() as u64) <= MAX_USER_FILE_BYTES {
            content.push_str("# padding comment line\n");
        }
        std::fs::write(config_dir.join("big.txt"), &content).unwrap();

        let auth = file_authenticator(&config_dir, "big.txt");
        let client_ip = IpAddr::from([127, 0, 0, 1]);

        let mut headers = basic("plainuser:plainpass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_err());
        assert!(auth.get_user("plainuser").is_none());
    }

    // The path is resolved on every read, so a user_file created after the proxy is configured is
    // picked up without a restart.
    #[tokio::test]
    async fn loads_a_user_file_created_after_configuration() {
        let config_dir = temp_config_dir("later");
        let auth = file_authenticator(&config_dir, "late.txt");
        let client_ip = IpAddr::from([127, 0, 0, 1]);

        let mut headers = basic("lateuser:latepass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_err());

        std::fs::write(config_dir.join("late.txt"), "lateuser:latepass\n").unwrap();

        let mut headers = basic("lateuser:latepass");
        assert!(auth.authorize(&mut headers, client_ip).await.is_ok());
    }

    #[tokio::test]
    async fn rate_limiting_failed_basic_attempts_blocks_client() {
        let auth = authenticator("Staff");
        let client_ip = IpAddr::from([192, 168, 1, 100]);
        for _ in 0..10 {
            let mut headers = basic("alice:wrong");
            let err = auth.authorize(&mut headers, client_ip).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized { .. }));
        }
        let mut headers = basic("alice:s3cr:et");
        let err = auth.authorize(&mut headers, client_ip).await.unwrap_err();
        assert!(matches!(err, ProxyError::TooManyRequests { .. }));
    }
}
