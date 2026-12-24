use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use r3v3rs3::{
    admin::start_admin,
    config::{
        account::{current_totp_code, new_account, next_totp_code},
        new_appinfo,
    },
    log::DatabaseLayer,
};
use r3v3rs3_api::app::AppConfig;
use r3v3rs3_api::auth::{
    Account, AccountInfo, ApiTokenCreated, ApiTokenInfo, CreateApiTokenRequest, LoginMethod,
    LoginRequest, PasskeyCredential, Role, TokenScope,
};
use reqwest::header::{AUTHORIZATION, COOKIE, HOST, HeaderName, SET_COOKIE};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{
    TestStorage, admin_session_cookie, alloc_tcp_port, login_when_allowed, session_cookie,
    wait_for_listener, with_server,
};

#[tokio::test]
async fn api_token_scoped_access_and_lifecycle() -> anyhow::Result<()> {
    with_panel("api-token-test", manage_the_tokens).await
}

/// Runs the admin API with an `admin` and a `viewer` account.
async fn with_panel<F, O>(name: &str, func: F) -> anyhow::Result<()>
where
    F: FnOnce(SocketAddr) -> O + Send + 'static,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .account("viewer", "viewer-secret", Role::Viewer, None)
        .build();
    with_storage(name, storage, func).await
}

/// Runs the admin API on the storage.
async fn with_storage<F, O>(name: &str, storage: TestStorage, func: F) -> anyhow::Result<()>
where
    F: FnOnce(SocketAddr) -> O + Send + 'static,
    O: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let dir = std::env::temp_dir().join(format!("r3v3rs3-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let addr = alloc_tcp_port().await?.socket_addr();

    let app_info = new_appinfo(&dir, &dir);
    with_server(storage, |channels| async move {
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(addr).await?;
        func(addr).await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Source: the least-privilege rule of OWASP A01 (Broken Access Control). A leaked token must not
/// become a lasting sign-in to the account: a passkey opens a full session without the password
/// and TOTP. So no token changes the passkeys, and a read token changes the API tokens neither.
/// An interactive session keeps managing both.
#[tokio::test]
async fn a_token_does_not_change_the_sign_in_data_of_its_account() -> anyhow::Result<()> {
    with_panel("token-sign-in-data", |addr| async move {
        let client = Client::new();
        let cookie = admin_session_cookie(addr).await?;
        let read = create_token(&client, addr, &cookie, "monitoring", TokenScope::Read).await?;
        let edit = create_token(&client, addr, &cookie, "deploy", TokenScope::Edit).await?;
        let panel = Panel { client, addr };

        check_passkey_registration(&panel, &cookie, [&read, &edit]).await?;
        check_refused_changes(&panel, &cookie, &read, &edit).await?;
        check_edit_token_manages_tokens(&panel, &edit).await?;
        check_viewer_session(&panel).await
    })
    .await
}

struct Panel {
    client: Client,
    addr: SocketAddr,
}

/// The credential of a request: the header that carries it, with its value.
type Credential = (HeaderName, String);

fn bearer(token: &ApiTokenCreated) -> Credential {
    (AUTHORIZATION, format!("Bearer {}", token.token))
}

fn session(cookie: &str) -> Credential {
    (COOKIE, cookie.to_string())
}

impl Panel {
    async fn send(
        &self,
        (header, value): Credential,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<reqwest::Response> {
        let mut request = self
            .client
            .request(method, format!("http://{}{path}", self.addr))
            .header(header, value);
        if let Some(body) = body {
            request = request.json(body);
        }
        Ok(request.send().await?)
    }

    /// The stored passkeys and API tokens of every account.
    async fn stored(&self, admin: &str) -> anyhow::Result<Value> {
        let response = self
            .send(session(admin), Method::GET, "/api/accounts", None)
            .await?;
        Ok(response.error_for_status()?.json().await?)
    }

    /// The sorted passkey ids of all accounts.
    async fn passkeys(&self, admin: &str) -> anyhow::Result<Vec<String>> {
        let accounts: Vec<AccountInfo> = serde_json::from_value(self.stored(admin).await?)?;
        let passkeys = accounts.into_iter().flat_map(|account| account.passkeys);
        let mut ids: Vec<String> = passkeys.map(|passkey| passkey.id).collect();
        ids.sort();
        Ok(ids)
    }

    async fn update_account(
        &self,
        admin: &str,
        username: &str,
        update: &Value,
    ) -> anyhow::Result<()> {
        let path = format!("/api/accounts/{username}");
        self.send(session(admin), Method::PUT, &path, Some(update))
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// The passkey ids of all accounts after a change of the account.
    async fn passkeys_after(
        &self,
        admin: &str,
        username: &str,
        update: &Value,
    ) -> anyhow::Result<Vec<String>> {
        self.update_account(admin, username, update).await?;
        self.passkeys(admin).await
    }

    /// Sends the request again until the rate limit of the sign-in allows it.
    async fn send_when_allowed(&self, request: RequestBuilder) -> anyhow::Result<Response> {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let request = request
                    .try_clone()
                    .ok_or_else(|| anyhow::anyhow!("the request has a stream as its body"))?;
                let response = request.send().await?;
                if response.status() != StatusCode::TOO_MANY_REQUESTS {
                    return anyhow::Ok(response);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await?
    }

    /// The client data that a browser writes on a page of the origin for a fresh challenge.
    async fn client_data(&self, kind: &str, origin: &str) -> anyhow::Result<String> {
        let url = format!("http://{}/api/auth/passkey/challenge", self.addr);
        let response = self.send_when_allowed(self.client.get(url)).await?;
        let challenge: Value = response.error_for_status()?.json().await?;
        let client_data = json!({
            "type": kind,
            "challenge": challenge["challenge"],
            "origin": origin,
        });
        Ok(client_data.to_string())
    }

    /// A registration request that the server accepts.
    async fn new_passkey(&self, id: &str) -> anyhow::Result<Value> {
        Ok(self.new_passkey_at(id, "http://localhost").await?.1)
    }

    /// A new P-256 key and its registration request from a page of the origin.
    async fn new_passkey_at(
        &self,
        id: &str,
        origin: &str,
    ) -> anyhow::Result<(EcdsaKeyPair, Value)> {
        let client_data = self.client_data("webauthn.create", origin).await?;
        let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)?;
        let request = json!({
            "name": id,
            "credential_id": id,
            "public_key": URL_SAFE_NO_PAD.encode(key.public_key().as_ref()),
            "client_data_json": URL_SAFE_NO_PAD.encode(client_data),
        });
        Ok((key, request))
    }

    /// Signs in with the answer that the passkey gives on a page of `http://{host}`. The request
    /// carries the same host in its `Host` header.
    async fn passkey_sign_in(
        &self,
        id: &str,
        key: &EcdsaKeyPair,
        host: &str,
    ) -> anyhow::Result<Response> {
        let client_data = self
            .client_data("webauthn.get", &format!("http://{host}"))
            .await?;
        // The RP ID hash of `localhost`, the user presence flag and the signature counter.
        let mut auth_data = digest(&SHA256, b"localhost").as_ref().to_vec();
        auth_data.extend_from_slice(&[1, 0, 0, 0, 1]);
        let client_hash = digest(&SHA256, client_data.as_bytes());
        let signed = [auth_data.as_slice(), client_hash.as_ref()].concat();
        let signature = key.sign(&SystemRandom::new(), &signed)?;
        let body = json!({
            "username": "",
            "method": "passkey",
            "credential_id": id,
            "authenticator_data": URL_SAFE_NO_PAD.encode(&auth_data),
            "client_data_json": URL_SAFE_NO_PAD.encode(client_data),
            "signature": URL_SAFE_NO_PAD.encode(signature.as_ref()),
            "insecure": true,
        });
        let url = format!("http://{}/api/login", self.addr);
        let request = self.client.post(url).header(HOST, host).json(&body);
        self.send_when_allowed(request).await
    }

    /// Sends the deletion of a passkey with the confirmation of the caller.
    async fn delete_passkey(
        &self,
        credential: Credential,
        id: &str,
        confirmation: &Value,
    ) -> anyhow::Result<StatusCode> {
        let path = format!("/api/auth/passkey/{id}/delete");
        let response = self
            .send(credential, Method::POST, &path, Some(confirmation))
            .await?;
        Ok(response.status())
    }

    async fn register(&self, credential: Credential, body: &Value) -> anyhow::Result<StatusCode> {
        let response = self
            .send(credential, Method::POST, REGISTER, Some(body))
            .await?;
        Ok(response.status())
    }
}

const REGISTER: &str = "/api/auth/passkey/register";

/// The request body with the current password of the caller.
fn confirmed(body: &Value, password: &str) -> Value {
    let mut body = body.clone();
    body["current_password"] = json!(password);
    body
}

/// The confirmations of a person that holds the session but does not know its password: none, an
/// empty one, a guess and the password of another account.
fn unknown_passwords(body: &Value) -> [Value; 4] {
    [
        body.clone(),
        confirmed(body, ""),
        confirmed(body, "guess"),
        confirmed(body, "viewer-secret"),
    ]
}

/// Source: OWASP ASVS 5.0 7.5.1 (a full re-authentication before a change of the authentication
/// factors). The attack: a person takes over an open session and adds an own passkey, which opens
/// the account after the session is gone.
#[tokio::test]
async fn a_session_without_the_password_adds_no_passkey() -> anyhow::Result<()> {
    with_panel("passkey-add", |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let panel = Panel { client, addr };
        let passkey = panel.new_passkey("stolen-key").await?;
        let before = panel.stored(&cookie).await?;
        for body in unknown_passwords(&passkey) {
            let status = panel.register(session(&cookie), &body).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(panel.stored(&cookie).await?, before);
        }
        let body = confirmed(&passkey, "secret");
        let status = panel.register(session(&cookie), &body).await?;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(panel.stored(&cookie).await?, before);
        Ok(())
    })
    .await
}

/// Source: WebAuthn Level 2 7.2 step 13 (the origin of the answer matches the relying party). The
/// attack: a page on another port of the panel host asks the owner for the passkey and sends the
/// answer to the panel. The attacker writes the `Host` header too, so the panel must not take
/// its own address from there.
#[tokio::test]
async fn a_passkey_answer_from_another_port_opens_no_session() -> anyhow::Result<()> {
    with_panel("passkey-relay", |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let panel = Panel { client, addr };
        let host = format!("localhost:{}", addr.port());
        let (key, passkey) = panel
            .new_passkey_at("owner-key", &format!("http://{host}"))
            .await?;
        let body = confirmed(&passkey, "secret");
        let status = panel.register(session(&cookie), &body).await?;
        assert_eq!(status, StatusCode::OK);
        let before = panel.stored(&cookie).await?;

        let relayed = panel
            .passkey_sign_in("owner-key", &key, "localhost:1")
            .await?;
        assert_eq!(relayed.status(), StatusCode::BAD_REQUEST);
        assert!(relayed.headers().get(SET_COOKIE).is_none());
        assert_eq!(panel.stored(&cookie).await?, before);

        let own = panel.passkey_sign_in("owner-key", &key, &host).await?;
        assert_eq!(own.status(), StatusCode::OK);
        assert!(own.headers().get(SET_COOKIE).is_some());
        Ok(())
    })
    .await
}

/// Source: WebAuthn Level 2 7.1 step 9 and the approved behavior of the public address: it is the
/// one address of the panel, so a passkey is added only there.
#[tokio::test]
async fn a_passkey_is_added_only_at_the_public_address() -> anyhow::Result<()> {
    let config = AppConfig {
        public_url: Some("https://panel.example.com".parse()?),
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "secret", Role::Admin, None)
        .build();
    with_storage("passkey-public-url", storage, |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let panel = Panel { client, addr };
        let before = panel.stored(&cookie).await?;
        for (origin, expected) in [
            ("https://panel.example.com:8443", StatusCode::BAD_REQUEST),
            ("http://panel.example.com", StatusCode::BAD_REQUEST),
            ("https://admin.panel.example.com", StatusCode::BAD_REQUEST),
            ("https://panel.example.com", StatusCode::OK),
        ] {
            let (_, passkey) = panel.new_passkey_at("owner-key", origin).await?;
            let body = confirmed(&passkey, "secret");
            let status = panel.register(session(&cookie), &body).await?;
            assert_eq!(status, expected, "{origin}");
            let unchanged = panel.stored(&cookie).await? == before;
            assert_eq!(unchanged, expected != StatusCode::OK, "{origin}");
        }
        Ok(())
    })
    .await
}

/// Source: OWASP ASVS 5.0 7.5.1. A stolen session does not take a sign-in method away from the
/// owner of the account.
#[tokio::test]
async fn a_session_without_the_password_deletes_no_passkey() -> anyhow::Result<()> {
    with_panel("passkey-delete", |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let panel = Panel { client, addr };
        let passkey = confirmed(&panel.new_passkey("admin-key").await?, "secret");
        let status = panel.register(session(&cookie), &passkey).await?;
        assert_eq!(status, StatusCode::OK);
        let before = panel.stored(&cookie).await?;
        for body in unknown_passwords(&json!({})) {
            let status = panel
                .delete_passkey(session(&cookie), "admin-key", &body)
                .await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(panel.stored(&cookie).await?, before);
        }
        Ok(())
    })
    .await
}

/// Source: OWASP ASVS 5.0 7.4.3 (the other sessions end after an authentication factor is
/// removed). Another person may hold the deleted passkey and the sessions that it opened. An
/// added passkey ends nothing: the password already proves the owner, and the tokens of scripts
/// keep working.
#[tokio::test]
async fn a_deleted_passkey_ends_the_sessions_and_the_tokens() -> anyhow::Result<()> {
    with_panel("passkey-sessions", |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let token = create_token(&client, addr, &cookie, "ci", TokenScope::Read).await?;
        let panel = Panel { client, addr };
        let passkey = confirmed(&panel.new_passkey("admin-key").await?, "secret");
        let status = panel.register(session(&cookie), &passkey).await?;
        assert_eq!(status, StatusCode::OK);
        check_access(&panel, &cookie, &token, StatusCode::OK).await?;

        // The account compares the start of a session with the deletion.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let confirmation = confirmed(&json!({}), "secret");
        let status = panel
            .delete_passkey(session(&cookie), "admin-key", &confirmation)
            .await?;
        assert_eq!(status, StatusCode::OK);
        check_access(&panel, &cookie, &token, StatusCode::UNAUTHORIZED).await
    })
    .await
}

/// The session and the token both get the status.
async fn check_access(
    panel: &Panel,
    cookie: &str,
    token: &ApiTokenCreated,
    expected: StatusCode,
) -> anyhow::Result<()> {
    for credential in [session(cookie), bearer(token)] {
        let name = credential.0.clone();
        let response = panel
            .send(credential, Method::GET, "/api/proxies", None)
            .await?;
        assert_eq!(response.status(), expected, "{name}");
    }
    Ok(())
}

/// Source: OWASP ASVS 5.0 6.3.1 (protection against password guessing). The check must not let
/// the holder of a session guess the password without the limit of the sign-in page.
#[tokio::test]
async fn wrong_passwords_of_a_passkey_change_are_limited() -> anyhow::Result<()> {
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 2;
    config.admin.login_attempts_reset = Duration::from_secs(60);
    let storage = TestStorage::builder()
        .config(config)
        .account("admin", "secret", Role::Admin, None)
        .build();
    with_storage("passkey-limit", storage, |addr| async move {
        let cookie = admin_session_cookie(addr).await?;
        let client = Client::new();
        let panel = Panel { client, addr };
        let passkey = panel.new_passkey("stolen-key").await?;
        let before = panel.stored(&cookie).await?;
        let attempts = [
            ("first guess", StatusCode::BAD_REQUEST),
            ("second guess", StatusCode::BAD_REQUEST),
            ("secret", StatusCode::TOO_MANY_REQUESTS),
        ];
        for (password, expected) in attempts {
            let body = confirmed(&passkey, password);
            let status = panel.register(session(&cookie), &body).await?;
            assert_eq!(status, expected, "{password}");
            assert_eq!(panel.stored(&cookie).await?, before, "{password}");
        }
        Ok(())
    })
    .await
}

/// Source: OWASP ASVS 5.0 7.5.1 (the re-authentication uses every factor of the account) and RFC
/// 6238 5.2 (a TOTP code works only once). The password alone changes no passkey of an account
/// with TOTP, and neither does the code that the sign-in used.
#[tokio::test]
async fn a_passkey_change_of_a_totp_account_needs_the_code_too() -> anyhow::Result<()> {
    let owner = Account {
        role: Role::Admin,
        passkeys: vec![stored_passkey("owner-key")],
        ..new_account("owner-secret", true)?
    };
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 20;
    let storage = TestStorage::builder()
        .config(config)
        .stored_account("owner", owner.clone())
        .build();
    with_storage("passkey-totp", storage, |addr| async move {
        let client = Client::new();
        let panel = Panel { client, addr };
        let used = current_totp_code(&owner).expect("the account has a TOTP secret");
        let cookie = totp_session(&panel, &used).await?;
        check_missing_codes(&panel, &cookie, &used).await?;

        let mut confirmation = confirmed(&json!({}), "owner-secret");
        confirmation["totp_code"] = json!(next_totp_code(&owner));
        let status = panel
            .delete_passkey(session(&cookie), "owner-key", &confirmation)
            .await?;
        assert_eq!(status, StatusCode::OK);
        Ok(())
    })
    .await
}

fn stored_passkey(id: &str) -> PasskeyCredential {
    PasskeyCredential {
        id: id.into(),
        name: id.into(),
        public_key: String::new(),
        counter: 0,
        created_at: 0,
        origin: None,
    }
}

fn account_with_passkey(password: &str, role: Role, passkey: &str) -> anyhow::Result<Account> {
    Ok(Account {
        role,
        passkeys: vec![stored_passkey(passkey)],
        ..new_account(password, false)?
    })
}

/// Source: the attack that a new password must stop. A person who added an own passkey to the
/// account keeps the access after the owner or an admin sets a new password, because a passkey
/// opens a session without the password. A change of the role alone is no such reset.
#[tokio::test]
async fn a_new_password_removes_the_passkeys_of_the_account() -> anyhow::Result<()> {
    let admin = account_with_passkey("secret", Role::Admin, "admin-key")?;
    let staff = account_with_passkey("staff-secret", Role::Editor, "staff-key")?;
    let storage = TestStorage::builder()
        .stored_account("admin", admin)
        .stored_account("staff", staff)
        .build();
    with_storage("password-passkeys", storage, |addr| async move {
        let client = Client::new();
        let panel = Panel { client, addr };
        let cookie = admin_session_cookie(addr).await?;

        let role = json!({ "role": "viewer" });
        let left = panel.passkeys_after(&cookie, "staff", &role).await?;
        assert_eq!(left, ["admin-key", "staff-key"]);

        let reset = json!({ "role": "viewer", "password": "staff-new-secret" });
        let left = panel.passkeys_after(&cookie, "staff", &reset).await?;
        assert_eq!(left, ["admin-key"]);

        let own = json!({ "role": "admin", "password": "admin-new-secret" });
        let own = confirmed(&own, "secret");
        panel.update_account(&cookie, "admin", &own).await?;
        let cookie = login_when_allowed(addr, "admin", "admin-new-secret").await?;
        assert!(panel.passkeys(&cookie).await?.is_empty());
        Ok(())
    })
    .await
}

/// Signs the owner in with the password and the TOTP code.
async fn totp_session(panel: &Panel, code: &str) -> anyhow::Result<String> {
    let step = session_cookie(panel.addr, "owner", "owner-secret").await?;
    let request = LoginRequest {
        username: "owner".into(),
        method: LoginMethod::Totp { token: code.into() },
        insecure: true,
    };
    let response = panel
        .client
        .post(format!("http://{}/api/login", panel.addr))
        .header(COOKIE, step)
        .json(&request)
        .send()
        .await?
        .error_for_status()?;
    let cookie = response
        .headers()
        .get(SET_COOKIE)
        .ok_or_else(|| anyhow::anyhow!("the sign-in set no session cookie"))?;
    let pair = cookie.to_str()?.split(';').next().unwrap_or_default();
    Ok(pair.to_string())
}

/// The right password without a fresh code adds and deletes no passkey.
async fn check_missing_codes(panel: &Panel, cookie: &str, used: &str) -> anyhow::Result<()> {
    let passkey = confirmed(&panel.new_passkey("stolen-key").await?, "owner-secret");
    let deletion = confirmed(&json!({}), "owner-secret");
    let before = panel.stored(cookie).await?;
    for code in [Value::Null, json!(""), json!("no-code"), json!(used)] {
        let mut added = passkey.clone();
        added["totp_code"] = code.clone();
        let status = panel.register(session(cookie), &added).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{code}");
        let mut deleted = deletion.clone();
        deleted["totp_code"] = code.clone();
        let status = panel
            .delete_passkey(session(cookie), "owner-key", &deleted)
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{code}");
        assert_eq!(panel.stored(cookie).await?, before, "{code}");
    }
    Ok(())
}

/// No token registers the passkey, also with the password of the account. The same request then
/// succeeds with the session, which proves that only the credential of the request was the reason
/// of the refusal.
async fn check_passkey_registration(
    panel: &Panel,
    cookie: &str,
    tokens: [&ApiTokenCreated; 2],
) -> anyhow::Result<()> {
    let passkey = confirmed(&panel.new_passkey("admin-key").await?, "secret");
    let before = panel.stored(cookie).await?;
    for token in tokens {
        let response = panel
            .send(bearer(token), Method::POST, REGISTER, Some(&passkey))
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{}", token.name);
        assert_eq!(panel.stored(cookie).await?, before, "{}", token.name);
    }
    let response = panel
        .send(session(cookie), Method::POST, REGISTER, Some(&passkey))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_ne!(panel.stored(cookie).await?, before);
    Ok(())
}

/// No token deletes the passkey, and the read token neither creates nor deletes an API token.
async fn check_refused_changes(
    panel: &Panel,
    cookie: &str,
    read: &ApiTokenCreated,
    edit: &ApiTokenCreated,
) -> anyhow::Result<()> {
    let passkey = "/api/auth/passkey/admin-key/delete".to_string();
    let confirmation = confirmed(&json!({}), "secret");
    let edit_token = format!("/api/auth/tokens/{}", edit.id);
    let new_token = json!({ "name": "persistent", "scope": "read" });
    let refused = [
        (read, Method::POST, passkey.clone(), Some(&confirmation)),
        (edit, Method::POST, passkey, Some(&confirmation)),
        (read, Method::DELETE, edit_token, None),
        (
            read,
            Method::POST,
            "/api/auth/tokens".to_string(),
            Some(&new_token),
        ),
    ];
    let before = panel.stored(cookie).await?;
    for (token, method, path, body) in refused {
        let response = panel
            .send(bearer(token), method.clone(), &path, body)
            .await?;
        let case = format!("{method} {path} with {}", token.name);
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{case}");
        assert_eq!(panel.stored(cookie).await?, before, "{case}");
    }
    Ok(())
}

/// The command line client creates and revokes tokens with an edit token.
async fn check_edit_token_manages_tokens(
    panel: &Panel,
    edit: &ApiTokenCreated,
) -> anyhow::Result<()> {
    let body = json!({ "name": "short-lived", "scope": "read" });
    let created: ApiTokenCreated = panel
        .send(bearer(edit), Method::POST, "/api/auth/tokens", Some(&body))
        .await?
        .error_for_status()?
        .json()
        .await?;
    let path = format!("/api/auth/tokens/{}", created.id);
    let response = panel
        .send(bearer(edit), Method::DELETE, &path, None)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

/// A viewer account manages its own passkeys in its own session.
async fn check_viewer_session(panel: &Panel) -> anyhow::Result<()> {
    let viewer = login_when_allowed(panel.addr, "viewer", "viewer-secret").await?;
    let passkey = confirmed(&panel.new_passkey("viewer-key").await?, "viewer-secret");
    let status = panel.register(session(&viewer), &passkey).await?;
    assert_eq!(status, StatusCode::OK);
    let confirmation = confirmed(&json!({}), "viewer-secret");
    let status = panel
        .delete_passkey(session(&viewer), "viewer-key", &confirmation)
        .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// Runs every token check in order: sign-in, creation, list, scopes and deletion.
async fn manage_the_tokens(addr: SocketAddr) -> anyhow::Result<()> {
    let client = Client::new();

    // 1. Unauthenticated request to /api/proxies is rejected
    let resp = client
        .get(format!("http://{addr}/api/proxies"))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 2. Sign in as admin
    let cookie = admin_session_cookie(addr).await?;

    // 3. Create a Read-scoped API token
    let read_token = create_token(
        &client,
        addr,
        &cookie,
        "monitoring-script",
        TokenScope::Read,
    )
    .await?;
    assert_eq!(read_token.name, "monitoring-script");
    assert_eq!(read_token.scope, TokenScope::Read);
    assert!(read_token.token.starts_with("r3v_"));

    // 4. Create an Edit-scoped API token
    let edit_token =
        create_token(&client, addr, &cookie, "deploy-pipeline", TokenScope::Edit).await?;
    assert_eq!(read_token.scope, TokenScope::Read);
    assert_eq!(edit_token.scope, TokenScope::Edit);

    // A token that the server never issued opens nothing, while real tokens exist.
    let forged = format!("r3v_{}", "0".repeat(40));
    let status = get_with_token(&client, addr, "/api/proxies", &forged).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    check_token_list(&client, addr, &cookie, &read_token, &edit_token).await?;
    check_token_scopes(&client, addr, &read_token, &edit_token).await?;
    check_hostile_tokens(&client, addr, &edit_token).await?;
    check_deleted_token(&client, addr, &cookie, &read_token).await
}

/// Checks the tokens of a viewer: no edit token, and no deletion of the admin's token.
async fn check_hostile_tokens(
    client: &Client,
    addr: SocketAddr,
    admin_token: &ApiTokenCreated,
) -> anyhow::Result<()> {
    // The scope of a token never raises the role of its account: a viewer gets no edit token.
    let viewer = common::session_cookie(addr, "viewer", "viewer-secret").await?;
    let request = CreateApiTokenRequest {
        name: "viewer-edit".into(),
        scope: TokenScope::Edit,
    };
    let resp = client
        .post(format!("http://{addr}/api/auth/tokens"))
        .header(COOKIE, &viewer)
        .json(&request)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // A viewer cannot delete the token of another account.
    client
        .delete(format!("http://{addr}/api/auth/tokens/{}", admin_token.id))
        .header(COOKIE, &viewer)
        .send()
        .await?;
    let status = get_with_token(client, addr, "/api/proxies", &admin_token.token).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// Creates an API token with the session cookie and checks that the request succeeds.
async fn create_token(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    name: &str,
    scope: TokenScope,
) -> anyhow::Result<ApiTokenCreated> {
    let request = CreateApiTokenRequest {
        name: name.into(),
        scope,
    };
    let resp = client
        .post(format!("http://{addr}/api/auth/tokens"))
        .header(COOKIE, cookie)
        .json(&request)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(resp.json().await?)
}

/// Checks that the token list holds both tokens with their names.
async fn check_token_list(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    read_token: &ApiTokenCreated,
    edit_token: &ApiTokenCreated,
) -> anyhow::Result<()> {
    // 5. List tokens
    let resp = client
        .get(format!("http://{addr}/api/auth/tokens"))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let tokens: Vec<ApiTokenInfo> = resp.json().await?;
    assert_eq!(tokens.len(), 2);
    assert!(
        tokens
            .iter()
            .any(|t| t.id == read_token.id && t.name == "monitoring-script")
    );
    assert!(
        tokens
            .iter()
            .any(|t| t.id == edit_token.id && t.name == "deploy-pipeline")
    );
    Ok(())
}

/// Source: a deleted token gives no access (OWASP A07, session termination). A stream that stays
/// open after the deletion is access: it keeps sending the requests of every proxy to the holder.
#[tokio::test]
async fn a_deleted_token_ends_its_live_request_stream() -> anyhow::Result<()> {
    with_panel("token-stream", |addr| async move {
        let client = Client::new();
        let cookie = session_cookie(addr, "admin", "secret").await?;
        let token = create_token(&client, addr, &cookie, "stream", TokenScope::Read).await?;
        let mut stream = client
            .get(format!("http://{addr}/api/traffic/live"))
            .bearer_auth(&token.token)
            .send()
            .await?
            .error_for_status()?;
        // The server checks the token every two seconds: a valid one keeps its stream.
        assert!(
            !common::stream_ends_within(&mut stream, 3).await?,
            "the stream of a valid token ended"
        );

        let deleted = client
            .delete(format!("http://{addr}/api/auth/tokens/{}", token.id))
            .header(COOKIE, &cookie)
            .send()
            .await?;
        assert_eq!(deleted.status(), StatusCode::OK);
        assert!(
            common::stream_ends_within(&mut stream, 10).await?,
            "the stream stayed open"
        );
        Ok(())
    })
    .await
}

/// Source: a sign-out ends the access of the session (OWASP A07, session termination). The live
/// request stream shows the requests of every proxy, so it must not outlive the session.
#[tokio::test]
async fn a_sign_out_ends_the_live_request_stream_of_the_session() -> anyhow::Result<()> {
    with_panel("session-stream", |addr| async move {
        let client = Client::new();
        let cookie = session_cookie(addr, "viewer", "viewer-secret").await?;
        let mut stream = client
            .get(format!("http://{addr}/api/traffic/live"))
            .header(COOKIE, &cookie)
            .send()
            .await?
            .error_for_status()?;

        let signed_out = client
            .post(format!("http://{addr}/api/logout"))
            .header(COOKIE, &cookie)
            .send()
            .await?;
        assert!(signed_out.status().is_success(), "{}", signed_out.status());
        assert!(
            common::stream_ends_within(&mut stream, 10).await?,
            "the stream stayed open"
        );
        Ok(())
    })
    .await
}

/// Sends a GET request with the bearer token and returns the status.
async fn get_with_token(
    client: &Client,
    addr: SocketAddr,
    path: &str,
    token: &str,
) -> anyhow::Result<StatusCode> {
    Ok(client
        .get(format!("http://{addr}{path}"))
        .bearer_auth(token)
        .send()
        .await?
        .status())
}

/// Checks that the Read token only reads, and that the Edit token changes the proxies and reads
/// the metrics.
async fn check_token_scopes(
    client: &Client,
    addr: SocketAddr,
    read_token: &ApiTokenCreated,
    edit_token: &ApiTokenCreated,
) -> anyhow::Result<()> {
    // 6. Test Read-scoped token: GET /api/proxies works
    let status = get_with_token(client, addr, "/api/proxies", &read_token.token).await?;
    assert_eq!(status, StatusCode::OK);

    // 7. Test Read-scoped token: POST /api/proxies is forbidden (403)
    let proxy_entry =
        common::http_proxy_entry("p1", "port1", r3v3rs3_api::proxy::HttpProxy::default());
    let resp = client
        .post(format!("http://{addr}/api/proxies"))
        .bearer_auth(&read_token.token)
        .json(&proxy_entry)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 8. Test Edit-scoped token: POST /api/proxies passes permission check
    let resp = client
        .post(format!("http://{addr}/api/proxies"))
        .bearer_auth(&edit_token.token)
        .json(&proxy_entry)
        .send()
        .await?;
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);

    // 9. Test /api/metrics with Edit token
    let status = get_with_token(client, addr, "/api/metrics", &edit_token.token).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// Deletes the Read token and checks that it no longer works.
async fn check_deleted_token(
    client: &Client,
    addr: SocketAddr,
    cookie: &str,
    read_token: &ApiTokenCreated,
) -> anyhow::Result<()> {
    // 10. Delete the Read token
    let resp = client
        .delete(format!("http://{addr}/api/auth/tokens/{}", read_token.id))
        .header(COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    // 11. Read token no longer works (401 Unauthorized)
    let status = get_with_token(client, addr, "/api/proxies", &read_token.token).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    Ok(())
}
