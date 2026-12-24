use argon2::{Argon2, PasswordHasher};
use r3v3rs3::{
    config::storage::Storage,
    server::{
        ServerChannels,
        rpc::{
            access_lists::{GetAccessLists, UpdateAccessList},
            proxies::{AddProxy, GetProxy, GetProxyList, GetProxyStatus, UpdateProxy},
        },
    },
};
use r3v3rs3_api::{
    access_list::{AccessList, AccessListEntry},
    error::Error,
    event::ServerEvent,
    id::ShortId,
    mirror::Mirror,
    policy::{AuthPolicy, BasicAuth, BasicAuthUser, BearerAuth, BearerToken, ForwardAuth},
    proxy::{HttpProxy, Proxy, ProxyEntry, ProxyKind, Server},
    upstream::HealthCheck,
};
use sha2::{Digest, Sha256};
use std::time::Duration;

use crate::common;
use common::{
    TestStorage, alloc_tcp_port, call, http_port_entry, http_proxy_entry, http_route, with_server,
};

fn http(proxy: &mut Proxy) -> &mut HttpProxy {
    match &mut proxy.kind {
        ProxyKind::Http(http) => http,
        _ => panic!("expected an HTTP proxy"),
    }
}

fn basic_users(proxy: &mut Proxy) -> &mut Vec<BasicAuthUser> {
    match &mut http(proxy).auth {
        AuthPolicy::Basic(basic) => &mut basic.users,
        _ => panic!("expected basic auth"),
    }
}

fn route_token(proxy: &mut Proxy) -> &mut BearerToken {
    match http(proxy).routes[0].auth.as_mut() {
        Some(AuthPolicy::Bearer(bearer)) => &mut bearer.tokens[0],
        _ => panic!("expected bearer auth on the route"),
    }
}

/// A proxy with a Basic user on the proxy and a bearer token on its route.
fn stored_entry() -> ProxyEntry {
    let password_hash = Argon2::default()
        .hash_password(b"alice-secret")
        .unwrap()
        .to_string();
    let mut route = http_route("/", "http://127.0.0.1:1/", None);
    route.auth = Some(AuthPolicy::Bearer(BearerAuth {
        tokens: vec![BearerToken {
            name: "ci".into(),
            token_hash: hex::encode(Sha256::digest("token-for-ci-0123456789")),
            ..Default::default()
        }],
    }));
    let proxy = HttpProxy {
        routes: vec![route],
        auth: AuthPolicy::Basic(BasicAuth {
            realm: String::new(),
            users: vec![BasicAuthUser {
                username: "alice".into(),
                password_hash,
                ..Default::default()
            }],
            user_file: None,
        }),
        ..Default::default()
    };
    http_proxy_entry("proxy1", "port", proxy)
}

#[tokio::test]
async fn the_admin_api_hides_the_auth_hashes_and_an_update_keeps_them() -> anyhow::Result<()> {
    let stored = stored_entry();
    let storage = TestStorage::builder().proxies(vec![stored.clone()]).build();
    with_server(storage.clone(), |mut channels| async move {
        let mut original = stored;
        let mut entry = check_hashes_hidden(&mut channels, original.id).await?;

        let mut events = channels.event.subscribe();
        http(&mut entry.proxy).vhosts = vec!["example.com".parse()?];
        let update = UpdateProxy {
            entry: entry.clone(),
        };
        call(&mut channels, update).await??;
        check_saved_hashes_kept(&storage, &mut original).await?;

        let published = next_published_proxies(&mut events).await?;
        assert_eq!(published, vec![entry.clone()]);

        check_new_user_needs_password(&mut channels, entry).await
    })
    .await
}

const AUTH_URL: &str = "https://gate:url-password@auth.example.com/verify?token=url-token";

fn forward_auth(url: &str) -> AuthPolicy {
    AuthPolicy::Forward(Box::new(ForwardAuth {
        url: url.parse().unwrap(),
        response_headers: Vec::new(),
        timeout: Duration::from_secs(5),
    }))
}

/// Fails when an answer of the API holds a secret of [`AUTH_URL`].
fn assert_no_url_secret(answer: &impl serde::Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string(answer)?;
    assert!(text.contains("auth.example.com/verify"), "{text}");
    for secret in ["url-password", "url-token"] {
        assert!(!text.contains(secret), "{text}");
    }
    Ok(())
}

/// Source: OWASP API3:2023, an answer must not hold a secret that its reader does not need. Every
/// account with Read permission reads the proxies, their events and the access lists. The user name,
/// the password and the query of a forward auth URL can be secrets, on the proxy and on a route.
#[tokio::test]
async fn the_admin_api_hides_the_secrets_of_a_forward_auth_url() -> anyhow::Result<()> {
    let mut route = http_route("/", "http://127.0.0.1:1/", None);
    route.auth = Some(forward_auth(AUTH_URL));
    let http_proxy = HttpProxy {
        routes: vec![route],
        auth: forward_auth(AUTH_URL),
        ..Default::default()
    };
    let stored = http_proxy_entry("proxy1", "port", http_proxy);
    let list = AccessListEntry {
        id: "list1".parse()?,
        list: AccessList {
            name: "office".into(),
            ip_filter: Default::default(),
            auth: forward_auth(AUTH_URL),
        },
    };
    let storage = TestStorage::builder().proxies(vec![stored.clone()]).build();
    storage
        .save_access_lists(std::slice::from_ref(&list))
        .await?;

    with_server(storage.clone(), |mut channels| async move {
        let entry = check_update_keeps_the_url(&mut channels, &storage, stored).await?;
        check_secrets_stay_at_their_address(&mut channels, &storage, entry).await?;
        check_access_list_url(&mut channels, &storage, list).await
    })
    .await
}

const SERVER_URL: &str = "http://svc:server-password@127.0.0.1:1/api?key=server-key";
const MIRROR_URL: &str = "http://svc:mirror-password@127.0.0.1:1/copy?key=mirror-key";

/// Fails when an answer of the API holds a secret of [`SERVER_URL`] or [`MIRROR_URL`].
fn assert_no_server_secret(answer: &impl serde::Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string(answer)?;
    assert!(text.contains("127.0.0.1:1/api"), "{text}");
    for secret in [
        "server-password",
        "server-key",
        "mirror-password",
        "mirror-key",
    ] {
        assert!(!text.contains(secret), "{text}");
    }
    Ok(())
}

/// Source: OWASP API3:2023, as for the forward auth URL. The URL of an upstream server and of a
/// mirror server can hold a user name, a password and a key in its query. The error of a failed
/// health check names the server too.
#[tokio::test]
async fn the_admin_api_hides_the_secrets_of_a_server_url() -> anyhow::Result<()> {
    let mut route = http_route("/", SERVER_URL, None);
    route.mirror = Some(Mirror {
        servers: vec![Server::new(MIRROR_URL.parse()?)],
        ..Default::default()
    });
    let http_proxy = HttpProxy {
        routes: vec![route],
        health_check: HealthCheck {
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
            grpc_service: Some(String::new()),
            ..Default::default()
        },
        ..Default::default()
    };
    let port = alloc_tcp_port().await?;
    let stored = http_proxy_entry("proxy1", "port", http_proxy);
    let storage = TestStorage::builder()
        .ports(vec![http_port_entry("port", &port)])
        .proxies(vec![stored.clone()])
        .build();

    with_server(storage.clone(), |mut channels| async move {
        check_failed_health_check(&mut channels, stored.id).await?;
        let entry = check_update_keeps_the_server_urls(&mut channels, &storage, stored).await?;
        check_server_secrets_stay_at_their_address(&mut channels, &storage, entry).await
    })
    .await
}

/// Waits up to ten seconds for the error of the health check, and checks the status that has it.
async fn check_failed_health_check(
    channels: &mut ServerChannels,
    id: ShortId,
) -> anyhow::Result<()> {
    for _ in 0..100 {
        let status = call(channels, GetProxyStatus { id }).await??;
        if status.upstreams.iter().any(|up| up.last_error.is_some()) {
            return assert_no_server_secret(&status);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("the health check reported no error")
}

async fn read_without_server_secret(
    channels: &mut ServerChannels,
    id: ShortId,
) -> anyhow::Result<ProxyEntry> {
    assert_no_server_secret(&call(channels, GetProxyList).await??)?;
    let entry = call(channels, GetProxy { id }).await??;
    assert_no_server_secret(&entry)?;
    Ok(entry)
}

/// Reads the proxy, sends the answer back with another weight, and checks that no answer and no
/// event holds a secret while the saved proxy keeps them.
async fn check_update_keeps_the_server_urls(
    channels: &mut ServerChannels,
    storage: &TestStorage,
    stored: ProxyEntry,
) -> anyhow::Result<ProxyEntry> {
    let mut entry = read_without_server_secret(channels, stored.id).await?;
    http(&mut entry.proxy).routes[0].servers[0].weight = 5;
    let update = UpdateProxy {
        entry: entry.clone(),
    };
    let mut events = channels.event.subscribe();
    call(channels, update).await??;
    assert_no_server_secret(&next_published_proxies(&mut events).await?)?;
    let mut expected = stored.proxy;
    http(&mut expected).routes[0].servers[0].weight = 5;
    assert_eq!(storage.load_proxies().await[0].proxy, expected);
    Ok(entry)
}

/// The attack: an account that may edit the proxy moves the mark to its own server, as an upstream
/// server or as a mirror server, or moves it into the forward auth URL.
async fn check_server_secrets_stay_at_their_address(
    channels: &mut ServerChannels,
    storage: &TestStorage,
    entry: ProxyEntry,
) -> anyhow::Result<()> {
    let evil = "http://[REDACTED]@evil.example.com/api?key=[REDACTED]";
    let before = storage.load_proxies().await;
    let edits: [fn(&mut HttpProxy, &str); 3] = [
        |http, url| http.routes[0].servers[0].url = url.parse().unwrap(),
        |http, url| {
            let mirror = http.routes[0].mirror.as_mut().unwrap();
            mirror.servers[0].url = url.parse().unwrap();
        },
        |http, _| http.auth = forward_auth("http://[REDACTED]@127.0.0.1:1/api?key=[REDACTED]"),
    ];
    for edit in edits {
        let mut moved = entry.clone();
        edit(http(&mut moved.proxy), evil);
        let result = call(channels, UpdateProxy { entry: moved }).await?;
        assert!(
            matches!(result, Err(Error::InvalidServerUrl { .. })),
            "{result:?}"
        );
        assert_eq!(storage.load_proxies().await, before);
    }
    Ok(())
}

/// Reads the proxy, sends the answer back with another host name, and checks that no answer and no
/// event holds a secret while the saved proxy keeps them.
async fn check_update_keeps_the_url(
    channels: &mut ServerChannels,
    storage: &TestStorage,
    stored: ProxyEntry,
) -> anyhow::Result<ProxyEntry> {
    let mut entry = read_without_url_secret(channels, stored.id).await?;
    http(&mut entry.proxy).vhosts = vec!["example.com".parse()?];
    let update = UpdateProxy {
        entry: entry.clone(),
    };
    let mut events = channels.event.subscribe();
    call(channels, update).await??;
    assert_no_url_secret(&next_published_proxies(&mut events).await?)?;
    let mut expected = stored.proxy;
    http(&mut expected).vhosts = vec!["example.com".parse()?];
    assert_eq!(storage.load_proxies().await[0].proxy, expected);
    Ok(entry)
}

async fn read_without_url_secret(
    channels: &mut ServerChannels,
    id: ShortId,
) -> anyhow::Result<ProxyEntry> {
    assert_no_url_secret(&call(channels, GetProxyList).await??)?;
    let entry = call(channels, GetProxy { id }).await??;
    assert_no_url_secret(&entry)?;
    Ok(entry)
}

/// The attack: an account that may edit the proxy keeps the mark and names its own server, so that
/// r3v3rs3 sends the stored secrets there. A new proxy must not get them either.
async fn check_secrets_stay_at_their_address(
    channels: &mut ServerChannels,
    storage: &TestStorage,
    entry: ProxyEntry,
) -> anyhow::Result<()> {
    let before = storage.load_proxies().await;
    let mut moved = entry.clone();
    http(&mut moved.proxy).auth =
        forward_auth("https://[REDACTED]@evil.example.com/verify?token=[REDACTED]");
    let result = call(channels, UpdateProxy { entry: moved }).await?;
    assert!(
        matches!(result, Err(Error::InvalidServerUrl { .. })),
        "{result:?}"
    );
    let copy = AddProxy {
        entry: entry.proxy,
        owner: None,
    };
    let result = call(channels, copy).await?;
    assert!(
        matches!(result, Err(Error::InvalidServerUrl { .. })),
        "{result:?}"
    );
    assert_eq!(storage.load_proxies().await, before);
    Ok(())
}

/// Checks the same rules for an access list.
async fn check_access_list_url(
    channels: &mut ServerChannels,
    storage: &TestStorage,
    stored: AccessListEntry,
) -> anyhow::Result<()> {
    let lists = call(channels, GetAccessLists).await??;
    assert_no_url_secret(&lists)?;
    let mut entry = lists[0].clone();
    entry.list.name = "head office".into();
    let update = UpdateAccessList {
        entry: entry.clone(),
    };
    call(channels, update).await??;
    let saved = storage.load_access_lists().await;
    assert_eq!(saved[0].list.name, "head office");
    assert_eq!(saved[0].list.auth, stored.list.auth);

    entry.list.auth = forward_auth("https://[REDACTED]@evil.example.com/");
    let result = call(channels, UpdateAccessList { entry }).await?;
    assert!(
        matches!(result, Err(Error::InvalidServerUrl { .. })),
        "{result:?}"
    );
    assert_eq!(storage.load_access_lists().await, saved);
    Ok(())
}

/// Reads the proxy through the API and checks that the auth hashes are hidden and marked as set.
async fn check_hashes_hidden(
    channels: &mut ServerChannels,
    id: ShortId,
) -> anyhow::Result<ProxyEntry> {
    let mut entry = call(channels, GetProxy { id }).await??;
    assert_eq!(call(channels, GetProxyList).await??, vec![entry.clone()]);
    assert!(basic_users(&mut entry.proxy)[0].password_hash.is_empty());
    assert!(basic_users(&mut entry.proxy)[0].password_set);
    assert!(route_token(&mut entry.proxy).token_hash.is_empty());
    assert!(route_token(&mut entry.proxy).token_set);
    Ok(entry)
}

/// Checks that the saved proxy still holds the original auth hashes after an update.
async fn check_saved_hashes_kept(
    storage: &TestStorage,
    original: &mut ProxyEntry,
) -> anyhow::Result<()> {
    let saved = storage.load_proxies().await;
    let mut saved = saved
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no proxy"))?;
    assert_eq!(
        basic_users(&mut saved.proxy)[0].password_hash,
        basic_users(&mut original.proxy)[0].password_hash
    );
    assert_eq!(
        route_token(&mut saved.proxy).token_hash,
        route_token(&mut original.proxy).token_hash
    );
    assert!(!basic_users(&mut saved.proxy)[0].password_set);
    Ok(())
}

/// Waits up to five seconds for the next published proxy list.
async fn next_published_proxies(
    events: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
) -> anyhow::Result<Vec<ProxyEntry>> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ServerEvent::ProxiesUpdated { entries } = events.recv().await? {
                return anyhow::Ok(entries);
            }
        }
    })
    .await?
}

/// Checks that a new Basic user without a password hash is rejected.
async fn check_new_user_needs_password(
    channels: &mut ServerChannels,
    mut entry: ProxyEntry,
) -> anyhow::Result<()> {
    basic_users(&mut entry.proxy).push(BasicAuthUser {
        username: "bob".into(),
        password_set: true,
        ..Default::default()
    });
    let result = call(channels, UpdateProxy { entry }).await?;
    assert!(
        matches!(result, Err(Error::PasswordRequired { .. })),
        "{result:?}"
    );
    Ok(())
}
