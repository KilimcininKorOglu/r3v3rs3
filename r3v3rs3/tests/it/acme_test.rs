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
    with_panel(check_silent_acme_server).await
}

/// Runs the check against the admin API of a server with the accounts `admin` and `editor`.
async fn with_panel(
    check: impl AsyncFnOnce(SocketAddr) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3v3rs3-silent-acme-{}", ShortId::new()));
    std::fs::create_dir_all(&dir)?;
    let storage = TestStorage::builder()
        .account("admin", "secret", Role::Admin, None)
        .account("editor", "secret", Role::Editor, None)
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
    let result = check(addr).await;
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

/// The session of an account in the admin API.
struct Session {
    addr: SocketAddr,
    cookie: String,
}

impl Session {
    async fn of(addr: SocketAddr, account: &str) -> anyhow::Result<Self> {
        let cookie = common::session_cookie(addr, account, "secret").await?;
        Ok(Self { addr, cookie })
    }

    /// Sends JSON to a path of the admin API.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<reqwest::Response> {
        let url = format!("http://{}/api{path}", self.addr);
        let request = reqwest::Client::new().request(method, url);
        answer(request.header("cookie", &self.cookie).json(body)).await
    }
}

/// The requirement: only an admin may point the server at an address of its own network, and the
/// metadata service of a cloud server is closed to every account.
/// Source: OWASP Server-Side Request Forgery Prevention.
#[tokio::test]
async fn an_editor_cannot_send_acme_requests_into_the_network_of_the_server() -> anyhow::Result<()>
{
    with_panel(async |addr| {
        let (internal, _) = silent_acme_server().await?;
        let port = internal.local_addr()?.port();
        let editor = Session::of(addr, "editor").await?;
        let admin = Session::of(addr, "admin").await?;
        check_internal_acme_server(&editor, port).await?;
        check_internal_dns_provider(&editor, &admin, port).await?;
        let contact = timeout(Duration::from_millis(300), internal.accept()).await;
        assert!(contact.is_err(), "the internal server got a connection");
        Ok(())
    })
    .await
}

async fn check_internal_acme_server(editor: &Session, port: u16) -> anyhow::Result<()> {
    let post = reqwest::Method::POST;
    for host in ["127.0.0.1", "localhost", "[::ffff:127.0.0.1]"] {
        let request = http_01_request("example.com", &format!("https://{host}:{port}/directory"))?;
        let body = serde_json::to_value(request)?;
        let refused = editor.send(post.clone(), "/acme", &body).await?;
        assert_eq!(refused.status(), 403, "{host}");
    }

    // The provider of the request itself follows the same rule. RFC 6761 reserves `invalid`.
    let provider = DnsProvider::Local(LocalProvider::Webhook {
        url: format!("http://127.0.0.1:{port}/hook"),
        token: String::new(),
    });
    let mut inline = request(vec!["example.com".parse()?], DNS_01, Some(provider));
    inline.server_url = "https://acme.invalid/directory".to_string();
    let body = serde_json::to_value(inline)?;
    let refused = editor.send(post, "/acme", &body).await?;
    assert_eq!(refused.status(), 403);
    Ok(())
}

fn cloudflare_at(api_url: &str) -> Value {
    let provider = json!({ "provider": "cloudflare", "api_token": "t", "api_url": api_url });
    json!({ "name": api_url, "dns_provider": provider })
}

async fn check_internal_dns_provider(
    editor: &Session,
    admin: &Session,
    port: u16,
) -> anyhow::Result<()> {
    use reqwest::Method;
    let path = "/dns_credentials";
    let internal = cloudflare_at(&format!("http://127.0.0.1:{port}"));
    let refused = editor.send(Method::POST, path, &internal).await?;
    assert_eq!(refused.status(), 403);
    let metadata = cloudflare_at("https://169.254.169.254");
    let refused = admin.send(Method::POST, path, &metadata).await?;
    assert_eq!(refused.status(), 400);

    // An admin runs its own service there, and an editor may still rename the credential.
    let created = admin.send(Method::POST, path, &internal).await?;
    assert_eq!(created.status(), 200);
    let id = created.json::<Value>().await?["id"].clone();
    let entry = format!("{path}/{}", id.as_str().context("no credential id")?);
    let replaced = editor.send(Method::PUT, &entry, &internal).await?;
    assert_eq!(replaced.status(), 403);
    let renamed = json!({ "name": "renamed" });
    let renamed = editor.send(Method::PUT, &entry, &renamed).await?;
    assert_eq!(renamed.status(), 200);

    let list = editor.send(Method::GET, path, &Value::Null).await?;
    let list = list.json::<Value>().await?;
    let expected = json!([{ "id": id, "name": "renamed", "provider": "cloudflare" }]);
    assert_eq!(list, expected);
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
