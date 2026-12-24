use anyhow::Context as _;
use r3v3rs3::{
    accounts::Caller,
    admin::start_admin,
    command::ServerCommand,
    config::new_appinfo,
    log::DatabaseLayer,
    server::{
        Server,
        rpc::{
            ErasedRpcMethod, RpcWrapper,
            acme::{CheckAcme, RequestAcme},
        },
    },
};
use r3v3rs3_api::{
    acme::{Acme, AcmeConfig, AcmeRequest, DNS_01, DnsProvider, HTTP_01, LocalProvider},
    auth::Role,
    error::Error,
    event::ServerEvent,
    id::ShortId,
    subject_name::SubjectName,
};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{net::TcpListener, time::timeout};
use tracing_subscriber::filter::LevelFilter;

use crate::common;
use common::{TestStorage, admin_session_cookie, alloc_tcp_port, wait_for_listener, with_server};

/// A request whose account creation fails, so a validation error is the only other result.
fn request(
    identifiers: Vec<SubjectName>,
    challenge_type: &str,
    dns_provider: Option<DnsProvider>,
) -> AcmeRequest {
    AcmeRequest {
        // Nothing listens here, so reaching account creation fails with a different error.
        server_url: "http://127.0.0.1:1/directory".to_string(),
        contacts: vec![],
        eab: None,
        acme: Acme {
            config: AcmeConfig::default(),
            identifiers,
            challenge_type: challenge_type.to_string(),
            dns_provider,
            dns_credential: None,
            dns_alias: None,
        },
    }
}

/// Sends an RPC method whose output is `()` to a server and returns the result of the call.
async fn call_rpc_unit(arg: Box<dyn ErasedRpcMethod>) -> anyhow::Result<Result<(), Error>> {
    let storage = TestStorage::builder().build();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    with_server(storage, move |mut channels| async move {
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
        let _ = sender.send(callback.result.map(|_| ()));
        Ok(())
    })
    .await?;
    Ok(receiver.await?)
}

/// Checks the request the way the admin API does before it creates the account, and returns the
/// result.
async fn add_acme(request: AcmeRequest) -> anyhow::Result<Result<(), Error>> {
    let acme = request.acme;
    call_rpc_unit(Box::new(RpcWrapper::new(CheckAcme { acme }))).await
}

/// Sends the order request to a server and returns the result of the call.
async fn request_acme(id: &str) -> anyhow::Result<Result<(), Error>> {
    let id: ShortId = id.parse()?;
    call_rpc_unit(Box::new(RpcWrapper::new(RequestAcme { id }))).await
}

#[tokio::test]
async fn a_wildcard_request_with_http_01_is_rejected_before_the_account_is_created()
-> anyhow::Result<()> {
    let identifiers = vec!["example.com".parse()?, "*.example.com".parse()?];
    let result = add_acme(request(identifiers, HTTP_01, None)).await?;
    assert!(matches!(
        result,
        Err(Error::AcmeWildcardNeedsDnsChallenge { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn an_exec_program_outside_the_allowlist_is_rejected_before_the_account_is_created()
-> anyhow::Result<()> {
    let provider = DnsProvider::Local(LocalProvider::Exec {
        program: "/bin/sh".to_string(),
    });
    let result = add_acme(request(
        vec!["example.com".parse()?],
        DNS_01,
        Some(provider),
    ))
    .await?;
    assert!(matches!(
        result,
        Err(Error::AcmeExecProgramNotAllowed { program }) if program == "/bin/sh"
    ));
    Ok(())
}

/// The longest time that a request may take while an ACME server does not answer another one.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The requirement: an ACME server that takes the connection and never answers holds up only the
/// request that waits for it. The admin API still answers the others, and it refuses an invalid
/// request without asking the ACME server.
#[tokio::test]
async fn a_silent_acme_server_does_not_hold_up_the_admin_api() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-silent-acme-{}", ShortId::new()));
    std::fs::create_dir_all(&dir)?;
    let storage = TestStorage::builder()
        .account("admin", "secret", Role::Admin, None)
        .build();
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let addr = alloc_tcp_port().await?.socket_addr();
    let (server, channels) = Server::new(new_appinfo(&dir, &dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    tokio::spawn(start_admin(
        new_appinfo(&dir, &dir),
        addr,
        channels.command,
        channels.callback,
        channels.event,
        channels.accounts,
    ));
    wait_for_listener(addr).await?;
    let result = check_silent_acme_server(addr).await;
    event.send(ServerEvent::Shutdown)?;
    task.await??;
    std::fs::remove_dir_all(&dir)?;
    result
}

async fn check_silent_acme_server(addr: SocketAddr) -> anyhow::Result<()> {
    let (acme_server, server_url) = silent_acme_server().await?;
    let url = format!("http://{addr}/api/acme");
    let cookie = admin_session_cookie(addr).await?;
    let client = reqwest::Client::new();

    // HTTP-01 proves the control of one host, so it cannot validate a wildcard name.
    let wildcard = http_01_request("*.example.com", &server_url)?;
    let refused = client.post(&url).header("cookie", &cookie).json(&wildcard);
    assert_eq!(answer(refused).await?.status(), 400);

    let valid = http_01_request("example.com", &server_url)?;
    let waiting = client.post(&url).header("cookie", &cookie).json(&valid);
    let waiting = tokio::spawn(waiting.send());
    // The connection stays open without an answer until the end of the test.
    let _connection = timeout(ANSWER_TIMEOUT, acme_server.accept()).await??;

    let list = answer(client.get(&url).header("cookie", &cookie)).await?;
    assert_eq!(list.status(), 200);
    assert_eq!(list.json::<Value>().await?, json!([]));
    waiting.abort();
    Ok(())
}

/// Listens as an ACME server that never answers and returns its directory URL.
async fn silent_acme_server() -> anyhow::Result<(TcpListener, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("https://{}/directory", listener.local_addr()?);
    Ok((listener, url))
}

/// Returns a request for an HTTP-01 certificate of the domain from the ACME server.
fn http_01_request(domain: &str, server_url: &str) -> anyhow::Result<AcmeRequest> {
    let mut request = request(vec![domain.parse()?], HTTP_01, None);
    request.server_url = server_url.to_string();
    Ok(request)
}

/// Sends the request and fails when the admin API does not answer in time.
async fn answer(request: reqwest::RequestBuilder) -> anyhow::Result<reqwest::Response> {
    let response = timeout(ANSWER_TIMEOUT, request.send())
        .await
        .context("the admin API waits for the ACME server")??;
    Ok(response)
}

#[tokio::test]
async fn an_order_request_for_an_unknown_entry_answers_id_not_found() -> anyhow::Result<()> {
    let result = request_acme("zzz-zzz").await?;
    assert!(matches!(result, Err(Error::IdNotFound { id }) if id == "zzz-zzz"));
    Ok(())
}

#[tokio::test]
async fn adding_acme_with_invalid_renewal_days_is_rejected() -> anyhow::Result<()> {
    let mut req = request(vec!["example.com".parse()?], HTTP_01, None);
    req.acme.config.renewal_days = 0;
    let result = add_acme(req).await?;
    assert!(matches!(
        result,
        Err(Error::AcmeRenewalDaysInvalid {
            min: 1,
            max: 89,
            days: 0
        })
    ));

    let mut req_overflow = request(vec!["example.com".parse()?], HTTP_01, None);
    req_overflow.acme.config.renewal_days = 90;
    let result_overflow = add_acme(req_overflow).await?;
    assert!(matches!(
        result_overflow,
        Err(Error::AcmeRenewalDaysInvalid {
            min: 1,
            max: 89,
            days: 90
        })
    ));
    Ok(())
}
