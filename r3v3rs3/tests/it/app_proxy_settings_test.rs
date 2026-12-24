//! The proxy settings of a platform app that the app itself does not hold, such as the IP filter
//! and the authentication. The user asked that they change on the proxy, apply at once, and stay
//! after each new deployment. The attack these tests stop is a protected app that becomes open.

use axum::{Router, routing::get};
use r3v3rs3::{
    accounts::Caller,
    command::ServerCommand,
    config::storage::Storage,
    discovery::{DiscoveredProxy, DiscoverySnapshot, ProxyDefinition},
    server::ServerChannels,
    server::rpc::{
        access_lists::{DeleteAccessList, GetAccessLists},
        discovery::GetDiscoveryStatus,
        error_page_themes::DeleteErrorPageTheme,
        proxies::{ApplyProxySecurityHeadersProfile, DeleteProxy, GetProxyList, UpdateProxy},
    },
};
use r3v3rs3_api::{
    access_list::{AccessList, AccessListEntry},
    app_proxy::AppProxySettings,
    auth::Role,
    discovery::{DiscoveryProvider, DiscoverySource, DiscoveryState},
    error::Error,
    error_page_theme::default_builtin_themes,
    header_rules::{HeaderRule, HeaderRules},
    id::ShortId,
    policy::{AuthPolicy, BasicAuth, BasicAuthUser, ForwardAuth, IpFilter},
    proxy::{HttpProxy, MaintenanceConfig, Proxy, ProxyEntry, ProxyKind},
    security_headers::SecurityProfile,
};
use reqwest::{Response, header::HOST};
use std::{collections::BTreeSet, time::Duration};
use tokio::sync::oneshot;

use crate::common;
use common::{
    TestStorage, alloc_tcp_port, call, call_as, http_port_entry, http_proxy_entry, http_route,
    serve_http_upstream, with_server,
};

const APP: &str = "abc-def";
const PREVIEW: &str = "pre-001";
const ACCESS_LIST: &str = "office";
const PASSWORD: &str = "correct horse battery";

type ProxyEdit = fn(&mut Proxy);

struct Site {
    storage: TestStorage,
    url: String,
    upstream: String,
}

/// An upstream server, a port with the name `web` that a manual proxy keeps open, and an access
/// list.
async fn site() -> anyhow::Result<Site> {
    let app = Router::new().route("/", get(|| async { "app" }));
    let upstream = serve_http_upstream(app).await?.to_string();
    let proxy_port = alloc_tcp_port().await?;
    let mut port = http_port_entry("test", &proxy_port);
    port.port.name = "web".into();
    let manual = HttpProxy {
        vhosts: vec!["manual.example.com".parse()?],
        routes: vec![http_route("/", &upstream, None)],
        ..Default::default()
    };
    let list = AccessListEntry {
        id: ACCESS_LIST.parse()?,
        list: AccessList {
            name: "Office".into(),
            ip_filter: loopback_denied(),
            auth: AuthPolicy::None,
        },
    };
    let storage = TestStorage::builder()
        .ports(vec![port])
        .proxies(vec![http_proxy_entry("manual", "test", manual)])
        .access_lists(vec![list])
        .build();
    Ok(Site {
        storage,
        url: proxy_port.http_url("/").to_string(),
        upstream,
    })
}

fn loopback_denied() -> IpFilter {
    IpFilter {
        deny: vec!["127.0.0.0/8".parse().unwrap()],
        ..Default::default()
    }
}

/// The proxy that the platform generates for the app `name` with the domain `<name>.example.com`.
fn app_proxy(name: &str, app: &str, upstream: &str) -> DiscoveredProxy {
    let http = HttpProxy {
        vhosts: vec![format!("{name}.example.com").parse().unwrap()],
        routes: vec![http_route("/", upstream, None)],
        headers: HeaderRules::default_frame_protection(),
        preserve_host: true,
        ..Default::default()
    };
    let mut source = DiscoverySource::new(DiscoveryProvider::Platform, name);
    source.app = Some(app.parse().unwrap());
    DiscoveredProxy {
        key: format!("{name}/http"),
        source,
        definition: ProxyDefinition {
            key: "http".into(),
            name: name.into(),
            ports: vec!["web".into()],
            active: true,
            acme: None,
            kind: ProxyKind::Http(Box::new(http)),
        },
    }
}

/// The generated proxy of a stopped app: it has no server and answers with a maintenance page.
fn stopped_proxy() -> DiscoveredProxy {
    let mut proxy = app_proxy("shop", APP, "http://127.0.0.1:1/");
    let http = http_of(&mut proxy.definition.kind);
    http.routes[0].servers.clear();
    http.maintenance = MaintenanceConfig {
        enabled: true,
        error_page: true,
        ..Default::default()
    };
    proxy
}

fn http_of(kind: &mut ProxyKind) -> &mut HttpProxy {
    match kind {
        ProxyKind::Http(http) => http,
        _ => panic!("not an HTTP proxy"),
    }
}

/// Publishes the app proxies as a deployment does, and waits until the server has read them.
async fn publish(
    channels: &mut ServerChannels,
    proxies: Vec<DiscoveredProxy>,
) -> anyhow::Result<()> {
    let snapshot = DiscoverySnapshot {
        provider: DiscoveryProvider::Platform,
        generation: 0,
        state: DiscoveryState::Running,
        error: None,
        proxies: Some(proxies),
        certs: vec![],
        issues: vec![],
    };
    channels
        .command
        .send(ServerCommand::SetDiscovery { snapshot })
        .await?;
    call(channels, GetProxyList).await??;
    Ok(())
}

async fn publish_shop(channels: &mut ServerChannels, upstream: &str) -> anyhow::Result<()> {
    publish(channels, vec![app_proxy("shop", APP, upstream)]).await
}

/// Publishes the app and checks the status of a request without a password.
async fn publish_and_expect(
    channels: &mut ServerChannels,
    upstream: &str,
    url: &str,
    expected: u16,
) -> anyhow::Result<()> {
    publish_shop(channels, upstream).await?;
    assert_eq!(status(url, "shop", None).await?, expected);
    Ok(())
}

async fn entry_of(channels: &mut ServerChannels, name: &str) -> anyhow::Result<ProxyEntry> {
    let entries = call(channels, GetProxyList).await??;
    let named = |entry: &ProxyEntry| entry.source.as_ref().is_some_and(|s| s.resource == name);
    entries
        .into_iter()
        .find(named)
        .ok_or_else(|| anyhow::anyhow!("no proxy of the app {name}"))
}

/// Reads the proxy of the app from the API, changes it and sends it back, as every client does.
async fn change_as(
    channels: &mut ServerChannels,
    caller: Caller,
    name: &str,
    edit: impl FnOnce(&mut Proxy),
) -> anyhow::Result<Result<(), Error>> {
    let mut entry = entry_of(channels, name).await?;
    edit(&mut entry.proxy);
    call_as(channels, caller, UpdateProxy { entry }).await
}

async fn change(
    channels: &mut ServerChannels,
    edit: impl FnOnce(&mut HttpProxy),
) -> anyhow::Result<Result<(), Error>> {
    let edit = |proxy: &mut Proxy| edit(http_of(&mut proxy.kind));
    change_as(channels, Caller::system(), "shop", edit).await
}

async fn stored(storage: &TestStorage) -> anyhow::Result<AppProxySettings> {
    let settings = storage.load_app_proxy_settings().await?;
    Ok(settings.get(&APP.parse()?).cloned().unwrap_or_default())
}

async fn request(url: &str, host: &str, password: Option<&str>) -> anyhow::Result<Response> {
    let mut request = reqwest::Client::new()
        .get(url)
        .header(HOST, format!("{host}.example.com"));
    if password.is_some() {
        request = request.basic_auth("alice", password);
    }
    Ok(request.send().await?)
}

async fn status(url: &str, host: &str, password: Option<&str>) -> anyhow::Result<u16> {
    Ok(request(url, host, password).await?.status().as_u16())
}

fn ask_for_password(http: &mut HttpProxy) {
    http.auth = AuthPolicy::Basic(BasicAuth {
        realm: "Staff".into(),
        users: vec![BasicAuthUser {
            username: "alice".into(),
            password: PASSWORD.into(),
            password_hash: String::new(),
            password_set: false,
        }],
        user_file: None,
    });
}

fn use_access_list(http: &mut HttpProxy) {
    http.auth = AuthPolicy::None;
    http.access_list = Some(ACCESS_LIST.parse().unwrap());
}

fn ask_an_auth_server(http: &mut HttpProxy) {
    http.auth = AuthPolicy::Forward(Box::new(ForwardAuth {
        url: "https://gate:url-password@auth.example.com/verify?token=url-token"
            .parse()
            .unwrap(),
        response_headers: Vec::new(),
        timeout: Duration::from_secs(5),
    }));
}

/// The API hides the user name, the password and the token of the auth URL, and a client that
/// sends the proxy back unchanged must not lose them.
#[tokio::test]
async fn an_app_proxy_hides_the_secrets_of_its_auth_url_and_keeps_them() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        let mut expected = HttpProxy::default();
        ask_an_auth_server(&mut expected);
        let edits: [fn(&mut HttpProxy); 2] = [ask_an_auth_server, |_| {}];
        for edit in edits {
            change(&mut channels, edit).await??;
            let saved = stored(&storage).await?.auth;
            assert_eq!(saved.as_ref(), Some(&expected.auth));
            let shown = serde_json::to_string(&entry_of(&mut channels, "shop").await?)?;
            assert_no_auth_url_secret(&shown);
        }
        Ok(())
    })
    .await
}

fn assert_no_auth_url_secret(shown: &str) {
    assert!(shown.contains("auth.example.com/verify"), "{shown}");
    for secret in ["url-password", "url-token"] {
        assert!(!shown.contains(secret), "{shown}");
    }
}

/// A client that reads a proxy and sends it back unchanged must not lose a protection, although
/// the API hides the secrets.
#[tokio::test]
async fn sending_an_app_proxy_back_unchanged_keeps_its_settings() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        let own_rule = HeaderRule::Set {
            name: "x-team".into(),
            value: "shop".into(),
        };
        change(&mut channels, |http| http.headers.request.push(own_rule)).await??;
        let edits: [fn(&mut HttpProxy); 2] = [ask_for_password, use_access_list];
        for edit in edits {
            change(&mut channels, edit).await??;
            let before = stored(&storage).await?;
            assert!(before.headers.is_some(), "{before:?}");
            assert!(before.auth.is_some() || before.access_list.is_some());

            change(&mut channels, |_| {}).await??;
            assert_eq!(stored(&storage).await?, before);
        }
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_ip_filter_stays_after_a_new_deployment_and_a_restart() -> anyhow::Result<()> {
    let site = site().await?;
    let (url, upstream) = (site.url.clone(), site.upstream.clone());
    with_server(site.storage.clone(), |mut channels| async move {
        publish_and_expect(&mut channels, &upstream, &url, 200).await?;
        change(&mut channels, |http| http.ip_filter = loopback_denied()).await??;
        assert_eq!(status(&url, "shop", None).await?, 403);
        deploy_on_another_port(&mut channels).await?;
        assert_eq!(status(&url, "shop", None).await?, 403);
        Ok(())
    })
    .await?;

    with_server(site.storage, |mut channels| async move {
        publish_and_expect(&mut channels, &site.upstream, &site.url, 403).await
    })
    .await
}

/// Publishes the app with a new container, and checks that the proxy uses it.
async fn deploy_on_another_port(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let next = serve_http_upstream(Router::new()).await?.to_string();
    publish_shop(channels, &next).await?;
    let mut entry = entry_of(channels, "shop").await?;
    let servers = &http_of(&mut entry.proxy.kind).routes[0].servers;
    assert_eq!(servers[0].url.to_string(), next);
    Ok(())
}

/// The API never returns a secret, and a change without the password keeps the old one.
#[tokio::test]
async fn an_app_proxy_hides_its_password_and_keeps_it() -> anyhow::Result<()> {
    let site = site().await?;
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        change(&mut channels, ask_for_password).await??;
        assert_password_required(&site.url, "shop").await?;

        let shown = serde_json::to_string(&entry_of(&mut channels, "shop").await?)?;
        assert!(!shown.contains(PASSWORD), "{shown}");
        assert!(!shown.contains("$argon2"), "{shown}");

        change(&mut channels, |http| http.max_body_size = 1000).await??;
        assert_password_required(&site.url, "shop").await
    })
    .await
}

async fn assert_password_required(url: &str, host: &str) -> anyhow::Result<()> {
    assert_eq!(status(url, host, None).await?, 401);
    assert_eq!(status(url, host, Some("wrong")).await?, 401);
    assert_eq!(status(url, host, Some(PASSWORD)).await?, 200);
    Ok(())
}

/// The app decides these settings, so a change of one is refused with its name instead of being
/// lost at the next deployment.
#[tokio::test]
async fn a_refused_change_of_an_app_proxy_changes_nothing() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        change(&mut channels, |http| http.max_body_size = 1000).await??;
        let before = stored(&storage).await?;
        assert_eq!(before.max_body_size, Some(1000));

        check_locked_fields(&mut channels).await?;
        check_invalid_changes(&mut channels).await?;
        assert_eq!(stored(&storage).await?, before);
        assert_eq!(status(&site.url, "shop", None).await?, 200);
        Ok(())
    })
    .await
}

/// An unknown access list, a header name that RFC 9110 does not allow, and the deletion of a proxy
/// that the app needs.
async fn check_invalid_changes(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let unknown = change(channels, |http| {
        http.access_list = Some("unknown".parse().unwrap());
    });
    assert!(matches!(
        unknown.await?,
        Err(Error::AccessListNotFound { .. })
    ));
    let invalid = HeaderRule::Set {
        name: "bad name".into(),
        value: "1".into(),
    };
    let invalid = change(channels, |http| http.headers.request.push(invalid));
    assert!(invalid.await?.is_err());
    let id = entry_of(channels, "shop").await?.id;
    let deleted = call(channels, DeleteProxy { id }).await?;
    assert!(matches!(deleted, Err(Error::ProxyReadOnly { .. })));
    Ok(())
}

async fn check_locked_fields(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let edits: [(&str, ProxyEdit); 8] = [
        ("name", |proxy| proxy.name = "other".into()),
        ("active", |proxy| proxy.active = false),
        ("ports", |proxy| proxy.ports.clear()),
        ("vhosts", |proxy| http_of(&mut proxy.kind).vhosts.clear()),
        ("routes", |proxy| http_of(&mut proxy.kind).routes.clear()),
        ("preserve_host", |proxy| {
            http_of(&mut proxy.kind).preserve_host = false;
        }),
        ("timeouts", |proxy| {
            http_of(&mut proxy.kind).timeouts.request = Duration::from_secs(5);
        }),
        ("client_cert", |proxy| {
            http_of(&mut proxy.kind).client_cert = Some("cert-1".parse().unwrap());
        }),
    ];
    for (name, edit) in edits {
        let result = change_as(channels, Caller::system(), "shop", edit).await?;
        assert!(
            matches!(&result, Err(Error::AppProxyFieldLocked { field }) if field.starts_with(name)),
            "{name}: {result:?}"
        );
    }
    Ok(())
}

/// A scoped account must not learn that a proxy outside its list exists.
#[tokio::test]
async fn an_account_changes_only_the_app_proxies_that_it_sees() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        let id = entry_of(&mut channels, "shop").await?.id;
        let caller = |role, proxies: Option<ShortId>| Caller {
            username: "someone".into(),
            role,
            proxies: proxies.map(|id| BTreeSet::from([id])),
            client: None,
        };
        let edit = |proxy: &mut Proxy| http_of(&mut proxy.kind).max_body_size = 1000;

        let viewer = change_as(&mut channels, caller(Role::Viewer, None), "shop", edit).await?;
        assert!(matches!(viewer, Err(Error::Forbidden)), "{viewer:?}");
        let other = caller(Role::Editor, Some("manual".parse().unwrap()));
        let other = change_as(&mut channels, other, "shop", edit).await?;
        assert!(matches!(other, Err(Error::IdNotFound { .. })), "{other:?}");
        assert!(stored(&storage).await?.is_empty());

        let editor = caller(Role::Editor, Some(id));
        change_as(&mut channels, editor, "shop", edit).await??;
        assert_eq!(stored(&storage).await?.max_body_size, Some(1000));
        Ok(())
    })
    .await
}

/// The maintenance page of a stopped app ends with its start, and the maintenance mode that the
/// user turned on stays.
#[tokio::test]
async fn a_started_app_has_only_the_maintenance_mode_of_the_user() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish(&mut channels, vec![stopped_proxy()]).await?;
        assert_eq!(status(&site.url, "shop", None).await?, 503);
        change(&mut channels, |http| http.max_body_size = 1000).await??;
        assert_eq!(stored(&storage).await?.maintenance, None);
        publish_shop(&mut channels, &site.upstream).await?;
        assert_eq!(status(&site.url, "shop", None).await?, 200);
        check_own_maintenance_mode(&mut channels, &site.url, &site.upstream).await
    })
    .await
}

/// Turns the maintenance mode on, stops the app, changes its proxy and starts it again.
async fn check_own_maintenance_mode(
    channels: &mut ServerChannels,
    url: &str,
    upstream: &str,
) -> anyhow::Result<()> {
    change(channels, |http| {
        http.maintenance.enabled = true;
        http.maintenance.body = "Back soon".into();
    })
    .await??;
    publish(channels, vec![stopped_proxy()]).await?;
    change(channels, |http| http.max_body_size = 2000).await??;
    publish_shop(channels, upstream).await?;
    let response = request(url, "shop", None).await?;
    assert_eq!(response.status().as_u16(), 503);
    assert_eq!(response.text().await?, "Back soon");
    Ok(())
}

/// A pull request preview of a protected app must not be open to everybody.
#[tokio::test]
async fn a_preview_asks_for_the_password_of_its_app_and_is_read_only() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        let mut preview = app_proxy("preview", PREVIEW, &site.upstream);
        preview.source.preview_of = Some(APP.parse()?);
        let shop = app_proxy("shop", APP, &site.upstream);
        publish(&mut channels, vec![shop, preview]).await?;
        change(&mut channels, ask_for_password).await??;
        assert_password_required(&site.url, "preview").await?;

        let before = storage.load_app_proxy_settings().await?;
        let open = |proxy: &mut Proxy| http_of(&mut proxy.kind).auth = AuthPolicy::None;
        let result = change_as(&mut channels, Caller::system(), "preview", open).await?;
        assert!(matches!(result, Err(Error::ProxyReadOnly { .. })));
        assert_eq!(storage.load_app_proxy_settings().await?, before);
        assert_password_required(&site.url, "preview").await
    })
    .await
}

/// A database error must not open an app: neither at the start of the server nor later.
#[tokio::test]
async fn an_app_is_not_served_without_its_unreadable_settings() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    let settings = AppProxySettings {
        ip_filter: Some(loopback_denied()),
        ..Default::default()
    };
    storage
        .save_app_proxy_settings(APP.parse()?, &settings)
        .await?;
    let failure = || Some(Error::FailedToLoadAppProxySettings);
    storage.set_app_proxy_settings_error(failure()).await;
    with_server(site.storage, |mut channels| async move {
        // A request that matches no route receives 502 Bad Gateway.
        publish_and_expect(&mut channels, &site.upstream, &site.url, 502).await?;
        assert_provider_error(&mut channels).await?;

        storage.set_app_proxy_settings_error(None).await;
        publish_and_expect(&mut channels, &site.upstream, &site.url, 403).await?;

        storage.set_app_proxy_settings_error(failure()).await;
        publish_and_expect(&mut channels, "http://127.0.0.1:1/", &site.url, 403).await?;
        assert_provider_error(&mut channels).await
    })
    .await
}

async fn assert_provider_error(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let statuses = call(channels, GetDiscoveryStatus).await??;
    assert!(
        statuses.iter().any(|status| status.error.is_some()),
        "{statuses:?}"
    );
    Ok(())
}

/// The server drops a proxy with invalid settings, and the domains of the app go dark. So the check
/// before an app is saved must see the stored settings too: here an access list, which does not
/// work together with an own IP filter.
#[tokio::test]
async fn an_app_setting_that_conflicts_with_the_stored_settings_is_refused() -> anyhow::Result<()> {
    let site = site().await?;
    let storage = site.storage.clone();
    with_server(site.storage, |mut channels| async move {
        publish_and_expect(&mut channels, &site.upstream, &site.url, 200).await?;
        let mut filtered = app_proxy("shop", APP, &site.upstream);
        http_of(&mut filtered.definition.kind).ip_filter = loopback_denied();
        assert_eq!(check(&channels, filtered.clone()).await?, Ok(()));

        change(&mut channels, use_access_list).await??;
        let before = stored(&storage).await?;
        assert!(check(&channels, filtered).await?.is_err());
        assert_eq!(stored(&storage).await?, before);
        assert_eq!(status(&site.url, "shop", None).await?, 403);
        Ok(())
    })
    .await
}

/// Asks the server whether it accepts the proxy, as the platform does before it saves an app.
async fn check(
    channels: &ServerChannels,
    proxy: DiscoveredProxy,
) -> anyhow::Result<Result<(), String>> {
    let (reply, answer) = oneshot::channel();
    let proxy = Box::new(proxy);
    channels
        .command
        .send(ServerCommand::CheckDiscoveredProxy { proxy, reply })
        .await?;
    Ok(answer.await?)
}

/// An app without a running deployment has no proxy, but it needs its access list and its theme
/// again at the next deployment.
#[tokio::test]
async fn an_access_list_and_a_theme_of_an_app_cannot_be_deleted() -> anyhow::Result<()> {
    let site = site().await?;
    let theme = default_builtin_themes()[0].id;
    let settings = AppProxySettings {
        access_list: Some(ACCESS_LIST.parse()?),
        error_page_theme: Some(theme),
        ..Default::default()
    };
    site.storage
        .save_app_proxy_settings(APP.parse()?, &settings)
        .await?;
    with_server(site.storage, |mut channels| async move {
        let list = DeleteAccessList {
            id: ACCESS_LIST.parse()?,
        };
        let list = call(&mut channels, list).await?;
        assert!(
            matches!(list, Err(Error::AccessListInUse { .. })),
            "{list:?}"
        );
        let deleted = call(&mut channels, DeleteErrorPageTheme { id: theme }).await?;
        assert!(
            matches!(deleted, Err(Error::ErrorPageThemeInUse { .. })),
            "{deleted:?}"
        );
        assert_eq!(call(&mut channels, GetAccessLists).await??.len(), 1);
        Ok(())
    })
    .await
}

/// A header with two values is ambiguous: browsers ignore a repeated `X-Frame-Options`. So a rule
/// of the profile replaces the frame protection of the app.
#[tokio::test]
async fn every_security_profile_works_on_an_app_proxy() -> anyhow::Result<()> {
    let site = site().await?;
    with_server(site.storage, |mut channels| async move {
        publish_shop(&mut channels, &site.upstream).await?;
        let id = entry_of(&mut channels, "shop").await?.id;
        for profile in SecurityProfile::all() {
            let profile = *profile;
            call(
                &mut channels,
                ApplyProxySecurityHeadersProfile { id, profile },
            )
            .await??;
            publish_shop(&mut channels, &site.upstream).await?;
            assert_profile_headers(&site.url, profile).await?;
        }
        Ok(())
    })
    .await
}

async fn assert_profile_headers(url: &str, profile: SecurityProfile) -> anyhow::Result<()> {
    let response = request(url, "shop", None).await?;
    for rule in profile.generate_rules() {
        if let HeaderRule::Set { name, value } = rule {
            let values: Vec<_> = response.headers().get_all(&name).iter().collect();
            assert_eq!(values, [value.as_str()], "{profile:?}: {name}");
        }
    }
    Ok(())
}
