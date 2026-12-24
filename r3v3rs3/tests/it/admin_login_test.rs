use r3v3rs3::{admin::start_admin, config::new_appinfo, log::DatabaseLayer};
use r3v3rs3_api::{
    app::AppConfig,
    auth::{LoginMethod, LoginRequest},
    error::Error,
};
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, alloc_tcp_port, wait_for_listener, with_server};

// The admin login route also has a governor layer that allows a burst of 2
// and replenishes one request every 4 seconds.
const GOVERNOR_REPLENISH: Duration = Duration::from_millis(4500);

async fn login(addr: SocketAddr, username: &str, password: &str) -> anyhow::Result<u16> {
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&LoginRequest {
            username: username.to_string(),
            method: LoginMethod::Password {
                password: password.to_string(),
            },
            insecure: true,
        })
        .send()
        .await?;
    Ok(res.status().as_u16())
}

async fn login_response(
    addr: SocketAddr,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&LoginRequest {
            username: username.to_string(),
            method: LoginMethod::Password {
                password: password.to_string(),
            },
            insecure: true,
        })
        .send()
        .await?;
    let cookie = res
        .error_for_status()?
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| anyhow::anyhow!("login response has no session cookie"))?
        .to_string();
    Ok(cookie)
}

#[tokio::test]
async fn login_is_blocked_after_max_attempts() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-login-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let admin_port = alloc_tcp_port().await?;
    let addr = admin_port.socket_addr();

    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 2;
    config.admin.login_attempts_reset = Duration::from_secs(60);

    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([
            ("admin".to_string(), "secret".to_string()),
            ("other".to_string(), "secret".to_string()),
        ]))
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
        verify_login_rate_limiting(addr).await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

async fn verify_login_rate_limiting(addr: SocketAddr) -> anyhow::Result<()> {
    assert_eq!(login(addr, "admin", "wrong").await?, 400);
    assert_eq!(login(addr, "admin", "wrong").await?, 400);

    // The correct password is rejected while the client IP and username are blocked.
    tokio::time::sleep(GOVERNOR_REPLENISH).await;
    assert_eq!(login(addr, "admin", "secret").await?, 429);

    // Without a trusted proxy, a forged X-Forwarded-For does not name another client.
    tokio::time::sleep(GOVERNOR_REPLENISH).await;
    let forged = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .header("x-forwarded-for", "198.51.100.77")
        .json(&LoginRequest {
            username: "admin".to_string(),
            method: LoginMethod::Password {
                password: "secret".to_string(),
            },
            insecure: true,
        })
        .send()
        .await?;
    assert_eq!(forged.status().as_u16(), 429);

    // Another username from the same client IP is not blocked.
    tokio::time::sleep(GOVERNOR_REPLENISH).await;
    assert_eq!(login(addr, "other", "secret").await?, 200);
    Ok(())
}

/// The attack: a client without an account opens a sign-in for a known username and hangs up before
/// the answer. Every client behind the same address must still be able to sign in as that account.
#[tokio::test]
async fn a_sign_in_that_hangs_up_does_not_lock_the_account() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-hangup-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let admin_port = alloc_tcp_port().await?;
    let addr = admin_port.socket_addr();
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 1;
    config.admin.login_attempts_reset = Duration::from_secs(60);
    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .build();
    let accounts = storage.clone();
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
        let request = reqwest::Client::new()
            .post(format!("http://{addr}/api/login"))
            .json(&LoginRequest {
                username: "admin".to_string(),
                method: LoginMethod::Password {
                    password: "wrong".to_string(),
                },
                insecure: true,
            });
        accounts.hang_up_during_check(request).await?;
        assert_eq!(login(addr, "admin", "secret").await?, 200);
        Ok(())
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// The requirement: only a wrong credential uses up an attempt. A server that cannot read its
/// accounts must not lock their owners out.
#[tokio::test]
async fn a_failed_account_check_is_no_failed_sign_in() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let admin_port = alloc_tcp_port().await?;
    let addr = admin_port.socket_addr();
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 1;
    config.admin.login_attempts_reset = Duration::from_secs(60);
    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
        .build();
    let accounts = storage.clone();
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
        accounts
            .set_verify_error(Some(Error::FailedToLoadAccounts))
            .await;
        assert_eq!(login(addr, "admin", "secret").await?, 500);
        accounts.set_verify_error(None).await;
        assert_eq!(login(addr, "admin", "secret").await?, 200);
        Ok(())
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[tokio::test]
async fn the_session_cookie_covers_the_whole_panel() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-cookie-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let admin_port = alloc_tcp_port().await?;
    let addr = admin_port.socket_addr();
    let storage = TestStorage::builder()
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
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

        // A cookie without a path stays on /api, and a reload of a panel page signs the
        // client out.
        let cookie = login_response(addr, "admin", "secret").await?;
        assert!(
            cookie.contains("Path=/"),
            "the session cookie has no path: {cookie}"
        );
        // Scripts must not read the session, and other sites must not send it (OWASP Session
        // Management).
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        assert!(
            cookie.contains("SameSite=Lax") || cookie.contains("SameSite=Strict"),
            "{cookie}"
        );
        Ok(())
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[tokio::test]
async fn secure_cookie_derived_from_headers_regardless_of_payload() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-admin-sec-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;

    let admin_port = alloc_tcp_port().await?;
    let addr = admin_port.socket_addr();
    let mut config = AppConfig::default();
    config.admin.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];

    let storage = TestStorage::builder()
        .config(config)
        .accounts(HashMap::from([("admin".to_string(), "secret".to_string())]))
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
        assert_loopback_cookie_not_secure(addr).await?;
        assert_trusted_proxy_cookie_secure(addr).await
    })
    .await?;

    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

async fn assert_loopback_cookie_not_secure(addr: SocketAddr) -> anyhow::Result<()> {
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .json(&LoginRequest {
            username: "admin".to_string(),
            method: LoginMethod::Password {
                password: "secret".to_string(),
            },
            insecure: false,
        })
        .send()
        .await?;
    let cookie = res
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()?;
    assert!(
        !cookie.contains("Secure"),
        "plain loopback connection should not have Secure: {cookie}"
    );
    Ok(())
}

async fn assert_trusted_proxy_cookie_secure(addr: SocketAddr) -> anyhow::Result<()> {
    let res = reqwest::Client::new()
        .post(format!("http://{addr}/api/login"))
        .header("x-forwarded-proto", "https")
        .json(&LoginRequest {
            username: "admin".to_string(),
            method: LoginMethod::Password {
                password: "secret".to_string(),
            },
            insecure: true,
        })
        .send()
        .await?;
    let cookie = res
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()?;
    assert!(
        cookie.contains("Secure"),
        "trusted HTTPS proxy must have Secure flag even with insecure=true: {cookie}"
    );
    Ok(())
}
