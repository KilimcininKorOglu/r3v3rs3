use r3v3rs3::{
    accounts::Caller,
    admin::start_admin,
    command::ServerCommand,
    config::{new_appinfo, storage::Storage},
    log::DatabaseLayer,
    server::rpc::{
        ErasedRpcMethod, RpcWrapper,
        config::{GetConfig, SetConfig},
    },
};
use r3v3rs3_api::{
    app::{AcmeExecConfig, AppConfig, Http2Limits, Http3Limits},
    auth::Role,
    error::Error,
};
use reqwest::Method;
use std::{net::SocketAddr, time::Duration};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{
    TestStorage, alloc_tcp_port, call, send, session_cookie, wait_for_listener, with_server,
};

#[tokio::test]
async fn set_config_persists_to_storage() -> anyhow::Result<()> {
    let storage = TestStorage::builder().build();

    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 3;
    config.admin.login_attempts_reset = Duration::from_secs(120);
    config.background_task_interval = Duration::from_secs(600);
    config.upstream_dns_resolver = Some("127.0.0.1:8600".parse()?);
    config.http2 = Http2Limits {
        max_header_list_size: 128 * 1024,
        max_pending_accept_reset_streams: 256,
    };
    config.http3 = Http3Limits {
        max_concurrent_bidi_streams: 200,
        max_concurrent_uni_streams: 20,
    };

    let expected = config.clone();
    with_server(storage.clone(), |mut channels| async move {
        let arg = Box::new(RpcWrapper::new(SetConfig { config })) as Box<dyn ErasedRpcMethod>;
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
        assert!(callback.result.is_ok());
        Ok(())
    })
    .await?;

    assert_eq!(storage.load_app_config().await, expected);
    Ok(())
}

#[tokio::test]
async fn set_config_carries_the_exec_programs_of_the_file() -> anyhow::Result<()> {
    let file_config = AppConfig {
        acme_exec: AcmeExecConfig {
            programs: vec!["/usr/local/bin/r3v3rs3-dns-hook".into()],
            timeout: Duration::from_secs(5),
        },
        ..Default::default()
    };
    let storage = TestStorage::builder().config(file_config.clone()).build();

    // The exec allowlist travels with the settings.
    let mut config = AppConfig::default();
    config.acme_exec.programs = vec!["/bin/sh".into()];
    config.acme_exec.timeout = Duration::from_secs(9);
    config.background_task_interval = Duration::from_secs(600);

    with_server(storage.clone(), |mut channels| async move {
        let arg = Box::new(RpcWrapper::new(SetConfig { config })) as Box<dyn ErasedRpcMethod>;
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
        assert!(callback.result.is_ok());
        Ok(())
    })
    .await?;

    let saved = storage.load_app_config().await;
    assert_eq!(
        saved.acme_exec,
        AcmeExecConfig {
            programs: vec!["/bin/sh".into()],
            timeout: Duration::from_secs(9),
        }
    );
    assert_eq!(saved.background_task_interval, Duration::from_secs(600));
    Ok(())
}

type DurationField = fn(&mut AppConfig) -> &mut Duration;

/// The settings that break the server at zero: the interval stops the server loop, a retention
/// deletes every entry, the reset turns the limit of failed sign-ins off, and the timeout ends
/// every exec DNS program at its start.
const POSITIVE_DURATIONS: [(&str, DurationField); 5] = [
    ("background_task_interval", |config| {
        &mut config.background_task_interval
    }),
    ("admin.login_attempts_reset", |config| {
        &mut config.admin.login_attempts_reset
    }),
    ("log.database_log_retention", |config| {
        &mut config.log.database_log_retention
    }),
    ("log.audit_log_retention", |config| {
        &mut config.log.audit_log_retention
    }),
    ("acme_exec.timeout", |config| &mut config.acme_exec.timeout),
];

fn config_with_three_attempts() -> AppConfig {
    let mut config = AppConfig::default();
    config.admin.max_login_attempts = 3;
    config
}

/// A setting that breaks the server at zero must never reach the storage, because the next start
/// reads it from there.
#[tokio::test]
async fn a_zero_duration_is_refused_and_the_saved_settings_stay() -> anyhow::Result<()> {
    let saved = config_with_three_attempts();
    let storage = TestStorage::builder().config(saved.clone()).build();
    with_server(storage.clone(), |mut channels| async move {
        for (name, field) in POSITIVE_DURATIONS {
            let mut config = AppConfig::default();
            *field(&mut config) = Duration::ZERO;
            let result = call(&mut channels, SetConfig { config }).await?;
            assert!(
                matches!(&result, Err(Error::ZeroDuration { name: refused }) if refused == name),
                "{name}: {result:?}"
            );
        }
        Ok(())
    })
    .await?;
    assert_eq!(storage.load_app_config().await, saved);
    Ok(())
}

/// An earlier version could save a zero. The server must start with it, keep its logs and keep
/// the limit of failed sign-ins on.
#[tokio::test]
async fn a_saved_zero_duration_does_not_stop_the_server() -> anyhow::Result<()> {
    let mut zero = AppConfig::default();
    for (_, field) in POSITIVE_DURATIONS {
        *field(&mut zero) = Duration::ZERO;
    }
    let storage = TestStorage::builder().config(zero).build();
    with_server(storage, |mut channels| async move {
        let answer =
            tokio::time::timeout(Duration::from_secs(5), call(&mut channels, GetConfig)).await;
        let Ok(Ok(Ok(mut config))) = answer else {
            panic!("the server does not answer");
        };
        for (name, field) in POSITIVE_DURATIONS {
            assert!(!field(&mut config).is_zero(), "{name}");
        }
        Ok(())
    })
    .await
}

/// `0s` is a valid duration text, so the admin API must refuse the value itself.
#[tokio::test]
async fn the_admin_api_answers_400_to_a_zero_duration() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-zero-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let addr = alloc_tcp_port().await?.socket_addr();
    let saved = config_with_three_attempts();
    let storage = TestStorage::builder()
        .config(saved.clone())
        .account("admin", "admin-secret", Role::Admin, None)
        .build();
    let app_info = new_appinfo(&dir, &dir);
    let result = with_server(storage.clone(), |channels| async move {
        tokio::spawn(start_admin(
            app_info,
            addr,
            channels.command,
            channels.callback,
            channels.event.clone(),
            channels.accounts.clone(),
        ));
        wait_for_listener(addr).await?;
        let admin = session_cookie(addr, "admin", "admin-secret").await?;
        put_zero_durations(addr, &admin).await
    })
    .await;
    std::fs::remove_dir_all(&dir)?;
    result?;
    assert_eq!(storage.load_app_config().await, saved);
    Ok(())
}

async fn put_zero_durations(addr: SocketAddr, admin: &str) -> anyhow::Result<()> {
    for (name, _) in POSITIVE_DURATIONS {
        let mut config = serde_json::to_value(AppConfig::default())?;
        let path = format!("/{}", name.replace('.', "/"));
        *config
            .pointer_mut(&path)
            .ok_or_else(|| anyhow::anyhow!("no setting at {path}"))? = "0s".into();
        let (status, body) = send(addr, Method::PUT, "/api/config", admin, Some(config)).await?;
        assert_eq!(status, 400, "{name}: {body}");
        assert!(body.contains(name), "{name}: {body}");
    }
    Ok(())
}
