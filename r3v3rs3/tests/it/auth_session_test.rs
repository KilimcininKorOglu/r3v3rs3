use r3v3rs3::{
    config::{
        account::{current_totp_code, new_account},
        storage::Storage,
    },
    server::{ServerChannels, rpc::accounts::UpdateAccount},
};
use r3v3rs3_api::{
    app::AppConfig,
    auth::{Account, AccountUpdate, Role},
    error::Error,
    i18n::Locale,
    id::ShortId,
    policy::AuthPolicy,
    proxy::HttpProxy,
};
use reqwest::{
    StatusCode,
    header::{COOKIE, HOST, LOCATION, ORIGIN, SET_COOKIE},
    redirect::Policy,
};
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};
use url::Url;

use crate::common;
use crate::ws_test::{check_websocket_origins, counting_ws_server};
use common::{
    TestPort, TestStorage, alloc_tcp_port, call, http_port_entry, http_proxy_entry, http_route,
    with_server,
};

#[tokio::test]
async fn session_auth_signs_clients_in_with_panel_accounts() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    let mock_private = upstream
        .mock("GET", "/private?page=1")
        .match_header("cookie", "theme=dark")
        .with_body("private")
        .expect(1)
        .create_async()
        .await;

    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 2;
    config.admin.login_attempts_reset = Duration::from_secs(60);

    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([
            ("admin".to_string(), "secret".to_string()),
            ("other".to_string(), "secret".to_string()),
        ]))
        .ports(vec![http_port_entry("session", &port)])
        .proxies(vec![http_proxy_entry(
            "proxy1",
            "session",
            HttpProxy {
                routes: vec![http_route("/", &upstream.url(), None)],
                upgrade_insecure: false,
                auth: AuthPolicy::Session,
                ..Default::default()
            },
        )])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");

        check_unauthenticated_requests(&client, &port).await?;
        check_login_page(&client, &login_url).await?;
        check_failed_sign_ins(&client, &login_url).await?;
        let session = sign_in_with_redirect(&client, &login_url).await?;
        check_session_forwarding(&client, &port, &session).await?;
        check_foreign_redirect_and_logout(&client, &port, &login_url, &session).await
    })
    .await?;

    mock_private.assert_async().await;
    Ok(())
}

/// The attack: a client without an account opens sign-ins for a known username and hangs up before
/// the answer. Every client behind the same address must still be able to sign in as that account.
#[tokio::test]
async fn a_sign_in_that_hangs_up_does_not_lock_the_account() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let upstream = mockito::Server::new_async().await;
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 2;
    config.admin.login_attempts_reset = Duration::from_secs(60);
    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![http_port_entry("hangup", &port)])
        .proxies(vec![http_proxy_entry(
            "hangup",
            "hangup",
            HttpProxy {
                routes: vec![http_route("/", &upstream.url(), None)],
                upgrade_insecure: false,
                auth: AuthPolicy::Session,
                ..Default::default()
            },
        )])
        .build();
    let accounts = storage.clone();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        for _ in 0..2 {
            let request = client
                .post(login_url.clone())
                .form(&[("username", "admin"), ("password", "wrong")]);
            accounts.hang_up_during_check(request).await?;
        }
        sign_in_with_redirect(&client, &login_url).await?;
        Ok(())
    })
    .await
}

/// The requirement: only a wrong credential uses up an attempt. A server that cannot read its
/// accounts answers with a server error (RFC 9110 15.6.4), the same for an account that exists and
/// one that does not, and does not lock the owners out.
#[tokio::test]
async fn a_failed_account_check_is_no_failed_sign_in() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let upstream = mockito::Server::new_async().await;
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 1;
    config.admin.login_attempts_reset = Duration::from_secs(60);
    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![http_port_entry("check", &port)])
        .proxies(vec![http_proxy_entry(
            "check",
            "check",
            HttpProxy {
                routes: vec![http_route("/", &upstream.url(), None)],
                upgrade_insecure: false,
                auth: AuthPolicy::Session,
                ..Default::default()
            },
        )])
        .build();
    let accounts = storage.clone();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        accounts
            .set_verify_error(Some(Error::FailedToLoadAccounts))
            .await;
        for username in ["admin", "nobody"] {
            let resp = client
                .post(login_url.clone())
                .form(&[("username", username), ("password", "secret")])
                .send()
                .await?;
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{username}");
            assert!(!resp.headers().contains_key(SET_COOKIE), "{username}");
        }
        accounts.set_verify_error(None).await;
        sign_in_with_redirect(&client, &login_url).await?;
        Ok(())
    })
    .await
}

/// Checks that a GET request is sent to the sign-in page and that another method fails.
async fn check_unauthenticated_requests(
    client: &reqwest::Client,
    port: &TestPort,
) -> anyhow::Result<()> {
    let resp = client.get(port.http_url("/private?page=1")).send().await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()[LOCATION],
        "/.r3v3rs3/auth/login?redirect=%2Fprivate%3Fpage%3D1"
    );

    let resp = client.post(port.http_url("/private")).send().await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

/// Checks the sign-in page, and that it uses the language and the theme of the WebUI cookies.
async fn check_login_page(client: &reqwest::Client, login_url: &Url) -> anyhow::Result<()> {
    let resp = client.get(login_url.clone()).send().await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.text().await?;
    assert!(body.contains(r#"name="password""#));
    assert!(body.contains(r#"<html lang="en">"#), "{body}");

    // The sign-in page uses the language and the theme that the WebUI stores in cookies.
    let resp = client
        .get(login_url.clone())
        .header(COOKIE, "r3v3rs3_lang=tr; r3v3rs3_theme=light")
        .send()
        .await?;
    let body = resp.text().await?;
    assert!(
        body.contains(r#"<html lang="tr" data-theme="light">"#),
        "{body}"
    );
    assert!(body.contains(&format!("<h1>{}</h1>", Locale::Tr.t("login.title"))));
    Ok(())
}

/// Checks the limit of failed sign-ins and the localized error of a wrong password.
async fn check_failed_sign_ins(client: &reqwest::Client, login_url: &Url) -> anyhow::Result<()> {
    // Failed sign-ins are limited for each client IP address and username.
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let resp = client
            .post(login_url.clone())
            .form(&[("username", "other"), ("password", "wrong")])
            .send()
            .await?;
        assert_eq!(resp.status(), status);
    }

    let resp = client
        .post(login_url.clone())
        .header(COOKIE, "r3v3rs3_lang=tr")
        .form(&[("username", "admin"), ("password", "wrong")])
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        resp.text()
            .await?
            .contains(Locale::Tr.t("login.invalid_credentials"))
    );
    Ok(())
}

/// Signs in with a redirect, checks the session cookie attributes, and returns the session cookie.
async fn sign_in_with_redirect(
    client: &reqwest::Client,
    login_url: &Url,
) -> anyhow::Result<String> {
    let resp = client
        .post(login_url.clone())
        .form(&[
            ("username", "admin"),
            ("password", "secret"),
            ("redirect", "/private?page=1"),
        ])
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()[LOCATION], "/private?page=1");
    let set_cookie = resp.headers()[SET_COOKIE].to_str()?;
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Lax"));
    assert!(!set_cookie.contains("Domain"));
    Ok(set_cookie.split(';').next().unwrap_or_default().to_string())
}

/// Checks that the upstream server gets the other cookies, and that the session is valid only on
/// its own host.
async fn check_session_forwarding(
    client: &reqwest::Client,
    port: &TestPort,
    session: &str,
) -> anyhow::Result<()> {
    // The upstream server receives the other cookies without the session cookie.
    let resp = client
        .get(port.http_url("/private?page=1"))
        .header(COOKIE, format!("theme=dark; {session}"))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await?, "private");

    // The session is valid only on the host where the client signed in.
    let resp = client
        .get(port.http_url("/private?page=1"))
        .header(HOST, "other.example")
        .header(COOKIE, session)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    Ok(())
}

/// Checks that a redirect to another site goes to the root path, and that the sign-out ends the
/// session.
async fn check_foreign_redirect_and_logout(
    client: &reqwest::Client,
    port: &TestPort,
    login_url: &Url,
    session: &str,
) -> anyhow::Result<()> {
    // A redirect to another site is replaced with the root path.
    let resp = client
        .post(login_url.clone())
        .form(&[
            ("username", "admin"),
            ("password", "secret"),
            ("redirect", "//evil.example/"),
        ])
        .send()
        .await?;
    assert_eq!(resp.headers()[LOCATION], "/");

    let resp = client
        .post(port.http_url("/.r3v3rs3/auth/logout"))
        .header(COOKIE, session)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert!(resp.headers()[SET_COOKIE].to_str()?.contains("Max-Age=0"));

    let resp = client
        .get(port.http_url("/private?page=1"))
        .header(COOKIE, session)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    Ok(())
}

#[tokio::test]
async fn only_the_accounts_that_see_the_proxy_keep_a_session() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", "/")
        .with_body("private")
        .create_async()
        .await;

    let storage = TestStorage::builder()
        .account("admin", "admin-secret", Role::Admin, None)
        .account("outsider", "outsider-secret", Role::Viewer, proxy("other")?)
        .account("member", "member-secret", Role::Viewer, proxy("proxy1")?)
        .ports(vec![http_port_entry("session", &port)])
        .proxies(vec![
            http_proxy_entry(
                "proxy1",
                "session",
                HttpProxy {
                    routes: vec![http_route("/", &upstream.url(), None)],
                    upgrade_insecure: false,
                    auth: AuthPolicy::Session,
                    ..Default::default()
                },
            ),
            // The proxy that the member moves to; a proxy list names existing proxies.
            http_proxy_entry(
                "other",
                "session",
                HttpProxy {
                    vhosts: vec!["other.example.com".parse()?],
                    ..Default::default()
                },
            ),
        ])
        .build();

    with_server(storage.clone(), |mut channels| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        let session = check_only_the_member_signs_in(&client, &login_url).await?;
        assert_eq!(
            get_private(&client, &port, &session).await?.status(),
            StatusCode::OK
        );
        check_session_ends_with_the_proxy(&mut channels, &client, &port, &session).await
    })
    .await
}

/// A proxy list with the one proxy.
fn proxy(id: &str) -> anyhow::Result<Option<BTreeSet<ShortId>>> {
    Ok(Some(BTreeSet::from([id.parse()?])))
}

/// Signs in to the proxy with the username and the password.
async fn sign_in(
    client: &reqwest::Client,
    login_url: &Url,
    username: &str,
    password: &str,
) -> reqwest::Result<reqwest::Response> {
    client
        .post(login_url.clone())
        .form(&[("username", username), ("password", password)])
        .send()
        .await
}

/// Requests the protected root path with the session cookie.
async fn get_private(
    client: &reqwest::Client,
    port: &TestPort,
    session: &str,
) -> reqwest::Result<reqwest::Response> {
    client
        .get(port.http_url("/"))
        .header(COOKIE, session)
        .send()
        .await
}

/// Checks that an account that does not see the proxy gets no session, and returns the session of
/// the member.
async fn check_only_the_member_signs_in(
    client: &reqwest::Client,
    login_url: &Url,
) -> anyhow::Result<String> {
    // The password is correct, but the account does not see the proxy.
    let resp = sign_in(client, login_url, "outsider", "outsider-secret").await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().get(SET_COOKIE).is_none());

    let resp = sign_in(client, login_url, "member", "member-secret").await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let set_cookie = resp.headers()[SET_COOKIE].to_str()?;
    Ok(set_cookie.split(';').next().unwrap_or_default().to_string())
}

/// Checks that the session ends when the proxy leaves the proxy list of the account.
async fn check_session_ends_with_the_proxy(
    channels: &mut ServerChannels,
    client: &reqwest::Client,
    port: &TestPort,
    session: &str,
) -> anyhow::Result<()> {
    // The session ends when the proxy leaves the proxy list of the account.
    call(
        channels,
        UpdateAccount {
            actor: "system".to_string(),
            username: "member".to_string(),
            update: AccountUpdate {
                role: Role::Viewer,
                proxies: proxy("other")?,
                password: None,
                confirmation: Default::default(),
            },
            reauthenticated: None,
        },
    )
    .await??;
    tokio::time::timeout(Duration::from_secs(5), async {
        while get_private(client, port, session).await?.status() != StatusCode::FOUND {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("the session is still valid"))??;
    Ok(())
}

/// A viewer with the password and a TOTP secret.
fn totp_account(password: &str) -> anyhow::Result<Account> {
    Ok(Account {
        role: Role::Viewer,
        ..new_account(password, true)?
    })
}

/// A protected proxy and two accounts with TOTP, `member` and `victim`. The password of an
/// account is its name with `-secret`.
fn totp_storage(port: &TestPort, upstream: &str) -> anyhow::Result<TestStorage> {
    let proxy = HttpProxy {
        routes: vec![http_route("/", upstream, None)],
        upgrade_insecure: false,
        auth: AuthPolicy::Session,
        ..Default::default()
    };
    Ok(TestStorage::builder()
        .stored_account("member", totp_account("member-secret")?)
        .stored_account("victim", totp_account("victim-secret")?)
        .ports(vec![http_port_entry("session", port)])
        .proxies(vec![http_proxy_entry("proxy1", "session", proxy)])
        .build())
}

/// The cookie pair that the response sets, or an empty string.
fn set_cookie(resp: &reqwest::Response) -> anyhow::Result<String> {
    let Some(value) = resp.headers().get(SET_COOKIE) else {
        return Ok(String::new());
    };
    Ok(value.to_str()?.split(';').next().unwrap_or_default().into())
}

/// The TOTP code that the stored account accepts now.
async fn stored_totp_code(storage: &TestStorage, username: &str) -> anyhow::Result<String> {
    current_totp_code(&storage.load_accounts().await?[username])
        .ok_or_else(|| anyhow::anyhow!("the account has no TOTP secret"))
}

/// The member passes the password step. Then a request with the answer of that step and a valid
/// TOTP code of `username`, but without a password, must not sign in.
async fn check_the_code_alone_is_refused(username: &'static str) -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    upstream.mock("GET", "/").create_async().await;
    let storage = totp_storage(&port, &upstream.url())?;
    let code = stored_totp_code(&storage, username).await?;

    with_server(storage.clone(), move |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        send_the_code_alone(&client, &port, username, &code).await?;
        // The refused request did not use the code up, so the owner still signs in with it.
        assert_eq!(storage.load_accounts().await?[username].totp_step, 0);
        sign_in_with_code(&client, &port, username, &code).await
    })
    .await
}

/// Sends the TOTP code of `username` with the answer of the password step of the member.
async fn send_the_code_alone(
    client: &reqwest::Client,
    port: &TestPort,
    username: &str,
    code: &str,
) -> anyhow::Result<()> {
    let login_url = port.http_url("/.r3v3rs3/auth/login");
    let resp = sign_in(client, &login_url, "member", "member-secret").await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let password_step = set_cookie(&resp)?;

    let resp = client
        .post(login_url)
        .header(COOKIE, &password_step)
        .form(&[("username", username), ("totp", code)])
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(set_cookie(&resp)?, "");
    let resp = get_private(client, port, &password_step).await?;
    assert_eq!(resp.status(), StatusCode::FOUND);
    Ok(())
}

/// Signs in with the password and the TOTP code in one request, and opens the protected page.
async fn sign_in_with_code(
    client: &reqwest::Client,
    port: &TestPort,
    username: &str,
    code: &str,
) -> anyhow::Result<()> {
    let password = format!("{username}-secret");
    let resp = client
        .post(port.http_url("/.r3v3rs3/auth/login"))
        .form(&[
            ("username", username),
            ("password", &password),
            ("totp", code),
        ])
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let resp = get_private(client, port, &set_cookie(&resp)?).await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(())
}

/// Two factors protect an account only when both are its own: the password step of another account
/// and a stolen code must not be enough.
#[tokio::test]
async fn the_password_step_of_another_account_does_not_replace_the_password() -> anyhow::Result<()>
{
    check_the_code_alone_is_refused("victim").await
}

/// The password can change between two requests, so an earlier password step proves nothing.
#[tokio::test]
async fn an_earlier_password_step_does_not_replace_the_password() -> anyhow::Result<()> {
    check_the_code_alone_is_refused("member").await
}

/// A sign-in that lacks the second factor gives the client nothing to continue with.
#[tokio::test]
async fn the_password_without_the_code_sets_no_cookie() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let storage = totp_storage(&port, "http://127.0.0.1:9")?;
    with_server(storage, |_| async move {
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        let client = reqwest::Client::new();
        let resp = sign_in(&client, &login_url, "member", "member-secret").await?;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(set_cookie(&resp)?, "");
        // The page asks for the missing code.
        let body = resp.text().await?;
        assert!(body.contains(Locale::En.t("login.totp_required")), "{body}");
        Ok(())
    })
    .await
}

#[tokio::test]
async fn session_cookie_scoped_to_base_path_and_stripped_on_unprotected_route() -> anyhow::Result<()>
{
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;

    let mock_public = upstream
        .mock("GET", "/hello")
        .match_header("cookie", "custom=val")
        .with_body("public hello ok")
        .expect(1)
        .create_async()
        .await;

    let mut admin_route = http_route("/admin", &upstream.url(), None);
    admin_route.auth = Some(AuthPolicy::Session);

    let public_route = http_route("/public", &upstream.url(), None);

    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![http_port_entry("sesscp", &port)])
        .proxies(vec![http_proxy_entry(
            "pxsess",
            "sesscp",
            HttpProxy {
                routes: vec![admin_route, public_route],
                ..Default::default()
            },
        )])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;

        let login_url = port.http_url("/admin/.r3v3rs3/auth/login");
        let resp = client
            .post(login_url)
            .form(&[
                ("username", "admin"),
                ("password", "secret"),
                ("redirect", "/admin/dashboard"),
            ])
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let set_cookie = resp.headers()[SET_COOKIE].to_str()?;
        assert!(
            set_cookie.contains("Path=/admin"),
            "expected Path=/admin, got: {set_cookie}"
        );

        let session = set_cookie.split(';').next().unwrap_or_default();

        let resp = client
            .get(port.http_url("/public/hello"))
            .header(COOKIE, format!("{session}; custom=val"))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await?, "public hello ok");
        mock_public.assert_async().await;

        Ok(())
    })
    .await
}

/// The sources are at `check_websocket_origins`.
#[tokio::test]
async fn a_session_route_refuses_a_websocket_of_another_origin() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let (upstream, handshakes) = counting_ws_server().await?;
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![http_port_entry("sessws", &port)])
        .proxies(vec![http_proxy_entry(
            "sessws",
            "sessws",
            HttpProxy {
                routes: vec![http_route("/", upstream.http_url("/").as_str(), None)],
                upgrade_insecure: false,
                auth: AuthPolicy::Session,
                ..Default::default()
            },
        )])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        let session = sign_in_with_redirect(&client, &login_url).await?;
        check_websocket_origins(&port, &session, &handshakes).await
    })
    .await
}

/// Source: RFC 6454 4 (the port is a part of the origin) and the attack: a form on a page of
/// another origin posts to the sign-out address. The browser applies the `Set-Cookie` of the
/// answer even when it left the session cookie out of the request, so a refused sign-out sets no
/// cookie and keeps the session.
#[tokio::test]
async fn session_logout_accepts_only_the_origin_of_the_site() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    let _page = upstream.mock("GET", "/private").create_async().await;
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![http_port_entry("logout", &port)])
        .proxies(vec![http_proxy_entry(
            "logout",
            "logout",
            HttpProxy {
                routes: vec![http_route("/", &upstream.url(), None)],
                upgrade_insecure: false,
                auth: AuthPolicy::Session,
                ..Default::default()
            },
        )])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        let login_url = port.http_url("/.r3v3rs3/auth/login");
        let session = sign_in_with_redirect(&client, &login_url).await?;

        let own = port.http_url("").origin().ascii_serialization();
        let refused = (StatusCode::FORBIDDEN, false, StatusCode::OK);
        let accepted = (StatusCode::SEE_OTHER, true, StatusCode::FOUND);
        // Fetch 3.2: the form of a `no-referrer` page sends `Origin: null`, also to its own site.
        // There only `Sec-Fetch-Site`, which no page can write, tells the two sites apart.
        for (origin, fetch_site, (logout, clears_cookie, page)) in [
            ("http://localhost:1", None, refused),
            ("http://evil.example.com", None, refused),
            ("null", None, refused),
            ("null", Some("cross-site"), refused),
            (own.as_str(), None, accepted),
            ("null", Some("same-origin"), accepted),
        ] {
            let mut req = client
                .post(port.http_url("/.r3v3rs3/auth/logout"))
                .header(COOKIE, &session)
                .header(ORIGIN, origin);
            if let Some(site) = fetch_site {
                req = req.header("sec-fetch-site", site);
            }
            let resp = req.send().await?;
            assert_eq!(resp.status(), logout, "{origin} {fetch_site:?}");
            let has_cookie = resp.headers().contains_key(SET_COOKIE);
            assert_eq!(has_cookie, clears_cookie, "{origin}");
            let resp = client
                .get(port.http_url("/private"))
                .header(COOKIE, &session)
                .send()
                .await?;
            assert_eq!(resp.status(), page, "the session after {origin}");
        }
        Ok(())
    })
    .await
}

/// BUG-465: a panel session is bound to the proxy it was created on. A cookie minted on one
/// Session proxy is refused by another Session proxy on the same host, and still works on its own.
#[tokio::test]
async fn a_panel_session_is_bound_to_its_proxy() -> anyhow::Result<()> {
    let port_a = alloc_tcp_port().await?;
    let port_b = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", mockito::Matcher::Any)
        .with_body("ok")
        .create_async()
        .await;
    let make = || HttpProxy {
        vhosts: vec!["localhost".parse().unwrap()],
        routes: vec![http_route("/", &upstream.url(), None)],
        upgrade_insecure: false,
        auth: AuthPolicy::Session,
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .ports(vec![
            http_port_entry("sa", &port_a),
            http_port_entry("sb", &port_b),
        ])
        .proxies(vec![
            http_proxy_entry("psa", "sa", make()),
            http_proxy_entry("psb", "sb", make()),
        ])
        .build();
    with_server(storage, |_| async move {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        verify_session_cross_proxy(&client, &port_a, &port_b).await
    })
    .await
}

/// Signs in on proxy A, then checks that proxy B on the same host refuses the cookie while A keeps
/// it.
async fn verify_session_cross_proxy(
    client: &reqwest::Client,
    port_a: &TestPort,
    port_b: &TestPort,
) -> anyhow::Result<()> {
    let resp = client
        .post(port_a.http_url("/.r3v3rs3/auth/login"))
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

    let resp = client
        .get(port_b.http_url("/"))
        .header(COOKIE, &session)
        .send()
        .await?;
    assert_eq!(
        resp.status(),
        StatusCode::FOUND,
        "another proxy accepted the session"
    );

    let resp = client
        .get(port_a.http_url("/"))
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

#[tokio::test]
async fn app_cookies_preserved_on_proxied_requests() -> anyhow::Result<()> {
    let port = alloc_tcp_port().await?;
    let mut upstream = mockito::Server::new_async().await;

    let mock_upstream = upstream
        .mock("GET", "/data")
        .match_header("cookie", "token=user-jwt-token; user_pref=1")
        .with_body("ok")
        .expect(1)
        .create_async()
        .await;

    let route = http_route("/api", &upstream.url(), None);
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("padm", &port)])
        .proxies(vec![http_proxy_entry(
            "pxadm",
            "padm",
            HttpProxy {
                routes: vec![route],
                ..Default::default()
            },
        )])
        .build();

    with_server(storage, |_| async move {
        let client = reqwest::Client::new();
        let resp = client
            .get(port.http_url("/api/data"))
            .header(
                COOKIE,
                "r3v3rs3_session=internal-session; r3v3rs3_token=panel-session; \
                 token=user-jwt-token; user_pref=1",
            )
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.text().await?, "ok");
        mock_upstream.assert_async().await;
        Ok(())
    })
    .await
}
