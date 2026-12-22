use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use r3v3rs3::{admin::start_admin, config::new_appinfo, log::DatabaseLayer};
use r3v3rs3_api::auth::{ApiTokenCreated, ApiTokenInfo, CreateApiTokenRequest, TokenScope};
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderName};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{
    TestStorage, admin_session_cookie, alloc_tcp_port, login_when_allowed, wait_for_listener,
    with_server,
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
    let dir = std::env::temp_dir().join(format!("r3v3rs3-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let addr = alloc_tcp_port().await?.socket_addr();
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .account(
            "viewer",
            "viewer-secret",
            r3v3rs3_api::auth::Role::Viewer,
            None,
        )
        .build();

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

    /// A registration request that the server accepts: a new P-256 key and the client data of a
    /// fresh challenge. The challenge endpoint shares the rate limit of the sign-in.
    async fn new_passkey(&self, id: &str) -> anyhow::Result<Value> {
        let url = format!("http://{}/api/auth/passkey/challenge", self.addr);
        let challenge: Value = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let response = self.client.get(&url).send().await?;
                if response.status() != StatusCode::TOO_MANY_REQUESTS {
                    return anyhow::Ok(response.error_for_status()?.json().await?);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await??;
        let client_data = json!({
            "type": "webauthn.create",
            "challenge": challenge["challenge"],
            "origin": "http://localhost",
        });
        let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING)?;
        Ok(json!({
            "name": id,
            "credential_id": id,
            "public_key": URL_SAFE_NO_PAD.encode(key.public_key().as_ref()),
            "client_data_json": URL_SAFE_NO_PAD.encode(client_data.to_string()),
        }))
    }
}

const REGISTER: &str = "/api/auth/passkey/register";

/// No token registers the passkey. The same request then succeeds with the session, which proves
/// that only the credential of the request was the reason of the refusal.
async fn check_passkey_registration(
    panel: &Panel,
    cookie: &str,
    tokens: [&ApiTokenCreated; 2],
) -> anyhow::Result<()> {
    let passkey = panel.new_passkey("admin-key").await?;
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
    let passkey = "/api/auth/passkey/admin-key".to_string();
    let edit_token = format!("/api/auth/tokens/{}", edit.id);
    let new_token = json!({ "name": "persistent", "scope": "read" });
    let refused = [
        (read, Method::DELETE, passkey.clone(), None),
        (edit, Method::DELETE, passkey, None),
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
    let passkey = panel.new_passkey("viewer-key").await?;
    let response = panel
        .send(session(&viewer), Method::POST, REGISTER, Some(&passkey))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let path = "/api/auth/passkey/viewer-key";
    let response = panel
        .send(session(&viewer), Method::DELETE, path, None)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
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
