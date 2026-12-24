use argon2::{Argon2, PasswordHasher, password_hash::phc::PasswordHash};
use r3v3rs3_api::{
    error::Error,
    header_rules::HeaderRules,
    policy::{
        AuthPolicy, BasicAuth, BasicAuthUser, BearerAuth, BearerToken, ForwardAuth, OidcAuth,
        is_header_name, is_safe_oidc_endpoint,
    },
    proxy::{Proxy, ProxyKind, ServerUrl},
    url_secrets::restore_urls,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Replaces the plain text passwords and tokens of an HTTP proxy with hashes and validates them.
/// Passwords use argon2. Tokens use SHA-256, because they are long random values.
pub fn seal_proxy(proxy: &mut Proxy) -> Result<(), Error> {
    let ProxyKind::Http(http) = &mut proxy.kind else {
        return Ok(());
    };
    let route_policies = http
        .routes
        .iter_mut()
        .filter_map(|route| route.auth.as_mut());
    std::iter::once(&mut http.auth)
        .chain(route_policies)
        .try_for_each(seal_policy)?;
    http.compression.validate()?;
    http.cache.validate()?;
    let route_rules = http
        .routes
        .iter()
        .filter_map(|route| route.headers.as_ref());
    std::iter::once(&http.headers)
        .chain(route_rules)
        .try_for_each(HeaderRules::validate)
}

/// Replaces the plain text passwords and tokens of a policy with hashes and validates the policy.
pub fn seal_policy(policy: &mut AuthPolicy) -> Result<(), Error> {
    match policy {
        AuthPolicy::None | AuthPolicy::Session => Ok(()),
        AuthPolicy::Basic(basic) => seal_basic_auth(basic),
        AuthPolicy::Bearer(bearer) => seal_bearer_auth(bearer),
        AuthPolicy::Forward(forward) => validate_forward_auth(forward),
        AuthPolicy::Oidc(oidc) => seal_oidc_auth(oidc),
    }
}

/// Runs [`seal_proxy`] on a blocking thread.
pub async fn seal(proxy: Proxy) -> Result<Proxy, Error> {
    seal_blocking(proxy, seal_proxy).await
}

/// Runs `seal` on a blocking thread, because hashing a password takes CPU time.
pub async fn seal_blocking<T: Send + 'static>(
    mut value: T,
    seal: fn(&mut T) -> Result<(), Error>,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(move || seal(&mut value).map(|()| value))
        .await
        .map_err(|_| Error::FailedToHashPassword)?
}

fn seal_basic_auth(basic: &mut BasicAuth) -> Result<(), Error> {
    let mut usernames = HashSet::new();
    for user in &mut basic.users {
        if user.username_error().is_some() || !usernames.insert(user.username.clone()) {
            return Err(Error::InvalidUsername {
                username: user.username.clone(),
            });
        }
        seal_user(user)?;
    }
    Ok(())
}

/// The auth policies of an HTTP proxy with the path of their route. The proxy policy has no path.
fn policies_mut(proxy: &mut Proxy) -> Vec<(Option<&str>, &mut AuthPolicy)> {
    let ProxyKind::Http(http) = &mut proxy.kind else {
        return Vec::new();
    };
    let routes = http
        .routes
        .iter_mut()
        .filter_map(|route| Some((Some(route.path.as_str()), route.auth.as_mut()?)));
    std::iter::once((None, &mut http.auth))
        .chain(routes)
        .collect()
}

/// The forward auth URLs of the proxy and of its routes, in their order.
fn forward_urls(proxy: &mut Proxy) -> Vec<&mut ServerUrl> {
    policies_mut(proxy)
        .into_iter()
        .filter_map(|(_, policy)| match policy {
            AuthPolicy::Forward(forward) => Some(&mut forward.url),
            _ => None,
        })
        .collect()
}

/// The URLs of the upstream servers and of the mirror servers of the routes, in their order.
fn server_urls(proxy: &mut Proxy) -> Vec<&mut ServerUrl> {
    let ProxyKind::Http(http) = &mut proxy.kind else {
        return Vec::new();
    };
    http.routes
        .iter_mut()
        .flat_map(|route| {
            let mirrors = route
                .mirror
                .iter_mut()
                .flat_map(|mirror| &mut mirror.servers);
            route.servers.iter_mut().chain(mirrors)
        })
        .map(|server| &mut server.url)
        .collect()
}

/// Refuses a proxy with a URL whose secrets are still masked. [`restore_secrets`] leaves the mark
/// when no stored URL fits, and the mark must never be saved as a secret.
pub fn ensure_proxy_restored(proxy: &Proxy) -> Result<(), Error> {
    let mut proxy = proxy.clone();
    let mut urls = server_urls(&mut proxy);
    urls.iter_mut().try_for_each(|url| ensure_restored(url))?;
    let mut urls = forward_urls(&mut proxy);
    urls.iter_mut().try_for_each(|url| ensure_restored(url))
}

/// Refuses a policy with a URL whose secrets are still masked.
pub fn ensure_policy_restored(policy: &AuthPolicy) -> Result<(), Error> {
    match policy {
        AuthPolicy::Forward(forward) => ensure_restored(&forward.url),
        _ => Ok(()),
    }
}

fn ensure_restored(url: &ServerUrl) -> Result<(), Error> {
    if url.is_masked() {
        return Err(Error::InvalidServerUrl {
            url: url.masked().to_string(),
        });
    }
    Ok(())
}

/// Removes the password hashes, the token digests and the secrets of the URLs that the admin API
/// returns, and marks the users and the tokens that have a secret.
pub fn mask_proxy(proxy: &mut Proxy) {
    for (_, policy) in policies_mut(proxy) {
        mask_policy(policy);
    }
    for url in server_urls(proxy) {
        *url = url.masked();
    }
}

/// Removes the password hashes, the token digests and the secrets of the URL of a policy, and marks
/// the users and the tokens that have a secret.
pub fn mask_policy(policy: &mut AuthPolicy) {
    match policy {
        AuthPolicy::None | AuthPolicy::Session => {}
        AuthPolicy::Forward(forward) => forward.url = forward.url.masked(),
        AuthPolicy::Basic(basic) => basic.users.iter_mut().for_each(|user| {
            user.password_set = !user.password_hash.is_empty();
            user.password_hash.clear();
        }),
        AuthPolicy::Bearer(bearer) => bearer.tokens.iter_mut().for_each(|token| {
            token.token_set = !token.token_hash.is_empty();
            token.token_hash.clear();
        }),
        AuthPolicy::Oidc(oidc) => {
            oidc.client_secret_set = !oidc.client_secret.is_empty();
            oidc.client_secret.clear();
        }
    }
}

/// Gives the users and the tokens of an update without a secret the hashes of the current proxy,
/// and the masked URLs their secrets. A user or a token matches by its name and the path of its
/// route.
pub fn restore_secrets(proxy: &mut Proxy, current: &Proxy) {
    let mut current = current.clone();
    for urls in [forward_urls, server_urls] {
        let stored: Vec<ServerUrl> = urls(&mut current)
            .into_iter()
            .map(|url| url.clone())
            .collect();
        restore_urls(urls(proxy), &stored);
    }
    let mut previous = policies_mut(&mut current);
    for (path, policy) in policies_mut(proxy) {
        let old = previous.iter_mut().find(|(other, _)| *other == path);
        if let Some((_, old)) = old {
            restore_policy(policy, old);
        }
    }
}

/// Gives the users and the tokens of `policy` without a secret the hashes of the users and the
/// tokens with the same names in `previous`, and a masked URL its secrets.
pub fn restore_policy(policy: &mut AuthPolicy, previous: &mut AuthPolicy) {
    match (policy, previous) {
        (AuthPolicy::Basic(basic), AuthPolicy::Basic(old)) => {
            restore(&mut basic.users, &mut old.users, user_secret)
        }
        (AuthPolicy::Bearer(bearer), AuthPolicy::Bearer(old)) => {
            restore(&mut bearer.tokens, &mut old.tokens, token_secret)
        }
        (AuthPolicy::Oidc(oidc), AuthPolicy::Oidc(old)) if oidc.client_secret.is_empty() => {
            oidc.client_secret.clone_from(&old.client_secret);
        }
        (AuthPolicy::Forward(forward), AuthPolicy::Forward(old)) => {
            restore_urls(vec![&mut forward.url], std::slice::from_ref(&old.url))
        }
        _ => {}
    }
}

/// The name, the new plain text secret and the hash of a user or a token.
type SecretParts<T> = fn(&mut T) -> (&str, &str, &mut String);

fn user_secret(user: &mut BasicAuthUser) -> (&str, &str, &mut String) {
    (&user.username, &user.password, &mut user.password_hash)
}

fn token_secret(token: &mut BearerToken) -> (&str, &str, &mut String) {
    (&token.name, &token.token, &mut token.token_hash)
}

/// Copies the hash of the previous item with the same name to each item without a secret.
fn restore<T>(items: &mut [T], previous: &mut [T], parts: SecretParts<T>) {
    for item in items.iter_mut() {
        let (name, secret, hash) = parts(item);
        if !secret.is_empty() || !hash.is_empty() {
            continue;
        }
        let old = previous
            .iter_mut()
            .map(parts)
            .find(|(old_name, _, _)| *old_name == name);
        if let Some((_, _, old_hash)) = old {
            hash.clone_from(old_hash);
        }
    }
}

/// The mark is only for the API answers, so the stored policy never holds it.
fn seal_oidc_auth(oidc: &mut OidcAuth) -> Result<(), Error> {
    oidc.client_secret_set = false;
    validate_oidc_auth(oidc)
}

fn seal_user(user: &mut BasicAuthUser) -> Result<(), Error> {
    user.password_set = false;
    if !user.password.is_empty() {
        user.password_hash = hash_password(&user.password)?;
        user.password.clear();
    }
    if PasswordHash::new(&user.password_hash).is_err() {
        return Err(Error::PasswordRequired {
            username: user.username.clone(),
        });
    }
    Ok(())
}

fn seal_bearer_auth(bearer: &mut BearerAuth) -> Result<(), Error> {
    let mut names = HashSet::new();
    for token in &mut bearer.tokens {
        if token.name.trim().is_empty() || !names.insert(token.name.clone()) {
            return Err(Error::InvalidTokenName {
                name: token.name.clone(),
            });
        }
        seal_token(token)?;
    }
    Ok(())
}

fn seal_token(token: &mut BearerToken) -> Result<(), Error> {
    token.token_set = false;
    let invalid = || Error::InvalidToken {
        name: token.name.clone(),
    };
    if !token.token.is_empty() {
        if token.token.len() < BearerToken::MIN_LENGTH {
            return Err(invalid());
        }
        token.token_hash = hex::encode(Sha256::digest(token.token.as_bytes()));
        token.token.clear();
    }
    let valid_hash =
        token.token_hash.len() == 64 && token.token_hash.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid_hash {
        return Err(invalid());
    }
    Ok(())
}

fn validate_forward_auth(forward: &ForwardAuth) -> Result<(), Error> {
    if forward.timeout.is_zero() {
        return Err(Error::InvalidTimeout);
    }
    let host = forward.url.0.host_str().unwrap_or_default();
    if crate::proxy::http::auth::forward::is_cloud_metadata_host(host) {
        return Err(Error::InvalidServerUrl {
            url: forward.url.masked().to_string(),
        });
    }
    match forward
        .response_headers
        .iter()
        .find(|name| !is_header_name(name))
    {
        Some(name) => Err(Error::InvalidHeaderName { name: name.clone() }),
        None => Ok(()),
    }
}

fn validate_oidc_auth(oidc: &OidcAuth) -> Result<(), Error> {
    if oidc.client_id.trim().is_empty() {
        return Err(Error::InvalidOidcConfig {
            reason: "Client ID is required".into(),
        });
    }
    if oidc.issuer_url.trim().is_empty()
        && (oidc.authorization_url.trim().is_empty() || oidc.token_url.trim().is_empty())
    {
        return Err(Error::InvalidOidcConfig {
            reason: "Either Issuer URL or both Authorization URL and Token URL are required".into(),
        });
    }
    if !oidc.endpoint_urls().all(is_safe_oidc_endpoint) {
        return Err(Error::InvalidOidcConfig {
            reason: "Every provider URL must be an HTTPS URL; HTTP is allowed only on the loopback interface".into(),
        });
    }
    Ok(())
}

fn hash_password(password: &str) -> Result<String, Error> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| Error::FailedToHashPassword)
}

#[cfg(test)]
mod tests {
    use super::*;
    use argon2::PasswordVerifier;
    use r3v3rs3_api::proxy::HttpProxy;

    fn user(username: &str, password: &str, password_hash: &str) -> BasicAuthUser {
        BasicAuthUser {
            username: username.into(),
            password: password.into(),
            password_hash: password_hash.into(),
            password_set: false,
        }
    }

    fn http_proxy(http: HttpProxy) -> Proxy {
        Proxy {
            kind: ProxyKind::Http(Box::new(http)),
            ..Default::default()
        }
    }

    fn proxy(users: Vec<BasicAuthUser>) -> Proxy {
        http_proxy(HttpProxy {
            auth: AuthPolicy::Basic(BasicAuth {
                realm: String::new(),
                users,
                user_file: None,
            }),
            ..Default::default()
        })
    }

    fn auth(proxy: &Proxy) -> &AuthPolicy {
        let ProxyKind::Http(http) = &proxy.kind else {
            panic!("expected an HTTP proxy");
        };
        &http.auth
    }

    fn users(proxy: &Proxy) -> &[BasicAuthUser] {
        let AuthPolicy::Basic(basic) = auth(proxy) else {
            panic!("expected basic auth");
        };
        &basic.users
    }

    #[test]
    fn plain_password_is_replaced_with_hash() {
        let mut proxy = proxy(vec![user("alice", "secret", "")]);
        seal_proxy(&mut proxy).unwrap();
        let alice = &users(&proxy)[0];
        assert!(alice.password.is_empty());
        let hash = PasswordHash::new(&alice.password_hash).unwrap();
        assert!(Argon2::default().verify_password(b"secret", &hash).is_ok());

        let sealed = proxy.clone();
        seal_proxy(&mut proxy).unwrap();
        assert_eq!(proxy, sealed);
    }

    #[test]
    fn a_masked_update_keeps_the_hashes_of_the_same_names() {
        let mut current = proxy(vec![user("alice", "", "$argon2id$alice")]);
        let ProxyKind::Http(http) = &mut current.kind else {
            panic!("expected an HTTP proxy");
        };
        let mut route = r3v3rs3_api::proxy::Route {
            path: "/api".into(),
            ..Default::default()
        };
        route.auth = Some(AuthPolicy::Bearer(BearerAuth {
            tokens: vec![BearerToken {
                name: "ci".into(),
                token_hash: "digest".into(),
                ..Default::default()
            }],
        }));
        http.routes.push(route);

        let mut masked = current.clone();
        mask_proxy(&mut masked);
        assert!(users(&masked)[0].password_hash.is_empty());
        assert!(users(&masked)[0].password_set);
        let ProxyKind::Http(http) = &masked.kind else {
            panic!("expected an HTTP proxy");
        };
        let Some(AuthPolicy::Bearer(bearer)) = &http.routes[0].auth else {
            panic!("expected bearer auth");
        };
        assert!(bearer.tokens[0].token_hash.is_empty());
        assert!(bearer.tokens[0].token_set);

        let mut update = masked.clone();
        restore_secrets(&mut update, &current);
        mask_proxy(&mut update);
        assert_eq!(update, masked);
        let mut update = masked;
        restore_secrets(&mut update, &current);
        assert_eq!(users(&update)[0].password_hash, "$argon2id$alice");

        let mut renamed = proxy(vec![user("bob", "", "")]);
        restore_secrets(&mut renamed, &current);
        assert!(users(&renamed)[0].password_hash.is_empty());
    }

    /// The attack: an account sets a provider address that sends the client secret in plain text
    /// or that leads to the metadata service of the cloud server.
    /// Source: RFC 6749 section 3.2 and OWASP Server-Side Request Forgery Prevention.
    #[test]
    fn an_oidc_policy_with_an_unsafe_provider_address_is_refused() {
        let oidc = |issuer: &str, token: &str| {
            http_proxy(HttpProxy {
                auth: AuthPolicy::Oidc(Box::new(OidcAuth {
                    issuer_url: issuer.into(),
                    token_url: token.into(),
                    client_id: "panel".into(),
                    client_secret: "secret".into(),
                    ..Default::default()
                })),
                ..Default::default()
            })
        };
        let safe = "https://login.example.com";
        assert!(seal_proxy(&mut oidc(safe, "")).is_ok());
        assert!(seal_proxy(&mut oidc(safe, "http://127.0.0.1:9000/token")).is_ok());
        for (issuer, token) in [
            ("http://login.example.com", ""),
            (safe, "http://login.example.com/token"),
            (safe, "http://10.0.0.5/token"),
            ("https://169.254.169.254", ""),
            (safe, "https://metadata.google.internal/token"),
            (safe, "no url"),
        ] {
            let refused = seal_proxy(&mut oidc(issuer, token));
            let is_refused = matches!(refused, Err(Error::InvalidOidcConfig { .. }));
            assert!(is_refused, "{issuer} {token}");
        }
    }

    #[test]
    fn an_oidc_update_without_a_secret_keeps_the_stored_secret() {
        let oidc = |client_secret: &str| {
            http_proxy(HttpProxy {
                auth: AuthPolicy::Oidc(Box::new(OidcAuth {
                    issuer_url: "https://login.example.com".into(),
                    client_id: "panel".into(),
                    client_secret: client_secret.into(),
                    ..Default::default()
                })),
                ..Default::default()
            })
        };
        let secret_of = |proxy: &Proxy| match auth(proxy) {
            AuthPolicy::Oidc(oidc) => oidc.client_secret.clone(),
            _ => panic!("expected OIDC"),
        };
        let mut stored = oidc("stored-secret");
        seal_proxy(&mut stored).unwrap();

        // The API answer holds no secret. The panel sends the same answer back when the account
        // does not type a new secret.
        let mut update = stored.clone();
        mask_proxy(&mut update);
        assert_eq!(secret_of(&update), "");
        restore_secrets(&mut update, &stored);
        seal_proxy(&mut update).unwrap();
        assert_eq!(secret_of(&update), "stored-secret");
        assert_eq!(update, stored, "a save without a change changes nothing");

        let mut replaced = oidc("new-secret");
        restore_secrets(&mut replaced, &stored);
        assert_eq!(secret_of(&replaced), "new-secret");
    }

    #[test]
    fn user_without_password_is_rejected() {
        let mut missing = proxy(vec![user("alice", "", "")]);
        assert!(matches!(
            seal_proxy(&mut missing),
            Err(Error::PasswordRequired { .. })
        ));
        let mut invalid_hash = proxy(vec![user("alice", "", "not-a-hash")]);
        assert!(matches!(
            seal_proxy(&mut invalid_hash),
            Err(Error::PasswordRequired { .. })
        ));
    }

    #[test]
    fn bearer_token_is_replaced_with_digest() {
        let bearer = |tokens: Vec<BearerToken>| {
            http_proxy(HttpProxy {
                auth: AuthPolicy::Bearer(BearerAuth { tokens }),
                ..Default::default()
            })
        };
        let token = |name: &str, token: &str| BearerToken {
            name: name.into(),
            token: token.into(),
            token_hash: String::new(),
            token_set: false,
        };

        let mut proxy = bearer(vec![token("ci", "0123456789abcdef")]);
        seal_proxy(&mut proxy).unwrap();
        let AuthPolicy::Bearer(sealed) = auth(&proxy) else {
            panic!("expected bearer auth");
        };
        assert!(sealed.tokens[0].token.is_empty());
        assert_eq!(
            sealed.tokens[0].token_hash,
            hex::encode(Sha256::digest("0123456789abcdef"))
        );

        for tokens in [
            vec![token("ci", "short")],
            vec![token("ci", "")],
            vec![token("", "0123456789abcdef")],
            vec![
                token("ci", "0123456789abcdef"),
                token("ci", "0123456789abcdef"),
            ],
        ] {
            assert!(seal_proxy(&mut bearer(tokens)).is_err());
        }
    }

    #[test]
    fn forward_auth_headers_and_timeout_are_validated() {
        let forward = |response_headers: Vec<String>, timeout: u64| {
            http_proxy(HttpProxy {
                auth: AuthPolicy::Forward(Box::new(ForwardAuth {
                    url: "http://127.0.0.1:4180/auth".parse().unwrap(),
                    response_headers,
                    timeout: std::time::Duration::from_secs(timeout),
                })),
                ..Default::default()
            })
        };
        assert!(seal_proxy(&mut forward(vec!["X-Auth-User".into()], 10)).is_ok());
        assert!(matches!(
            seal_proxy(&mut forward(vec!["X Auth".into()], 10)),
            Err(Error::InvalidHeaderName { .. })
        ));
        assert!(matches!(
            seal_proxy(&mut forward(vec![], 0)),
            Err(Error::InvalidTimeout)
        ));
    }

    /// Service discovery lists the error of a refused proxy for every account.
    #[test]
    fn the_error_of_a_refused_forward_auth_url_holds_no_secret() {
        let mut proxy = http_proxy(HttpProxy {
            auth: AuthPolicy::Forward(Box::new(ForwardAuth {
                url: "http://gate:url-password@169.254.169.254/?token=url-token"
                    .parse()
                    .unwrap(),
                response_headers: Vec::new(),
                timeout: std::time::Duration::from_secs(5),
            })),
            ..Default::default()
        });
        let error = seal_proxy(&mut proxy).unwrap_err().to_string();
        assert!(error.contains("169.254.169.254"), "{error}");
        assert!(!error.contains("url-password"), "{error}");
        assert!(!error.contains("url-token"), "{error}");
    }

    #[test]
    fn header_rules_are_validated() {
        use r3v3rs3_api::header_rules::HeaderRule;
        let remove = |name: &str| {
            http_proxy(HttpProxy {
                headers: HeaderRules {
                    request: vec![HeaderRule::Remove { name: name.into() }],
                    response: vec![],
                },
                ..Default::default()
            })
        };
        assert!(seal_proxy(&mut remove("X-Secret")).is_ok());
        assert!(matches!(
            seal_proxy(&mut remove("Host")),
            Err(Error::ProtectedHeader { .. })
        ));
        assert!(matches!(
            seal_proxy(&mut remove("X Secret")),
            Err(Error::InvalidHeaderName { .. })
        ));
    }

    #[test]
    fn invalid_or_duplicate_username_is_rejected() {
        let mut colon = proxy(vec![user("al:ice", "secret", "")]);
        assert!(matches!(
            seal_proxy(&mut colon),
            Err(Error::InvalidUsername { .. })
        ));
        let mut duplicate = proxy(vec![user("bob", "a", ""), user("bob", "b", "")]);
        assert!(matches!(
            seal_proxy(&mut duplicate),
            Err(Error::InvalidUsername { .. })
        ));
    }
}
