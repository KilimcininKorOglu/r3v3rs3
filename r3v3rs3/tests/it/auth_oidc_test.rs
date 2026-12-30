use r3v3rs3_api::{
    policy::{AuthPolicy, OidcAuth},
    proxy::{HttpProxy, Route},
    tls::ClientAuthMode,
};
use reqwest::{
    StatusCode,
    header::{COOKIE, HeaderMap, LOCATION, ORIGIN, SET_COOKIE},
    redirect::Policy,
};
use std::collections::HashMap;

use crate::common;
use crate::ws_test::{check_websocket_origins, counting_ws_server};
use common::{
    TestStorage, alloc_tcp_port, alloc_udp_port, http_port_entry, http_proxy_entry, http_route,
    pki::{Pki, tls_port},
    quic::{H3Client, quic_endpoint, wait_for_quic},
    with_server,
};

fn make_test_jwt(claims_json: &str, secret: &str) -> String {
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let b64 = &base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = b64.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = b64.encode(claims_json);
    let message = format!("{header}.{payload}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(message.as_bytes());
    let sig = b64.encode(mac.finalize().into_bytes());
    format!("{message}.{sig}")
}

/// The S256 challenge of a PKCE verifier (RFC 7636 section 4.2).
fn challenge_of(verifier: &str) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The value of a parameter in a URL query or a form body.
fn parameter(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// The token answers of a provider, with an ID token of `claims`. A provider repeats the `nonce`
/// of the login (OpenID Connect Core 1.0 section 2). This one does not see the login, and
/// r3v3rs3 uses the PKCE challenge as the nonce, so it takes the value from the verifier. A
/// `nonce` in `claims` stays as it is.
fn token_answer(
    claims: &str,
    secret: &str,
) -> impl Fn(&mockito::Request) -> Vec<u8> + Send + Sync + 'static {
    let claims: serde_json::Value = serde_json::from_str(claims).unwrap();
    let secret = secret.to_string();
    move |request| {
        let form = request.utf8_lossy_body().unwrap();
        let mut claims = claims.clone();
        if claims.get("nonce").is_none() {
            let verifier = parameter(&form, "code_verifier").unwrap_or_default();
            claims["nonce"] = challenge_of(&verifier).into();
        }
        let id_token = make_test_jwt(&claims.to_string(), &secret);
        let answer = serde_json::json!({
            "access_token": "mock_access_token",
            "id_token": id_token,
            "token_type": "Bearer"
        });
        answer.to_string().into_bytes()
    }
}

fn oidc_proxy(
    upstream: &str,
    auth_url: String,
    token_url: String,
    allowed_emails: Vec<String>,
) -> HttpProxy {
    HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        upgrade_insecure: false,
        auth: AuthPolicy::Oidc(Box::new(OidcAuth {
            issuer_url: String::new(),
            authorization_url: auth_url,
            token_url,
            userinfo_url: String::new(),
            client_id: "test-client-id".into(),
            client_secret: "test-client-secret".into(),
            client_secret_set: true,
            scopes: vec!["openid".into(), "email".into()],
            allowed_emails,
        })),
        ..Default::default()
    }
}

async fn do_oidc_login(
    client: &reqwest::Client,
    base_url: &str,
) -> anyhow::Result<(String, String)> {
    let resp = client
        .get(format!(
            "{base_url}/.r3v3rs3/auth/oidc/login?redirect=%2Fprotected"
        ))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let cookie_hdr = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            if s.starts_with("r3v3rs3_oidc_state=") {
                Some(s.to_string())
            } else {
                None
            }
        })
        .expect("state cookie must be set");
    let state_val = cookie_hdr
        .split(';')
        .next()
        .unwrap()
        .trim_start_matches("r3v3rs3_oidc_state=");
    let (state_token, _) = state_val.split_once(':').unwrap();
    Ok((state_val.to_string(), state_token.to_string()))
}

async fn do_oidc_callback(
    client: &reqwest::Client,
    base_url: &str,
    state_val: &str,
    state_token: &str,
) -> anyhow::Result<String> {
    let callback_url =
        format!("{base_url}/.r3v3rs3/auth/oidc/callback?code=mock_code_123&state={state_token}");
    let resp = client
        .get(&callback_url)
        .header(COOKIE, format!("r3v3rs3_oidc_state={state_val}"))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let session_cookie = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            if s.starts_with("r3v3rs3_oidc=") && !s.contains("Max-Age=0") {
                Some(s.split(';').next().unwrap().to_string())
            } else {
                None
            }
        })
        .expect("session cookie must be set");
    Ok(session_cookie)
}

#[tokio::test]
async fn oidc_auth_flow_success_and_logout() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut oidc_server = mockito::Server::new_async().await;
    let mut upstream = mockito::Server::new_async().await;

    let auth_endpoint = format!("{}/oauth/authorize", oidc_server.url());
    let token_endpoint = format!("{}/oauth/token", oidc_server.url());

    let token_body = token_answer(
        r#"{"email":"alice@example.com","sub":"sub123","aud":"test-client-id","exp":9999999999}"#,
        "test-client-secret",
    );

    let _mock_token = oidc_server
        .mock("POST", "/oauth/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(token_body)
        .expect(1)
        .create_async()
        .await;

    let mock_upstream = upstream
        .mock("GET", "/protected")
        .match_header("x-forwarded-user", "alice@example.com")
        .match_header("x-forwarded-email", "alice@example.com")
        .with_body("upstream response ok")
        .expect(2)
        .create_async()
        .await;

    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("oidc", &port)])
        .proxies(vec![http_proxy_entry(
            "oidc",
            "oidc",
            oidc_proxy(
                &upstream.url(),
                auth_endpoint.clone(),
                token_endpoint,
                vec!["alice@example.com".into()],
            ),
        )])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        verify_oidc_flow_and_logout(&client, &port, mock_upstream).await
    })
    .await
}

async fn verify_oidc_flow_and_logout(
    client: &reqwest::Client,
    port: &common::TestPort,
    mock_upstream: mockito::Mock,
) -> anyhow::Result<()> {
    let resp = client.get(port.http_url("/protected")).send().await?;
    assert_eq!(resp.status(), StatusCode::FOUND);

    let (state_val, state_token) = do_oidc_login(client, port.http_url("").as_str()).await?;
    let session_cookie =
        do_oidc_callback(client, port.http_url("").as_str(), &state_val, &state_token).await?;

    let resp = client
        .get(port.http_url("/protected"))
        .header(COOKIE, &session_cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await?, "upstream response ok");

    // The identity headers come from the session only: the upstream mock matches only when
    // every value is alice, so a forged value that reaches it fails the request.
    let resp = client
        .get(port.http_url("/protected"))
        .header(COOKIE, &session_cookie)
        .header("x-forwarded-user", "mallory@evil.test")
        .header("x-forwarded-email", "mallory@evil.test")
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    mock_upstream.assert_async().await;
    check_logout(client, port, &session_cookie).await
}

/// Checks that logout needs a same-site POST and ends the session: the old cookie no longer
/// reaches the upstream (OWASP Session Management, session termination).
async fn check_logout(
    client: &reqwest::Client,
    port: &common::TestPort,
    session_cookie: &str,
) -> anyhow::Result<()> {
    let resp = client
        .get(port.http_url("/.r3v3rs3/auth/oidc/logout"))
        .header(COOKIE, session_cookie)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

    let resp_cross = client
        .post(port.http_url("/.r3v3rs3/auth/oidc/logout"))
        .header(COOKIE, session_cookie)
        .header("sec-fetch-site", "cross-site")
        .send()
        .await?;
    assert_eq!(resp_cross.status(), StatusCode::FORBIDDEN);

    let resp_ok = client
        .post(port.http_url("/.r3v3rs3/auth/oidc/logout"))
        .header(COOKIE, session_cookie)
        .send()
        .await?;
    assert_eq!(resp_ok.status(), StatusCode::FOUND);

    let resp = client
        .get(port.http_url("/protected"))
        .header(COOKIE, session_cookie)
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::FOUND,
        "the old session still works"
    );
    Ok(())
}

#[tokio::test]
async fn oidc_auth_flow_disallows_unauthorized_email() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut oidc_server = mockito::Server::new_async().await;
    let upstream = mockito::Server::new_async().await;

    let auth_endpoint = format!("{}/oauth/authorize", oidc_server.url());
    let token_endpoint = format!("{}/oauth/token", oidc_server.url());

    let token_body = token_answer(
        r#"{"email":"stranger@other.com","sub":"sub456","aud":"test-client-id","exp":9999999999}"#,
        "test-client-secret",
    );

    let _mock_token = oidc_server
        .mock("POST", "/oauth/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(token_body)
        .expect(1)
        .create_async()
        .await;

    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("oidc2", &port)])
        .proxies(vec![http_proxy_entry(
            "oidc2",
            "oidc2",
            oidc_proxy(
                &upstream.url(),
                auth_endpoint,
                token_endpoint,
                vec!["*@company.com".into()],
            ),
        )])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;

        let resp = client
            .get(port.http_url("/.r3v3rs3/auth/oidc/login?redirect=%2Fdashboard"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::FOUND);

        let state_cookie_header = resp
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                if s.starts_with("r3v3rs3_oidc_state=") {
                    Some(s.to_string())
                } else {
                    None
                }
            })
            .expect("state cookie must be set");

        let state_val = state_cookie_header
            .split(';')
            .next()
            .unwrap()
            .trim_start_matches("r3v3rs3_oidc_state=");
        let (state_token, _) = state_val.split_once(':').unwrap();

        let callback_url = format!(
            "/.r3v3rs3/auth/oidc/callback?code=mock_code_bad&state={}",
            state_token
        );
        // The visitor reads the pages of a site in the language of the `r3v3rs3_lang` cookie, so
        // the page that refuses the account is Turkish for a Turkish visitor.
        let cookies = format!("r3v3rs3_oidc_state={state_val}; r3v3rs3_lang=tr");
        let resp = client
            .get(port.http_url(&callback_url))
            .header(COOKIE, cookies)
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(clears_state(&resp), "a refused account keeps the cookie");
        let page = resp.text().await?;
        assert!(page.contains("<html lang=\"tr\">"), "{page}");
        assert!(page.contains("bu servisi açma yetkisi yok"), "{page}");
        assert!(!page.contains("not authorized to access"), "{page}");

        Ok(())
    })
    .await
}

/// A mock identity provider whose token endpoint answers `expected` times with an id_token of
/// `claims` signed with `secret`. Returns the server, the token mock and the authorization and
/// token URLs.
async fn token_server(
    claims: &str,
    secret: &str,
    expected: usize,
) -> (mockito::ServerGuard, mockito::Mock, String, String) {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("POST", "/oauth/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(token_answer(claims, secret))
        .expect(expected)
        .create_async()
        .await;
    let auth = format!("{}/oauth/authorize", server.url());
    let token = format!("{}/oauth/token", server.url());
    (server, mock, auth, token)
}

/// A storage with one OIDC proxy on the port that admits alice@example.com.
fn oidc_storage(port: &common::TestPort, auth: String, token: String) -> TestStorage {
    let limit = r3v3rs3_api::app::AdminConfig::default().max_login_attempts;
    limited_oidc_storage(port, auth, token, limit)
}

/// The storage of `oidc_storage` with `limit` as the sign-in limit of an address.
fn limited_oidc_storage(
    port: &common::TestPort,
    auth: String,
    token: String,
    limit: u32,
) -> TestStorage {
    let mut config = r3v3rs3_api::app::AppConfig::default();
    config.admin.max_login_attempts = limit;
    TestStorage::builder()
        .config(config)
        .ports(vec![http_port_entry("oidc3", port)])
        .proxies(vec![http_proxy_entry(
            "oidc3",
            "oidc3",
            oidc_proxy(
                "http://127.0.0.1:1",
                auth,
                token,
                vec!["alice@example.com".into()],
            ),
        )])
        .build()
}

/// Whether the response sets a session cookie of the proxy.
fn sets_session(resp: &reqwest::Response) -> bool {
    resp.headers().get_all(SET_COOKIE).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|s| s.starts_with("r3v3rs3_oidc=") && !s.contains("Max-Age=0"))
    })
}

/// Runs the login and the callback with an id_token of `claims` signed with `secret`, and checks
/// that the proxy refuses it: an error status and no session cookie (OIDC Core 3.1.3.7).
async fn assert_token_refused(claims: &str, secret: &str) -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let (_server, _mock, auth, token) = token_server(claims, secret, 1).await;
    let claims = claims.to_string();
    with_server(oidc_storage(&port, auth, token), |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let (state_val, state_token) = do_oidc_login(&client, base.as_str()).await?;
        let resp = client
            .get(format!(
                "{base}/.r3v3rs3/auth/oidc/callback?code=mock_code_123&state={state_token}"
            ))
            .header(COOKIE, format!("r3v3rs3_oidc_state={state_val}"))
            .send()
            .await?;
        let status = resp.status();
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{status}"
        );
        assert!(!sets_session(&resp), "{claims} got a session");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn oidc_auth_flow_rejects_forged_or_expired_tokens() -> anyhow::Result<()> {
    let claims = |exp: u64| {
        format!(
            r#"{{"email":"alice@example.com","sub":"sub123","aud":"test-client-id","exp":{exp}}}"#
        )
    };
    assert_token_refused(&claims(9_999_999_999), "attacker-secret").await?;
    // Expired in 2001, signed with the right secret.
    assert_token_refused(&claims(1_000_000_000), "test-client-secret").await
}

/// OIDC Core 3.1.3.7 item 3: an id_token issued to another client is refused, even when its
/// signature is valid.
#[tokio::test]
async fn oidc_auth_flow_rejects_a_token_for_another_client() -> anyhow::Result<()> {
    assert_token_refused(
        r#"{"email":"alice@example.com","sub":"sub123","aud":"other-client","exp":9999999999}"#,
        "test-client-secret",
    )
    .await
}

/// OpenID Connect Core 1.0 section 3.1.3.7 item 11 and RFC 9700 section 2.1.1: an ID token of
/// another login, or one that names no login, opens no session. The attack: a stolen code is
/// injected into the login of the attacker at a provider without PKCE support.
#[tokio::test]
async fn an_id_token_of_another_login_is_refused() -> anyhow::Result<()> {
    for nonce in [r#""another-login""#, "null", "7"] {
        let claims = format!(
            r#"{{"email":"alice@example.com","sub":"s","aud":"test-client-id","exp":9999999999,"nonce":{nonce}}}"#
        );
        assert_token_refused(&claims, "test-client-secret").await?;
    }
    Ok(())
}

/// RFC 9700 section 2.1.1: a client must prevent the injection of a stolen authorization code. The
/// login sends a PKCE challenge (RFC 7636 section 4.3) and a `nonce`, both new for each login, and
/// the token request sends the verifier of the challenge.
#[tokio::test]
async fn an_oidc_login_is_bound_to_its_browser() -> anyhow::Result<()> {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let port = alloc_tcp_port().await?;
    let mut server = mockito::Server::new_async().await;
    let (sender, received) = std::sync::mpsc::channel();
    let mock = server
        .mock("POST", "/oauth/token")
        .with_status(400)
        .with_body_from_request(move |request| {
            let body = request.utf8_lossy_body().map(|body| body.into_owned());
            sender.send(body.unwrap_or_default()).unwrap();
            b"{}".to_vec()
        })
        .expect(1)
        .create_async()
        .await;
    let auth = format!("{}/oauth/authorize", server.url());
    let token = format!("{}/oauth/token", server.url());
    with_server(oidc_storage(&port, auth, token), |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let mut logins = Vec::new();
        for _ in 0..2 {
            let url = format!("{base}/.r3v3rs3/auth/oidc/login");
            let login = client.get(url).send().await?;
            let location = url::Url::parse(login.headers()[LOCATION].to_str()?)?;
            let query = location.query().unwrap_or_default().to_string();
            let cookie = extract_set_cookie(&login, "r3v3rs3_oidc_state=");
            let cookie = cookie.split(';').next().unwrap_or_default().to_string();
            logins.push((query, cookie));
        }
        for name in ["code_challenge", "nonce"] {
            let values: Vec<_> = logins.iter().map(|(q, _)| parameter(q, name)).collect();
            assert!(values[0].is_some(), "no {name} in {}", logins[0].0);
            assert_ne!(values[0], values[1], "{name} repeats");
        }
        let (query, cookie) = &logins[0];
        let method = parameter(query, "code_challenge_method");
        assert_eq!(method.as_deref(), Some("S256"));
        let state = parameter(query, "state").unwrap_or_default();
        let callback = format!("{base}/.r3v3rs3/auth/oidc/callback?code=c&state={state}");
        client.get(callback).header(COOKIE, cookie).send().await?;
        mock.assert_async().await;
        let form = received.recv()?;
        let verifier = parameter(&form, "code_verifier").unwrap_or_default();
        assert!((43..=128).contains(&verifier.len()), "{form}");
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(parameter(query, "code_challenge"), Some(challenge));
        Ok(())
    })
    .await
}

/// OIDC Core 3.1.2.7 and RFC 6749 10.12: a callback whose state does not match the state cookie
/// of the browser, or that comes without the cookie, is refused before the code is exchanged.
#[tokio::test]
async fn oidc_callback_rejects_a_wrong_or_missing_state() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let claims =
        r#"{"email":"alice@example.com","sub":"sub123","aud":"test-client-id","exp":9999999999}"#;
    let (_server, token_mock, auth, token) = token_server(claims, "test-client-secret", 0).await;
    with_server(oidc_storage(&port, auth, token), |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let (state_val, state_token) = do_oidc_login(&client, base.as_str()).await?;
        let callback = format!("{base}/.r3v3rs3/auth/oidc/callback?code=mock_code_123&state=");
        let attempts = [
            (format!("{callback}attacker-state"), Some(state_val.clone())),
            (format!("{callback}{state_token}"), None),
        ];
        for (url, cookie) in attempts {
            let mut request = client.get(&url);
            if let Some(cookie) = cookie {
                request = request.header(COOKIE, format!("r3v3rs3_oidc_state={cookie}"));
            }
            let resp = request.send().await?;
            assert!(resp.status().is_client_error(), "{url}: {}", resp.status());
            assert!(!sets_session(&resp), "{url} got a session");
        }
        token_mock.assert_async().await;
        Ok(())
    })
    .await
}

/// The `redirect_uri` that a login response sends to the provider.
fn redirect_uri(headers: &HeaderMap) -> anyhow::Result<Option<String>> {
    let location = headers[LOCATION].to_str()?.parse::<reqwest::Url>()?;
    Ok(location
        .query_pairs()
        .find_map(|(name, value)| (name == "redirect_uri").then(|| value.into_owned())))
}

/// OIDC Core 3.1.2.1: the provider sends the browser back to `redirect_uri`, so it names the port
/// of the site.
#[tokio::test]
async fn oidc_callback_address_holds_the_port_of_the_site() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let provider = "http://127.0.0.1:1";
    let storage = oidc_storage(
        &port,
        format!("{provider}/authorize"),
        format!("{provider}/token"),
    );
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let resp = client
            .get(port.http_url("/.r3v3rs3/auth/oidc/login"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::FOUND);
        let callback = port.http_url("/.r3v3rs3/auth/oidc/callback").to_string();
        assert_eq!(redirect_uri(resp.headers())?, Some(callback));
        Ok(())
    })
    .await
}

/// RFC 9114 3.1: HTTP/3 serves `https` addresses, so the provider gets an `https` callback address.
#[tokio::test]
async fn oidc_callback_address_over_http3_is_an_https_address() -> anyhow::Result<()> {
    let pki = Pki::new();
    let port = alloc_udp_port().await?;
    let provider = "http://127.0.0.1:1";
    let proxy = oidc_proxy(
        provider,
        format!("{provider}/authorize"),
        format!("{provider}/token"),
        vec![],
    );
    let entry = tls_port(
        "h3",
        port.multiaddr_quic_https(),
        ClientAuthMode::Off,
        vec![],
    );
    let storage = TestStorage::builder()
        .ports(vec![entry])
        .proxies(vec![http_proxy_entry("oidc", "h3", proxy)])
        .certs(pki.certs())
        .build();
    with_server(storage, |_| async move {
        let endpoint = quic_endpoint(&pki.root, None)?;
        let addr = port.socket_addr();
        wait_for_quic(&endpoint, addr, "localhost").await?;
        let mut client = H3Client::connect(&endpoint, addr, "localhost").await?;
        let login = port.https_url("/.r3v3rs3/auth/oidc/login");
        let mut stream = client.get(login.as_str(), &[]).await?;
        let resp = stream.recv_response().await?;
        assert_eq!(resp.status(), StatusCode::FOUND);
        let callback = port.https_url("/.r3v3rs3/auth/oidc/callback").to_string();
        assert_eq!(redirect_uri(resp.headers())?, Some(callback));
        Ok(())
    })
    .await
}

/// RFC 6454 4: the port is a part of the origin, so only a page of the site itself signs a
/// visitor out. A refused request keeps the session.
#[tokio::test]
async fn oidc_logout_accepts_only_the_origin_of_the_site() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let claims =
        r#"{"email":"alice@example.com","sub":"sub123","aud":"test-client-id","exp":9999999999}"#;
    let (_server, _mock, auth, token) = token_server(claims, "test-client-secret", 1).await;
    with_server(oidc_storage(&port, auth, token), |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let (state_val, state_token) = do_oidc_login(&client, base.as_str()).await?;
        let session = do_oidc_callback(&client, base.as_str(), &state_val, &state_token).await?;

        let own_origin = base.origin().ascii_serialization();
        // The upstream is closed: a request with a session gets 502, one without goes to the login.
        let refused = (StatusCode::FORBIDDEN, StatusCode::BAD_GATEWAY);
        for (origin, (logout, page)) in [
            ("http://localhost:1", refused),
            ("http://localhost", refused),
            (own_origin.as_str(), (StatusCode::FOUND, StatusCode::FOUND)),
        ] {
            let resp = client
                .post(port.http_url("/.r3v3rs3/auth/oidc/logout"))
                .header(COOKIE, &session)
                .header(ORIGIN, origin)
                .send()
                .await?;
            assert_eq!(resp.status(), logout, "{origin}");
            let resp = client
                .get(port.http_url("/protected"))
                .header(COOKIE, &session)
                .send()
                .await?;
            assert_eq!(resp.status(), page, "the session after {origin}");
        }
        Ok(())
    })
    .await
}

/// The sources are at `check_websocket_origins`.
#[tokio::test]
async fn an_oidc_route_refuses_a_websocket_of_another_origin() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let (upstream, handshakes) = counting_ws_server().await?;
    let claims =
        r#"{"email":"alice@example.com","sub":"s","aud":"test-client-id","exp":9999999999}"#;
    let (_server, _mock, auth, token) = token_server(claims, "test-client-secret", 1).await;
    let proxy = oidc_proxy(upstream.http_url("/").as_str(), auth, token, vec![]);
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("oidcws", &port)])
        .proxies(vec![http_proxy_entry("oidcws", "oidcws", proxy)])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let (state_val, state_token) = do_oidc_login(&client, base.as_str()).await?;
        let session = do_oidc_callback(&client, base.as_str(), &state_val, &state_token).await?;
        check_websocket_origins(&port, &session, &handshakes).await
    })
    .await
}

fn extract_set_cookie(resp: &reqwest::Response, prefix: &str) -> String {
    for val in resp.headers().get_all(SET_COOKIE) {
        if let Ok(s) = val.to_str()
            && s.starts_with(prefix)
            && (!prefix.ends_with('=') || !s.contains("Max-Age=0"))
        {
            return s.to_string();
        }
    }
    panic!("cookie {prefix} not found");
}

#[tokio::test]
async fn oidc_cookie_scoped_to_base_path_and_stripped_on_unprotected_route() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut oidc_server = mockito::Server::new_async().await;
    let mut upstream = mockito::Server::new_async().await;

    let auth_endpoint = format!("{}/oauth/authorize", oidc_server.url());
    let token_endpoint = format!("{}/oauth/token", oidc_server.url());

    let token_body = token_answer(
        r#"{"email":"bob@example.com","sub":"sub456","aud":"test-client-id","exp":9999999999}"#,
        "test-client-secret",
    );

    let _mock_token = oidc_server
        .mock("POST", "/oauth/token")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body_from_request(token_body)
        .expect(1)
        .create_async()
        .await;

    let mock_public = upstream
        .mock("GET", "/hello")
        .match_header("cookie", "legit=true")
        .with_body("public response ok")
        .expect(1)
        .create_async()
        .await;

    let mut internal_route = http_route("/internal", &upstream.url(), None);
    internal_route.auth = Some(AuthPolicy::Oidc(Box::new(OidcAuth {
        issuer_url: String::new(),
        authorization_url: auth_endpoint,
        token_url: token_endpoint,
        userinfo_url: String::new(),
        client_id: "test-client-id".into(),
        client_secret: "test-client-secret".into(),
        client_secret_set: true,
        scopes: vec!["openid".into(), "email".into()],
        allowed_emails: vec!["bob@example.com".into()],
    })));

    let public_route = http_route("/public", &upstream.url(), None);

    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![internal_route, public_route],
        ..Default::default()
    };

    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("oidcscp", &port)])
        .proxies(vec![http_proxy_entry("oidcscp", "oidcscp", proxy)])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;

        let login_url = format!(
            "{}/internal/.r3v3rs3/auth/oidc/login?redirect=%2Finternal%2Fsecret",
            port.http_url("")
        );
        let resp = client.get(&login_url).send().await?;
        assert_eq!(resp.status(), StatusCode::FOUND);
        let state_hdr = extract_set_cookie(&resp, "r3v3rs3_oidc_state=");
        assert!(
            state_hdr.contains("Path=/internal"),
            "state cookie must be scoped: {state_hdr}"
        );

        let state_val = state_hdr
            .split(';')
            .next()
            .unwrap()
            .trim_start_matches("r3v3rs3_oidc_state=");
        let (state_token, _) = state_val.split_once(':').unwrap();

        let callback_url = format!(
            "{}/internal/.r3v3rs3/auth/oidc/callback?code=mock_code_123&state={state_token}",
            port.http_url("")
        );
        let resp = client
            .get(&callback_url)
            .header(COOKIE, format!("r3v3rs3_oidc_state={state_val}"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let session_hdr = extract_set_cookie(&resp, "r3v3rs3_oidc=");
        assert!(
            session_hdr.contains("Path=/internal"),
            "session cookie must be scoped: {session_hdr}"
        );

        let resp = client
            .get(port.http_url("/public/hello"))
            .header(COOKIE, "r3v3rs3_oidc=leaked_proxy_token; legit=true")
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await?, "public response ok");
        mock_public.assert_async().await;

        Ok(())
    })
    .await
}

/// BUG-465: an OIDC session minted by one proxy is refused by another proxy on the same host, and
/// still works on its own proxy. Safe session management: a proxy session is usable only where it
/// was created.
#[tokio::test]
async fn an_oidc_session_is_bound_to_the_proxy_that_created_it() -> anyhow::Result<()> {
    let port_a = alloc_tcp_port().await?;
    let port_b = alloc_tcp_port().await?;
    let claims =
        r#"{"email":"alice@example.com","sub":"s","aud":"test-client-id","exp":9999999999}"#;
    let (_server, _mock, auth, token) = token_server(claims, "test-client-secret", 1).await;
    let mut upstream = mockito::Server::new_async().await;
    let up = upstream
        .mock("GET", "/protected")
        .with_body("ok")
        .expect(2)
        .create_async()
        .await;
    // Two OIDC proxies, same host, identical provider config, different proxy ids.
    let make = || {
        oidc_proxy(
            &upstream.url(),
            auth.clone(),
            token.clone(),
            vec!["alice@example.com".into()],
        )
    };
    let storage = TestStorage::builder()
        .ports(vec![
            http_port_entry("pa", &port_a),
            http_port_entry("pb", &port_b),
        ])
        .proxies(vec![
            http_proxy_entry("proxya", "pa", make()),
            http_proxy_entry("proxyb", "pb", make()),
        ])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        verify_cross_proxy(&client, &port_a, &port_b).await
    })
    .await?;
    up.assert_async().await;
    Ok(())
}

/// Mints a session on proxy A, then checks that proxy B on the same host refuses the cookie while
/// proxy A still accepts it.
async fn verify_cross_proxy(
    client: &reqwest::Client,
    port_a: &common::TestPort,
    port_b: &common::TestPort,
) -> anyhow::Result<()> {
    let base = port_a.http_url("");
    let (state_val, state_token) = do_oidc_login(client, base.as_str()).await?;
    let session = do_oidc_callback(client, base.as_str(), &state_val, &state_token).await?;

    let resp = client
        .get(port_a.http_url("/protected"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = client
        .get(port_b.http_url("/protected"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::FOUND,
        "another proxy accepted the session"
    );

    let resp = client
        .get(port_a.http_url("/protected"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "the refusal ended the session"
    );
    Ok(())
}

/// BUG-465: two routes of one proxy may carry different OIDC configs. A session minted on one route
/// is refused by the other, because the binding carries a fingerprint of the provider config.
#[tokio::test]
async fn an_oidc_session_is_bound_to_the_config_of_its_route() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let claims = r#"{"email":"alice@example.com","sub":"s","aud":"client-a","exp":9999999999}"#;
    let (_server, _mock, auth, token) = token_server(claims, "test-client-secret", 1).await;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", mockito::Matcher::Any)
        .with_body("ok")
        .create_async()
        .await;
    let route_a = oidc_route("/a", &upstream.url(), "client-a", &auth, &token);
    let route_b = oidc_route("/b", &upstream.url(), "client-b", &auth, &token);
    let proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![route_a, route_b],
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("pr", &port)])
        .proxies(vec![http_proxy_entry("pxr", "pr", proxy)])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        verify_cross_route(&client, &port).await
    })
    .await
}

/// Builds a route whose OIDC override uses `client_id` and admits alice@example.com.
fn oidc_route(
    prefix: &str,
    upstream: &str,
    client_id: &str,
    auth_url: &str,
    token_url: &str,
) -> Route {
    let mut route = http_route(prefix, upstream, None);
    route.auth = Some(AuthPolicy::Oidc(Box::new(OidcAuth {
        issuer_url: String::new(),
        authorization_url: auth_url.to_string(),
        token_url: token_url.to_string(),
        userinfo_url: String::new(),
        client_id: client_id.into(),
        client_secret: "test-client-secret".into(),
        client_secret_set: true,
        scopes: vec!["openid".into(), "email".into()],
        allowed_emails: vec!["alice@example.com".into()],
    })));
    route
}

/// Mints a session under route `/a`, then checks that route `/b` refuses it and `/a` keeps it.
async fn verify_cross_route(
    client: &reqwest::Client,
    port: &common::TestPort,
) -> anyhow::Result<()> {
    let base = port.http_url("");
    let session = oidc_session_under(client, base.as_str(), "/a").await?;

    let resp = client
        .get(port.http_url("/a/x"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_ne!(
        resp.status(),
        StatusCode::FOUND,
        "the route refused its own session"
    );

    let resp = client
        .get(port.http_url("/b/x"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::FOUND,
        "a route accepted another config's session"
    );
    Ok(())
}

/// Runs the login and callback under a route prefix and returns the `r3v3rs3_oidc` cookie.
async fn oidc_session_under(
    client: &reqwest::Client,
    base: &str,
    prefix: &str,
) -> anyhow::Result<String> {
    let resp = client
        .get(format!(
            "{base}{prefix}/.r3v3rs3/auth/oidc/login?redirect=%2F"
        ))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let hdr = extract_set_cookie(&resp, "r3v3rs3_oidc_state=");
    let state_val = hdr
        .split(';')
        .next()
        .unwrap()
        .trim_start_matches("r3v3rs3_oidc_state=");
    let (state_token, _) = state_val.split_once(':').unwrap();
    let resp = client
        .get(format!(
            "{base}{prefix}/.r3v3rs3/auth/oidc/callback?code=c&state={state_token}"
        ))
        .header(COOKIE, format!("r3v3rs3_oidc_state={state_val}"))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    Ok(extract_set_cookie(&resp, "r3v3rs3_oidc=")
        .split(';')
        .next()
        .unwrap()
        .to_string())
}

/// BUG-465: a panel session token is bound to its `Session` authenticator, so it is refused when
/// replayed under the OIDC cookie name on an OIDC proxy with an empty allowlist.
#[tokio::test]
async fn a_panel_session_token_is_refused_as_an_oidc_cookie() -> anyhow::Result<()> {
    let port_s = alloc_tcp_port().await?;
    let port_o = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", mockito::Matcher::Any)
        .with_body("ok")
        .create_async()
        .await;
    let session_proxy = HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        auth: AuthPolicy::Session,
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![
            http_port_entry("ps", &port_s),
            http_port_entry("po", &port_o),
        ])
        .proxies(vec![
            http_proxy_entry("pxs", "ps", session_proxy),
            http_proxy_entry(
                "pxo",
                "po",
                oidc_proxy(
                    "http://127.0.0.1:1",
                    "http://127.0.0.1:1/a".into(),
                    "http://127.0.0.1:1/t".into(),
                    vec![],
                ),
            ),
        ])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        verify_session_as_oidc(&client, &port_s, &port_o).await
    })
    .await
}

/// Signs in to the Session proxy, then replays the token under the OIDC cookie name on the OIDC
/// proxy and checks it is refused while the panel session stays valid.
async fn verify_session_as_oidc(
    client: &reqwest::Client,
    port_s: &common::TestPort,
    port_o: &common::TestPort,
) -> anyhow::Result<()> {
    let resp = client
        .post(port_s.http_url("/.r3v3rs3/auth/login"))
        .form(&[("username", "admin"), ("password", "secret")])
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let session = resp.headers()[SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let raw = session.strip_prefix("r3v3rs3_session=").unwrap();

    let resp = client
        .get(port_o.http_url("/x"))
        .header(COOKIE, format!("r3v3rs3_oidc={raw}"))
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::FOUND,
        "the OIDC proxy accepted a panel session token"
    );

    let resp = client
        .get(port_s.http_url("/"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_ne!(
        resp.status(),
        StatusCode::FOUND,
        "the refusal ended the session"
    );
    Ok(())
}

/// BUG-465: with nested OIDC routes a browser may send several `r3v3rs3_oidc` cookies. A wrong
/// value before the valid one must not lock the visitor out of a login loop.
#[tokio::test]
async fn a_second_oidc_cookie_does_not_cause_a_login_loop() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let claims =
        r#"{"email":"alice@example.com","sub":"s","aud":"test-client-id","exp":9999999999}"#;
    let (_server, _mock, auth, token) = token_server(claims, "test-client-secret", 1).await;
    let mut upstream = mockito::Server::new_async().await;
    let up = upstream
        .mock("GET", "/protected")
        .with_body("ok")
        .expect(1)
        .create_async()
        .await;
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("pc", &port)])
        .proxies(vec![http_proxy_entry(
            "pxc",
            "pc",
            oidc_proxy(
                &upstream.url(),
                auth,
                token,
                vec!["alice@example.com".into()],
            ),
        )])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let base = port.http_url("");
        let (state_val, state_token) = do_oidc_login(&client, base.as_str()).await?;
        let session = do_oidc_callback(&client, base.as_str(), &state_val, &state_token).await?;
        let raw = session.strip_prefix("r3v3rs3_oidc=").unwrap();
        let resp = client
            .get(port.http_url("/protected"))
            .header(
                COOKIE,
                format!("r3v3rs3_oidc=junk-token; r3v3rs3_oidc={raw}"),
            )
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        Ok(())
    })
    .await?;
    up.assert_async().await;
    Ok(())
}

/// The attack: a link to the sign-in endpoint with `redirect=/a;Domain=example.com` adds a
/// `Domain` attribute to the state cookie, so the browser sends it to the parent domain.
/// Source: RFC 6265 section 4.1.1, a cookie value holds no `;`. The target itself is a valid
/// path of the same host, so the sign-in still ends there.
#[tokio::test]
async fn the_redirect_target_adds_no_attribute_to_the_state_cookie() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut oidc_server = mockito::Server::new_async().await;
    let token_body = token_answer(
        r#"{"email":"alice@example.com","sub":"s1","aud":"test-client-id","exp":9999999999}"#,
        "test-client-secret",
    );
    let _token = oidc_server
        .mock("POST", "/oauth/token")
        .with_header("content-type", "application/json")
        .with_body_from_request(token_body)
        .create_async()
        .await;
    let proxy = oidc_proxy(
        "http://127.0.0.1:9/",
        format!("{}/oauth/authorize", oidc_server.url()),
        format!("{}/oauth/token", oidc_server.url()),
        Vec::new(),
    );
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("oidcinj", &port)])
        .proxies(vec![http_proxy_entry("oidcinj", "oidcinj", proxy)])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login = "/.r3v3rs3/auth/oidc/login?redirect=%2Fa%3BDomain%3Dexample.com%3Fx%3D1";
        let resp = client.get(port.http_url(login)).send().await?;
        assert_eq!(resp.status(), StatusCode::FOUND);
        let cookie = extract_set_cookie(&resp, "r3v3rs3_oidc_state=");
        let mut parts = cookie.split("; ");
        let state_val = parts
            .next()
            .unwrap()
            .trim_start_matches("r3v3rs3_oidc_state=");
        let attributes: Vec<&str> = parts.collect();
        assert_eq!(
            attributes,
            ["Path=/", "Max-Age=300", "HttpOnly", "SameSite=Lax"]
        );
        let (state_token, _) = state_val.split_once(':').unwrap();
        let callback = format!("/.r3v3rs3/auth/oidc/callback?code=c&state={state_token}");
        let resp = client
            .get(port.http_url(&callback))
            .header(COOKIE, format!("r3v3rs3_oidc_state={state_val}"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(resp.headers()[LOCATION], "/a;Domain=example.com?x=1");
        Ok(())
    })
    .await
}

/// Whether the response ends the state cookie of the sign-in.
fn clears_state(resp: &reqwest::Response) -> bool {
    resp.headers().get_all(SET_COOKIE).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|s| s.starts_with("r3v3rs3_oidc_state=;") && s.contains("Max-Age=0"))
    })
}

/// Sends a callback whose state cookie the client wrote itself, with the code `code`.
async fn forged_callback(
    client: &reqwest::Client,
    port: &common::TestPort,
    code: usize,
) -> reqwest::Result<reqwest::Response> {
    let callback = format!("/.r3v3rs3/auth/oidc/callback?code=guess{code}&state=forged");
    client
        .get(port.http_url(&callback))
        .header(COOKIE, "r3v3rs3_oidc_state=forged:verifier:%2F")
        .send()
        .await
}

/// The attack: a client needs no sign-in to call the callback, because it writes the state cookie
/// itself. Each callback with an invented code makes the server ask the provider, so the
/// exchanges that the provider refused (RFC 6749 section 5.2, `invalid_grant` with 400) have the
/// sign-in limit of the address. Every answer also ends the state cookie, which is for one
/// callback (OWASP ASVS 3.5, single-use state).
#[tokio::test]
async fn refused_oidc_exchanges_of_an_address_have_a_limit() -> anyhow::Result<()> {
    const LIMIT: usize = 3;
    let port = alloc_tcp_port().await?;
    let mut provider = mockito::Server::new_async().await;
    let token_mock = provider
        .mock("POST", "/oauth/token")
        .with_status(400)
        .with_header("content-type", "application/json")
        .with_body(r#"{"error":"invalid_grant"}"#)
        .expect(LIMIT)
        .create_async()
        .await;
    let auth = format!("{}/oauth/authorize", provider.url());
    let token = format!("{}/oauth/token", provider.url());
    let storage = limited_oidc_storage(&port, auth, token, LIMIT as u32);
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let wrong_state = client
            .get(port.http_url("/.r3v3rs3/auth/oidc/callback?code=c&state=other"))
            .header(COOKIE, "r3v3rs3_oidc_state=forged:verifier:%2F")
            .send()
            .await?;
        assert_eq!(wrong_state.status(), StatusCode::BAD_REQUEST);
        assert!(clears_state(&wrong_state), "a wrong state keeps the cookie");
        for code in 0..LIMIT {
            let resp = forged_callback(&client, &port, code).await?;
            assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
            assert!(clears_state(&resp), "a refused code keeps the cookie");
        }
        let blocked = forged_callback(&client, &port, LIMIT).await?;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            clears_state(&blocked),
            "a blocked callback keeps the cookie"
        );
        assert!(!sets_session(&blocked));
        // RFC 6585 section 4: the answer names the seconds until the sign-in limit ends.
        let reset = r3v3rs3_api::app::AdminConfig::default().login_attempts_reset;
        let wait: u64 = blocked.headers()["retry-after"].to_str()?.parse()?;
        let reset = reset.as_secs();
        assert!((reset - 60..=reset).contains(&wait), "{wait}");
        // The blocked callback sent no request to the provider.
        token_mock.assert_async().await;
        Ok(())
    })
    .await
}

/// A token endpoint that accepts every connection and never answers. Returns its URL and the
/// number of the connections it accepted.
async fn silent_token_endpoint()
-> anyhow::Result<(String, std::sync::Arc<std::sync::atomic::AtomicUsize>)> {
    use std::sync::atomic::Ordering;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/oauth/token", listener.local_addr()?);
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = accepted.clone();
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            open.push(stream);
        }
    });
    Ok((url, accepted))
}

/// The attack: many callbacks at the same time, before the provider refused one of them. The
/// exchanges that still run count for the limit of the address, so the server holds at most
/// that many requests to the provider open for one client.
#[tokio::test]
async fn concurrent_oidc_exchanges_of_an_address_have_a_limit() -> anyhow::Result<()> {
    const LIMIT: usize = 3;
    const CALLBACKS: usize = 8;
    let port = alloc_tcp_port().await?;
    let (token, accepted) = silent_token_endpoint().await?;
    let auth = token.replace("/oauth/token", "/oauth/authorize");
    let storage = limited_oidc_storage(&port, auth, token, LIMIT as u32);
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(std::time::Duration::from_secs(2))
            .build()?;
        let callbacks = (0..CALLBACKS).map(|code| forged_callback(&client, &port, code));
        let answers = futures::future::join_all(callbacks).await;
        let blocked = answers
            .iter()
            .filter(|answer| {
                answer
                    .as_ref()
                    .is_ok_and(|resp| resp.status() == StatusCode::TOO_MANY_REQUESTS)
            })
            .count();
        let exchanges = accepted.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(exchanges, LIMIT, "requests that reached the provider");
        assert_eq!(blocked, CALLBACKS - LIMIT, "callbacks that got 429");
        Ok(())
    })
    .await
}
