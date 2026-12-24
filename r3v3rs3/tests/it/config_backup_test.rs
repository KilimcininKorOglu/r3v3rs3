use base64::Engine as _;
use r3v3rs3::{
    accounts::Caller,
    certs::acme::AcmeEntry,
    command::ServerCommand,
    config::storage::Storage,
    server::{
        ServerChannels,
        rpc::{
            ErasedRpcMethod, RpcWrapper,
            acme::GetAcmeList,
            config::{ExportConfigBackup, ImportConfigBackup},
        },
    },
};
use r3v3rs3_api::{
    access_list::{AccessList, AccessListEntry},
    acme::{Acme, AcmeConfig, AcmeInfo, HTTP_01},
    app::AppConfig,
    config_backup::ConfigBackup,
    error::Error,
    policy::{AuthPolicy, BasicAuth, BasicAuthUser, ForwardAuth},
    proxy::{CustomErrorPage, HttpProxy},
};
use std::sync::{Arc, Mutex};

use crate::common;
use common::{TestStorage, http_proxy_entry, http_route, port_entry, with_server};

#[tokio::test]
async fn export_and_import_config_backup_round_trip() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();
    let access_list_entry = seed_source_storage(&storage).await?;

    let exported_backup = Arc::new(Mutex::new(None));
    let exported_clone = exported_backup.clone();

    with_server(storage.clone(), |mut channels| async move {
        let backup = export_backup(&mut channels).await?;
        check_exported_backup(&backup);
        *exported_clone.lock().unwrap() = Some(*backup);
        Ok(())
    })
    .await?;

    let backup = exported_backup
        .lock()
        .unwrap()
        .take()
        .expect("exported backup missing");

    // Target storage with existing access list to verify secrets preservation
    let target_storage = TestStorage::builder().build();
    target_storage
        .save_access_lists(&[access_list_entry])
        .await?;

    with_server(target_storage.clone(), |channels| {
        import_backup(channels, backup)
    })
    .await?;

    check_restored_storage(&target_storage).await;

    Ok(())
}

/// A backup file comes from outside. A setting that breaks the server at zero must refuse the whole
/// backup before the first entry of the server is replaced.
#[tokio::test]
async fn a_backup_with_a_zero_duration_changes_nothing() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();
    seed_source_storage(&storage).await?;
    let saved = storage.load_app_config().await;

    let mut backup = large_backup();
    backup.config.log.audit_log_retention = std::time::Duration::ZERO;
    with_server(storage.clone(), |mut channels| async move {
        let backup = Box::new(backup);
        let result = common::call(&mut channels, ImportConfigBackup { backup }).await?;
        assert!(
            matches!(&result, Err(Error::ZeroDuration { name }) if name == "log.audit_log_retention"),
            "{result:?}"
        );
        Ok(())
    })
    .await?;

    assert_eq!(storage.load_app_config().await, saved);
    assert_eq!(storage.load_ports().await.len(), 1);
    assert_eq!(storage.load_proxies().await.len(), 1);
    assert_eq!(storage.load_access_lists().await.len(), 1);
    assert_eq!(storage.load_acmes().await.len(), 1);
    Ok(())
}

/// A backup file comes from outside. A backup whose settings fail a check that is not about a
/// duration (here a time zone that does not exist) must also be refused before the first write:
/// the ports, proxies, access lists and ACME entries of the server stay, in the storage and in
/// the running server.
#[tokio::test]
async fn a_backup_with_an_invalid_setting_changes_nothing() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();
    seed_source_storage(&storage).await?;
    let saved = storage.load_app_config().await;

    let mut backup = large_backup();
    backup.config.admin.display_timezone = "Mars/Olympus_Mons".into();
    with_server(storage.clone(), |mut channels| async move {
        let backup = Box::new(backup);
        let result = common::call(&mut channels, ImportConfigBackup { backup }).await?;
        assert!(
            matches!(&result, Err(Error::InvalidDisplayTimezone { .. })),
            "{result:?}"
        );
        let running = common::call(&mut channels, GetAcmeList).await??;
        assert_eq!(running.len(), 1, "the running server lost its ACME entry");
        Ok(())
    })
    .await?;

    assert_eq!(storage.load_app_config().await, saved);
    assert_eq!(storage.load_ports().await.len(), 1);
    assert_eq!(storage.load_proxies().await.len(), 1);
    assert_eq!(storage.load_access_lists().await.len(), 1);
    assert_eq!(storage.load_acmes().await.len(), 1);
    Ok(())
}

/// A backup file comes from outside. A port that the server refuses when an account adds it (here
/// a transparent HTTP port) must refuse the whole backup before the first write.
#[tokio::test]
async fn a_backup_with_an_invalid_port_changes_nothing() -> anyhow::Result<()> {
    let mut backup = large_backup();
    let mut port = port_entry("port-9", "/ip4/127.0.0.1/tcp/9091/http".parse()?);
    port.port.opts.transparent = true;
    backup.ports = vec![port];
    let result = refused_backup(backup).await?;
    assert!(
        matches!(&result, Error::TransparentNotSupported { .. }),
        "{result:?}"
    );
    Ok(())
}

/// A backup file comes from outside. A proxy that the server refuses when an account adds it
/// (here an error page for status 200) must refuse the whole backup before the first write.
#[tokio::test]
async fn a_backup_with_an_invalid_proxy_changes_nothing() -> anyhow::Result<()> {
    let mut backup = large_backup();
    let http = HttpProxy {
        error_pages: vec![CustomErrorPage {
            status: 200,
            body: "ok".into(),
        }],
        ..Default::default()
    };
    backup.proxies = vec![http_proxy_entry("proxy-9", "port-1", http)];
    let result = refused_backup(backup).await?;
    assert!(
        matches!(&result, Error::InvalidErrorPageStatus { status: 200 }),
        "{result:?}"
    );
    Ok(())
}

/// Restores `backup` on the seeded server, checks that the storage and the running server keep
/// every entry, and returns the error of the restore.
async fn refused_backup(backup: ConfigBackup) -> anyhow::Result<Error> {
    let storage = TestStorage::builder().build();
    seed_source_storage(&storage).await?;
    let saved = storage.load_app_config().await;
    let ports = storage.load_ports().await;
    let proxies = storage.load_proxies().await;

    let refused = Arc::new(Mutex::new(None));
    let slot = refused.clone();
    with_server(storage.clone(), |mut channels| async move {
        let backup = Box::new(backup);
        let result = common::call(&mut channels, ImportConfigBackup { backup }).await?;
        *slot.lock().unwrap() = result.err();
        let running = common::call(&mut channels, GetAcmeList).await??;
        assert_eq!(running.len(), 1, "the running server lost its ACME entry");
        Ok(())
    })
    .await?;

    assert_eq!(storage.load_app_config().await, saved);
    assert_eq!(storage.load_ports().await, ports);
    assert_eq!(storage.load_proxies().await, proxies);
    assert_eq!(storage.load_access_lists().await.len(), 1);
    assert_eq!(storage.load_acmes().await.len(), 1);
    let error = refused.lock().unwrap().take();
    error.ok_or_else(|| anyhow::anyhow!("the server accepted the backup"))
}

/// The required behavior: a backup file holds no secret, so it can be stored and sent. A server that
/// has the proxy keeps the secrets of its forward auth URL and of its server URLs. A server without
/// it must refuse the backup before the first change, because it cannot know the secrets.
#[tokio::test]
async fn a_backup_hides_the_secrets_of_the_urls_of_a_proxy() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();
    seed_source_storage(&storage).await?;
    let http = HttpProxy {
        auth: AuthPolicy::Forward(Box::new(ForwardAuth {
            url: "https://gate:url-password@auth.example.com/verify?token=url-token".parse()?,
            response_headers: Vec::new(),
            timeout: std::time::Duration::from_secs(5),
        })),
        routes: vec![http_route(
            "/",
            "http://svc:server-password@127.0.0.1:1/api?key=server-key",
            None,
        )],
        ..Default::default()
    };
    let proxies = vec![http_proxy_entry("proxy-1", "port-1", http)];
    storage.save_proxies(&proxies).await?;

    let exported = Arc::new(Mutex::new(None));
    let slot = exported.clone();
    with_server(storage.clone(), |mut channels| async move {
        let backup = export_backup(&mut channels).await?;
        let text = serde_json::to_string(&backup)?;
        assert!(text.contains("auth.example.com/verify"));
        assert!(text.contains("127.0.0.1:1/api"));
        for secret in ["url-password", "url-token", "server-password", "server-key"] {
            assert!(!text.contains(secret), "{text}");
        }
        *slot.lock().unwrap() = Some(backup.clone());
        common::call(&mut channels, ImportConfigBackup { backup }).await??;
        Ok(())
    })
    .await?;
    assert_eq!(storage.load_proxies().await, proxies);

    let backup = exported.lock().unwrap().take().expect("no backup");
    check_another_server_refuses(backup).await
}

/// Restores the backup on an empty server and checks that it is refused and changes nothing.
async fn check_another_server_refuses(backup: Box<ConfigBackup>) -> anyhow::Result<()> {
    let other = TestStorage::builder().build();
    with_server(other.clone(), |mut channels| async move {
        let result = common::call(&mut channels, ImportConfigBackup { backup }).await?;
        assert!(
            matches!(result, Err(Error::InvalidServerUrl { .. })),
            "{result:?}"
        );
        Ok(())
    })
    .await?;
    assert!(other.load_ports().await.is_empty());
    assert!(other.load_proxies().await.is_empty());
    assert!(other.load_access_lists().await.is_empty());
    Ok(())
}

/// Saves a port, a proxy, an access list, an ACME entry and an app config into the storage
/// and returns the saved access list.
async fn seed_source_storage(storage: &TestStorage) -> anyhow::Result<AccessListEntry> {
    let p_entry = port_entry("port-1", "/ip4/127.0.0.1/tcp/9090".parse()?);
    storage.save_ports(&[p_entry]).await?;

    let pr_entry = http_proxy_entry("proxy-1", "port-1", HttpProxy::default());
    storage.save_proxies(&[pr_entry]).await?;

    let access_list_entry = basic_access_list_entry()?;
    storage
        .save_access_lists(std::slice::from_ref(&access_list_entry))
        .await?;

    storage.save_acme(&acme_entry()?).await?;

    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 5;
    storage.save_app_config(&config).await?;
    Ok(access_list_entry)
}

/// Builds an access list with one Basic auth user that has a password hash.
fn basic_access_list_entry() -> anyhow::Result<AccessListEntry> {
    Ok(AccessListEntry {
        id: "list-1".parse()?,
        list: AccessList {
            name: "trusted".into(),
            ip_filter: Default::default(),
            auth: AuthPolicy::Basic(BasicAuth {
                realm: "Test".into(),
                user_file: None,
                users: vec![BasicAuthUser {
                    username: "alice".into(),
                    password: "".into(),
                    password_hash: "$argon2id$mockedhash".into(),
                    password_set: true,
                }],
            }),
        },
    })
}

/// Builds an HTTP-01 ACME entry with a freshly generated account key.
pub(crate) fn acme_entry() -> anyhow::Result<AcmeEntry> {
    let key = rcgen::KeyPair::generate()?;
    let account = serde_json::from_value(serde_json::json!({
        "id": "https://acme.example/acct/1",
        "key_pkcs8": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.serialize_der()),
        "directory": "https://acme.example/directory",
    }))?;
    Ok(AcmeEntry {
        id: "acme-1".parse()?,
        acme: Acme {
            config: AcmeConfig::default(),
            identifiers: vec!["example.com".parse()?],
            challenge_type: HTTP_01.to_string(),
            dns_provider: None,
            dns_credential: None,
            dns_alias: None,
        },
        account: Arc::new(account),
    })
}

/// Calls `ExportConfigBackup` with id 1 and returns the backup.
async fn export_backup(channels: &mut ServerChannels) -> anyhow::Result<Box<ConfigBackup>> {
    let arg = Box::new(RpcWrapper::new(ExportConfigBackup)) as Box<dyn ErasedRpcMethod>;
    channels
        .command
        .send(ServerCommand::CallMethod {
            id: 1,
            arg,
            caller: Caller::system(),
        })
        .await?;
    let callback = channels
        .callback
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback channel closed"))?;
    assert_eq!(callback.id, 1);
    callback
        .result?
        .downcast::<ConfigBackup>()
        .map_err(|_| anyhow::anyhow!("downcast failed"))
}

/// Checks that the export holds every entry, hides the password hash and leaves out the
/// accounts file.
fn check_exported_backup(backup: &ConfigBackup) {
    assert_eq!(backup.ports.len(), 1);
    assert_eq!(backup.proxies.len(), 1);
    assert_eq!(backup.access_lists.len(), 1);
    assert_eq!(backup.acme.len(), 1);
    assert_eq!(backup.config.admin.max_login_attempts, 5);

    let AuthPolicy::Basic(basic) = &backup.access_lists[0].list.auth else {
        panic!("the exported access list lost its Basic auth");
    };
    assert!(basic.users[0].password_hash.is_empty());
    assert!(basic.users[0].password_set);

    assert!(backup.files.contains_key("config.toml"));
    assert!(backup.files.contains_key("ports.toml"));
    assert!(backup.files.contains_key("proxies.toml"));
    assert!(backup.files.contains_key("access_lists.toml"));
    assert!(!backup.files.contains_key("accounts.toml"));
}

/// Calls `ImportConfigBackup` with id 2 and checks that it succeeds.
async fn import_backup(mut channels: ServerChannels, backup: ConfigBackup) -> anyhow::Result<()> {
    let arg = Box::new(RpcWrapper::new(ImportConfigBackup {
        backup: Box::new(backup),
    })) as Box<dyn ErasedRpcMethod>;
    channels
        .command
        .send(ServerCommand::CallMethod {
            id: 2,
            arg,
            caller: Caller::system(),
        })
        .await?;
    let callback = channels
        .callback
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback channel closed"))?;
    assert_eq!(callback.id, 2);
    assert!(callback.result.is_ok());
    check_running_acme_entries(&mut channels).await
}

/// Checks that the running server works with the restored ACME entry, not only the next one.
async fn check_running_acme_entries(channels: &mut ServerChannels) -> anyhow::Result<()> {
    let arg = Box::new(RpcWrapper::new(GetAcmeList)) as Box<dyn ErasedRpcMethod>;
    channels
        .command
        .send(ServerCommand::CallMethod {
            id: 3,
            arg,
            caller: Caller::system(),
        })
        .await?;
    let callback = channels
        .callback
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("callback channel closed"))?;
    let entries = callback
        .result?
        .downcast::<Vec<AcmeInfo>>()
        .map_err(|_| anyhow::anyhow!("downcast failed"))?;
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.to_string()).collect();
    assert_eq!(ids, ["acme-1"]);
    Ok(())
}

/// Checks that the import restored every entry and kept the existing password hash.
async fn check_restored_storage(target_storage: &TestStorage) {
    assert_eq!(target_storage.load_ports().await.len(), 1);
    assert_eq!(target_storage.load_proxies().await.len(), 1);
    assert_eq!(target_storage.load_access_lists().await.len(), 1);
    assert_eq!(target_storage.load_acmes().await.len(), 1);
    let restored_lists = target_storage.load_access_lists().await;
    let AuthPolicy::Basic(basic) = &restored_lists[0].list.auth else {
        panic!("the restored access list lost its Basic auth");
    };
    assert_eq!(basic.users[0].password_hash, "$argon2id$mockedhash");
    assert_eq!(
        target_storage
            .load_app_config()
            .await
            .admin
            .max_login_attempts,
        5
    );
}

#[tokio::test]
async fn config_restore_accepts_payload_larger_than_default_limit() -> anyhow::Result<()> {
    use common::{alloc_tcp_port, login_when_allowed, wait_for_listener};
    use r3v3rs3::admin::start_admin;
    use r3v3rs3::config::new_appinfo;
    use r3v3rs3::server::Server;
    use r3v3rs3_api::auth::Role;

    let dir = std::env::temp_dir().join(format!("r3-cfg-restore-{}", rand::random::<u32>()));
    std::fs::create_dir_all(&dir)?;

    let storage = TestStorage::builder()
        .account("admin", "password", Role::Admin, None)
        .build();
    let addr = alloc_tcp_port().await?.socket_addr();
    let (server, channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    tokio::spawn(start_admin(
        new_appinfo(&dir, &dir),
        addr,
        channels.command,
        channels.callback,
        channels.event.clone(),
        channels.accounts.clone(),
    ));
    wait_for_listener(addr).await?;

    let cookie = login_when_allowed(addr, "admin", "password").await?;
    restore_large_backup(addr, &cookie).await?;
    event.send(r3v3rs3_api::event::ServerEvent::Shutdown)?;
    task.await??;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A backup with a setting and a file larger than the default body limit of 2 MiB.
fn large_backup() -> ConfigBackup {
    let mut files = std::collections::BTreeMap::new();
    let large_comment = "# ".to_string() + &"x".repeat(2_500_000) + "\n";
    files.insert("proxies.toml".to_string(), large_comment);
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 7;
    ConfigBackup {
        version: "3.0.1".to_string(),
        created_at: 0,
        config,
        ports: Vec::new(),
        proxies: Vec::new(),
        access_lists: Vec::new(),
        acme: Vec::new(),
        files,
    }
}

/// Restores the large backup and checks that its setting is in effect.
async fn restore_large_backup(addr: std::net::SocketAddr, cookie: &str) -> anyhow::Result<()> {
    let client = reqwest::Client::new();
    let res = client
        .post(format!("http://{addr}/api/config/restore"))
        .header("cookie", cookie)
        .json(&large_backup())
        .send()
        .await?;
    let status = res.status();
    assert_eq!(status, reqwest::StatusCode::OK, "{}", res.text().await?);

    let restored: serde_json::Value = client
        .get(format!("http://{addr}/api/config"))
        .header("cookie", cookie)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(restored["admin"]["max_login_attempts"], 7, "{restored}");
    Ok(())
}
