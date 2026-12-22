//! The ACME DNS-01, HTTP-01 and TLS-ALPN-01 flows against Pebble, from the order to the stored
//! certificate.
//!
//! The test needs the containers of `tests/pebble/docker-compose.yml`, and `SSL_CERT_FILE`
//! must name the Pebble test CA. `make test-acme-pebble` does both.

use anyhow::Context as _;
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, post},
};
use r3v3rs3::{
    certs::Cert,
    command::ServerCommand,
    config::storage::Storage,
    discovery::{DiscoveredProxy, DiscoverySnapshot, ProxyDefinition},
    server::{
        ServerChannels,
        rpc::acme::{AddAcme, GetAcmeList},
    },
};
use r3v3rs3_api::{
    acme::{
        Acme, AcmeConfig, AcmeRequest, DNS_01, DnsProvider, HTTP_01, TLS_ALPN_01, TokenApi,
        TokenProvider,
    },
    app::AppConfig,
    discovery::{DiscoveryProvider, DiscoverySource, DiscoveryState},
    id::ShortId,
    port::PortEntry,
    proxy::{HttpProxy, ProxyKind},
};
use rustls::RootCertStore;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::ServerCertVerifier as _;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::common;
use crate::worker_test::supervise;
use common::{
    TestPort, TestStorage, alloc_tcp_port, call, http_port_entry, http_route, serve_http_upstream,
    wait_for_listener, with_server,
};

const PEBBLE_DIRECTORY: &str = "https://localhost:8470/dir";
const PEBBLE_ROOTS: &str = "https://localhost:8473/roots/0";
const CHALLTESTSRV_DNS: &str = "127.0.0.1:8471";
const CHALLTESTSRV_MANAGEMENT: &str = "http://127.0.0.1:8472";
const CERT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Provider {
    /// TXT records by record ID, as `(name, value)`.
    records: Mutex<HashMap<String, (String, String)>>,
    deleted: Mutex<Vec<String>>,
}

async fn challtestsrv(action: &str, body: Value) -> Result<(), String> {
    reqwest::Client::new()
        .post(format!("{CHALLTESTSRV_MANAGEMENT}/{action}"))
        .json(&body)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map(|_| ())
        .map_err(|err| err.to_string())
}

async fn create_record(
    State(provider): State<Arc<Provider>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, String> {
    let name = body["name"].as_str().unwrap_or_default().to_string();
    let value = body["content"].as_str().unwrap_or_default().to_string();
    challtestsrv(
        "set-txt",
        json!({ "host": format!("{name}."), "value": value }),
    )
    .await?;
    let mut records = provider.records.lock().unwrap();
    let id = format!("rec-{}", records.len() + 1);
    records.insert(id.clone(), (name, value));
    Ok(Json(json!({ "result": { "id": id } })))
}

async fn delete_record(
    State(provider): State<Arc<Provider>>,
    Path((_, id)): Path<(String, String)>,
) -> Result<Json<Value>, String> {
    let record = provider.records.lock().unwrap().get(&id).cloned();
    let Some((name, _)) = record else {
        return Err(format!("unknown record {id}"));
    };
    challtestsrv("clear-txt", json!({ "host": format!("{name}.") })).await?;
    provider.deleted.lock().unwrap().push(id.clone());
    Ok(Json(json!({ "result": { "id": id } })))
}

/// A Cloudflare API that publishes the TXT records on pebble-challtestsrv.
async fn start_provider() -> anyhow::Result<(String, Arc<Provider>)> {
    let provider = Arc::new(Provider::default());
    let app = Router::new()
        .route(
            "/zones",
            get(|| async { Json(json!({ "result": [{ "id": "zone-1" }] })) }),
        )
        .route("/zones/{zone}/dns_records", post(create_record))
        .route("/zones/{zone}/dns_records/{id}", delete(delete_record))
        .with_state(provider.clone());
    let url = serve_http_upstream(app).await?;
    Ok((url.as_str().trim_end_matches('/').to_string(), provider))
}

/// The root certificate of Pebble, from its management API. Pebble makes a new root at each
/// start, so the test cannot keep a copy.
async fn pebble_root() -> anyhow::Result<CertificateDer<'static>> {
    let ca = std::fs::read(std::env::var("SSL_CERT_FILE")?)?;
    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&ca)?)
        .build()?;
    let pem = client
        .get(PEBBLE_ROOTS)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    Ok(CertificateDer::from_pem_slice(&pem)?)
}

/// Checks that the ACME server issued the stored certificate: the chain leads to the root of
/// Pebble for a name of the certificate, and the stored key belongs to the leaf.
async fn check_issued_by_pebble(cert: &Cert) -> anyhow::Result<()> {
    let mut roots = RootCertStore::empty();
    roots.add(pebble_root().await?)?;
    let verifier = WebPkiServerVerifier::builder(Arc::new(roots)).build()?;
    let chain = cert.certificates()?;
    let (leaf, intermediates) = chain.split_first().context("an empty chain")?;
    let name = cert
        .san
        .iter()
        .map(ToString::to_string)
        .find(|name| !name.starts_with('*'))
        .context("no plain name")?;
    verifier.verify_server_cert(
        leaf,
        intermediates,
        &ServerName::try_from(name)?,
        &[],
        UnixTime::now(),
    )?;
    cert.certified_key()?;
    Ok(())
}

/// Waits for a stored certificate whose sorted subject names are `san`, and checks that Pebble
/// issued it.
async fn wait_for_cert(storage: &TestStorage, san: &[&str]) -> anyhow::Result<Arc<Cert>> {
    let deadline = tokio::time::Instant::now() + CERT_TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        let found = storage.load_certs().await.into_iter().find(|cert| {
            let mut names = cert.san.iter().map(ToString::to_string).collect::<Vec<_>>();
            names.sort();
            names == san
        });
        if let Some(cert) = found {
            check_issued_by_pebble(&cert).await?;
            return Ok(cert);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    anyhow::bail!(
        "no certificate for {san:?} after {} seconds",
        CERT_TIMEOUT.as_secs()
    )
}

/// Starts the Cloudflare API and returns it with a storage and a DNS-01 request for Pebble.
async fn pebble_setup(
    identifiers: &[&str],
    ports: Vec<PortEntry>,
) -> anyhow::Result<(Arc<Provider>, TestStorage, AcmeRequest)> {
    // The server log is the only place an order failure shows up.
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    wait_for_listener("127.0.0.1:8470".parse()?).await?;
    let (provider_url, provider) = start_provider().await?;

    let config = AppConfig {
        dns_challenge_resolver: Some(CHALLTESTSRV_DNS.parse()?),
        ..Default::default()
    };
    let storage = TestStorage::builder().config(config).ports(ports).build();
    let request = AcmeRequest {
        server_url: PEBBLE_DIRECTORY.to_string(),
        contacts: vec![],
        eab: None,
        acme: Acme {
            config: AcmeConfig {
                provider: "Pebble".to_string(),
                ..Default::default()
            },
            identifiers: identifiers
                .iter()
                .map(|name| name.parse())
                .collect::<Result<_, _>>()?,
            challenge_type: DNS_01.to_string(),
            dns_provider: Some(DnsProvider::Token(TokenProvider {
                provider: TokenApi::Cloudflare,
                api_token: "test-token".to_string(),
                api_url: Some(provider_url),
            })),
            dns_credential: None,
            dns_alias: None,
        },
    };
    Ok((provider, storage, request))
}

#[tokio::test]
#[ignore = "needs the Pebble containers, run it with make test-acme-pebble"]
async fn dns_01_issues_a_wildcard_certificate() -> anyhow::Result<()> {
    let (provider, storage, request) =
        pebble_setup(&["example.test", "*.example.test"], vec![]).await?;
    let cert_storage = storage.clone();
    with_server(storage, move |mut channels| async move {
        if let Err(err) = call(&mut channels, AddAcme { request }).await? {
            anyhow::bail!("AddAcme failed: {err}");
        }
        wait_for_cert(&cert_storage, &["*.example.test", "example.test"]).await?;
        Ok(())
    })
    .await?;

    let mut deleted = provider.deleted.lock().unwrap().clone();
    deleted.sort();
    assert_eq!(deleted, vec!["rec-1", "rec-2"]);
    Ok(())
}

/// Pebble validates TLS-ALPN-01 on port 5001 of the address that pebble-challtestsrv returns.
const PEBBLE_TLS_ALPN_ADDR: &str = "0.0.0.0:5001";

/// The Docker host address that the Pebble container reaches. `make test-acme-pebble` sets it.
fn pebble_host_ip() -> anyhow::Result<String> {
    std::env::var("PEBBLE_HOST_IP")
        .map_err(|_| anyhow::anyhow!("PEBBLE_HOST_IP is not set, run make test-acme-pebble"))
}

/// Points `host` to the server of the test and returns a request for its certificate.
async fn host_request(host: &str, challenge_type: &str) -> anyhow::Result<AcmeRequest> {
    // The test calls pebble-challtestsrv before the server starts, and the server installs the
    // crypto provider that reqwest needs, so the test installs it first.
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    wait_for_listener("127.0.0.1:8470".parse()?).await?;
    let addresses = vec![pebble_host_ip()?];
    challtestsrv("add-a", json!({ "host": host, "addresses": addresses }))
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(AcmeRequest {
        server_url: PEBBLE_DIRECTORY.to_string(),
        contacts: vec![],
        eab: None,
        acme: Acme {
            config: AcmeConfig {
                provider: "Pebble".to_string(),
                ..Default::default()
            },
            identifiers: vec![host.parse()?],
            challenge_type: challenge_type.to_string(),
            dns_provider: None,
            dns_credential: None,
            dns_alias: None,
        },
    })
}

/// Pebble validates HTTP-01 on port 5002 of the address that pebble-challtestsrv returns.
const PEBBLE_HTTP_ADDR: &str = "0.0.0.0:5002";

/// In the workers mode the ACME server reaches the worker, which serves the port, and the master
/// orders the certificate. Pebble checks the challenge at once, so the worker must answer it
/// before the master reports it as ready (RFC 8555 section 7.5.1).
#[tokio::test]
#[ignore = "needs the Pebble containers, run it with make test-acme-pebble"]
async fn http_01_issues_a_certificate_through_the_port_of_a_worker() -> anyhow::Result<()> {
    let request = host_request("worker.test", HTTP_01).await?;
    let port = TestPort::fixed(PEBBLE_HTTP_ADDR.parse()?);
    let config = AppConfig {
        http_challenge_addr: port.socket_addr(),
        ..Default::default()
    };
    let storage = TestStorage::builder()
        .config(config)
        .ports(vec![http_port_entry("web", &port)])
        .build();
    let cert_storage = storage.clone();
    let mut master = supervise("wpebble", port, storage).await?;
    add_acme_entry(&mut master.channels, request).await?;
    let issued = wait_for_cert(&cert_storage, &["worker.test"]).await;
    master.stop().await?;
    issued.map(|_| ())
}

#[tokio::test]
#[ignore = "needs the Pebble containers, run it with make test-acme-pebble"]
async fn tls_alpn_01_issues_a_certificate_without_a_port() -> anyhow::Result<()> {
    let request = host_request("alpn.test", TLS_ALPN_01).await?;
    let config = AppConfig {
        tls_alpn_challenge_addr: PEBBLE_TLS_ALPN_ADDR.parse()?,
        ..Default::default()
    };
    let storage = TestStorage::builder().config(config).build();
    let cert_storage = storage.clone();
    with_server(storage, move |mut channels| async move {
        if let Err(err) = call(&mut channels, AddAcme { request }).await? {
            anyhow::bail!("AddAcme failed: {err}");
        }
        wait_for_cert(&cert_storage, &["alpn.test"]).await?;
        Ok(())
    })
    .await
}

/// Sends a Docker snapshot with one proxy for `app.site.test` that names the ACME entry.
async fn send_running_snapshot(
    channels: &mut ServerChannels,
    acme_id: ShortId,
) -> anyhow::Result<()> {
    let http = HttpProxy {
        vhosts: vec!["app.site.test".parse()?],
        routes: vec![http_route("/", "http://127.0.0.1:1/", None)],
        ..Default::default()
    };
    let proxy = DiscoveredProxy {
        key: "app/http.app".into(),
        source: DiscoverySource::new(DiscoveryProvider::Docker, "app"),
        definition: ProxyDefinition {
            key: "http.app".into(),
            name: "app".into(),
            ports: vec!["web".into()],
            active: true,
            acme: Some(acme_id),
            kind: ProxyKind::Http(Box::new(http)),
        },
    };
    let snapshot = DiscoverySnapshot {
        provider: DiscoveryProvider::Docker,
        generation: 0,
        state: DiscoveryState::Running,
        error: None,
        proxies: Some(vec![proxy]),
        certs: vec![],
        issues: vec![],
    };
    channels
        .command
        .send(ServerCommand::SetDiscovery { snapshot })
        .await?;
    Ok(())
}

/// The names differ from the other test, so the TXT records of the parallel tests do not collide.
#[tokio::test]
#[ignore = "needs the Pebble containers, run it with make test-acme-pebble"]
async fn a_discovered_host_gets_its_own_certificate_from_the_entry() -> anyhow::Result<()> {
    let proxy_port = alloc_tcp_port().await?;
    let mut port = http_port_entry("web", &proxy_port);
    port.port.name = "web".into();
    let (_provider, storage, request) = pebble_setup(&["site.test"], vec![port]).await?;
    let cert_storage = storage.clone();
    with_server(storage, move |mut channels| async move {
        let acme_id = add_acme_entry(&mut channels, request).await?;
        let entry_cert = wait_for_cert(&cert_storage, &["site.test"]).await?;
        check_host_gets_its_own_certificate(&mut channels, &cert_storage, acme_id, entry_cert).await
    })
    .await
}

/// Adds the ACME entry and returns its id.
async fn add_acme_entry(
    channels: &mut ServerChannels,
    request: AcmeRequest,
) -> anyhow::Result<ShortId> {
    if let Err(err) = call(channels, AddAcme { request }).await? {
        anyhow::bail!("AddAcme failed: {err}");
    }
    let entries = call(channels, GetAcmeList).await??;
    let acme_id = entries
        .first()
        .ok_or_else(|| anyhow::anyhow!("no ACME entry"))?
        .id;
    Ok(acme_id)
}

/// Checks that the discovered host gets a certificate of the entry, and that the same snapshot
/// starts no other order.
async fn check_host_gets_its_own_certificate(
    channels: &mut ServerChannels,
    cert_storage: &TestStorage,
    acme_id: ShortId,
    entry_cert: Arc<Cert>,
) -> anyhow::Result<()> {
    send_running_snapshot(channels, acme_id).await?;
    let host_cert = wait_for_cert(cert_storage, &["app.site.test"]).await?;
    let acme_ids = [&entry_cert, &host_cert].map(|cert| cert.metadata.as_ref().map(|m| m.acme_id));
    assert_eq!(acme_ids, [Some(acme_id), Some(acme_id)]);

    // Each target has its own certificate, so the same snapshot starts no other order.
    send_running_snapshot(channels, acme_id).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(cert_storage.load_certs().await.len(), 2);
    Ok(())
}
