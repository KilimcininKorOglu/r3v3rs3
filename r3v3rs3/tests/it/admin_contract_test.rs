//! Compares the real answers of the admin API with its OpenAPI document. A generated client reads
//! the paths, the statuses, the fields and the security of an operation from the document (OpenAPI
//! 3.1, Operation Object), so an answer that the document does not describe breaks that client.

use r3v3rs3::{admin::start_admin, config::new_appinfo, log::DatabaseLayer, server::Server};
use r3v3rs3_api::{app::AppConfig, event::ServerEvent, id::ShortId};
use reqwest::header::{CONTENT_TYPE, COOKIE};
use reqwest::{Client, Method, redirect::Policy};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tracing_subscriber::filter::LevelFilter;

use crate::admin_openapi_test::OPERATIONS;
use crate::common;
use crate::role_matrix_test::concrete_path;
use common::{TestStorage, admin_session_cookie, alloc_tcp_port, wait_for_listener};

/// The operations that need no session. Every other operation must refuse a caller without one
/// (OWASP A01, Broken Access Control: deny by default, except for public resources).
const PUBLIC: [(&str, &str); 13] = [
    // The metadata of the authorization server (RFC 8414 section 3, RFC 9728 section 3).
    ("get", "/.well-known/oauth-authorization-server"),
    ("get", "/.well-known/oauth-protected-resource"),
    ("get", "/.well-known/oauth-protected-resource/api/mcp"),
    // A client registers and gets its token before it has one (RFC 7591, RFC 6749 section 3.2).
    ("post", "/oauth/register"),
    ("post", "/oauth/token"),
    // The probes of a load balancer.
    ("get", "/healthz"),
    ("get", "/readyz"),
    // Signing in and out.
    ("post", "/api/login"),
    ("post", "/api/logout"),
    ("get", "/api/auth/passkey/challenge"),
    // The Git provider signs its webhook and returns the state of its callback.
    ("post", "/hooks/apps/{id}"),
    ("get", "/oauth/git/callback"),
    // The consent page sends a browser without a session to the sign-in page.
    ("get", "/oauth/authorize"),
];

/// The reads without a path parameter that cannot answer 200 here.
const NOT_READABLE: [&str; 6] = [
    // Need the query of a client or of a Git provider.
    "/oauth/authorize",
    "/oauth/git/callback",
    // Needs the domain in the query, and then asks a DNS server.
    "/api/certs/verify_cname",
    // Need an S3 target.
    "/api/databases/s3/backups",
    "/api/databases/s3/download",
    "/api/disaster-recovery/s3/backups",
];

/// A resource that the test creates, so the API returns an entry to compare.
struct Seed {
    collection: &'static str,
    body: Value,
    /// Fields that the API takes and must never return.
    write_only: &'static [&'static str],
}

fn seed(collection: &'static str, body: Value) -> Seed {
    Seed {
        collection,
        body,
        write_only: &[],
    }
}

/// The request bodies are written by hand, as the documented contract of the clients: a field
/// that the API renames or removes is missing from the entry that the API returns.
fn seeds(port: SocketAddr) -> Vec<Seed> {
    let mut seeds = vec![
        seed(
            "/api/ports",
            json!({"name": "web", "listen": format!("/ip4/{}/tcp/{}", port.ip(), port.port())}),
        ),
        seed(
            "/api/access_lists",
            json!({"name": "Office", "ip_filter": {"allow": ["10.0.0.0/8"]}}),
        ),
        seed(
            "/api/proxies",
            json!({
                "name": "shop",
                "protocol": "http",
                "vhosts": ["shop.example.com"],
                "routes": [{"path": "/", "servers": [{"url": "http://127.0.0.1:9/"}]}],
            }),
        ),
        seed(
            "/api/env-groups",
            json!({
                "name": "shared",
                "description": "Shared variables",
                "variables": [{"key": "MODE", "value": "production", "secret": false}],
            }),
        ),
        seed(
            "/api/projects",
            json!({"name": "Store", "description": "The web shop"}),
        ),
        seed("/api/targets", json!({"name": "edge-1", "region": "eu"})),
        seed("/api/auth/tokens", json!({"name": "CI", "scope": "read"})),
        seed(
            "/api/apps",
            json!({
                "name": "shop",
                "target": "local",
                "spec": {
                    "source": {"type": "image", "image": "nginx:1.27"},
                    "port": 80,
                    "domains": ["www.example.com"],
                },
            }),
        ),
    ];
    seeds.push(sealed_seed(
        "/api/registries",
        json!({"server": "registry.example.com", "username": "ci"}),
        &["password"],
    ));
    seeds.push(sealed_seed(
        "/api/webhooks",
        json!({
            "name": "Alerts",
            "url": "https://hooks.example.com/r3v3rs3",
            "enabled": true,
            "events": ["deploy.success"],
        }),
        &["secret"],
    ));
    seeds.push(sealed_seed(
        "/api/accounts",
        json!({"username": "reader", "role": "viewer"}),
        &["password"],
    ));
    seeds
}

/// A resource with write-only fields. Each gets a random value, which no answer can hold by
/// chance.
fn sealed_seed(
    collection: &'static str,
    mut body: Value,
    write_only: &'static [&'static str],
) -> Seed {
    for field in write_only {
        body[*field] = json!(format!("{}-{}", ShortId::new(), ShortId::new()));
    }
    Seed {
        collection,
        body,
        write_only,
    }
}

/// Whether the schema describes the fields of an object, itself or through a reference.
fn names_fields(schema: &Value) -> bool {
    ["$ref", "properties", "allOf", "anyOf", "oneOf"]
        .iter()
        .any(|key| schema.get(key).is_some())
}

/// Makes the schema refuse a field that it does not name.
fn close(schema: &mut Value) {
    if names_fields(schema) {
        *schema = json!({"allOf": [schema.take()], "unevaluatedProperties": false});
    }
}

/// Closes the schema of every field, list entry and map value below `value`. A composed schema
/// (`allOf`) stays open inside, because one part does not name the fields of the other parts.
fn close_nested(value: &mut Value) {
    match value {
        Value::Array(list) => list.iter_mut().for_each(close_nested),
        Value::Object(map) => {
            map.values_mut().for_each(close_nested);
            if let Some(Value::Object(fields)) = map.get_mut("properties") {
                fields.values_mut().for_each(close);
            }
            for key in ["items", "additionalProperties"] {
                map.get_mut(key).into_iter().for_each(close);
            }
        }
        _ => {}
    }
}

/// The served OpenAPI document and the differences that the test found.
struct Contract {
    client: Client,
    addr: SocketAddr,
    document: Value,
    wrong: Vec<String>,
}

impl Contract {
    fn operation(&self, method: &str, path: &str) -> &Value {
        &self.document["paths"][path][method]
    }

    /// The documented media types of an answer with their schemas, if it has a body.
    fn content(&self, method: &str, path: &str, status: u16) -> Option<&Value> {
        self.operation(method, path)["responses"][status.to_string()].get("content")
    }

    /// The JSON schema of an answer, if the document has one for the status.
    fn schema(&self, method: &str, path: &str, status: u16) -> Option<&Value> {
        self.content(method, path, status)?
            .get("application/json")?
            .get("schema")
    }

    /// Sends the request to `target` and compares the answer with the operation of the document.
    async fn call(
        &mut self,
        (method, path): (&str, &str),
        target: &str,
        (cookie, body): (&str, Option<Value>),
    ) -> anyhow::Result<(u16, String)> {
        let verb: Method = method.to_uppercase().parse()?;
        let mut request = self
            .client
            .request(verb, format!("http://{}{target}", self.addr))
            .header(COOKIE, cookie);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status().as_u16();
        let media_type = match response.headers().get(CONTENT_TYPE) {
            Some(value) => value.to_str()?.split(';').next().unwrap_or("").to_string(),
            None => String::new(),
        };
        let text = response.text().await?;
        self.check((method, path), status, (&media_type, &text));
        Ok((status, text))
    }

    /// Compares an answer with the document: the status and the media type must be there, and a
    /// JSON body must have the documented fields and types, and no field that the document does
    /// not name.
    fn check(
        &mut self,
        (method, path): (&str, &str),
        status: u16,
        (media_type, body): (&str, &str),
    ) {
        let name = format!("{method} {path} {status}");
        if self.operation(method, path)["responses"]
            .get(status.to_string())
            .is_none()
        {
            self.wrong
                .push(format!("{name}: the status is undocumented: {body}"));
            return;
        }
        let Some(content) = self.content(method, path, status) else {
            return;
        };
        if content.get(media_type).is_none() {
            self.wrong.push(format!(
                "{name}: the media type '{media_type}' is undocumented: {body}"
            ));
            return;
        }
        if media_type != "application/json" {
            return;
        }
        let schema = &content[media_type]["schema"];
        let errors = match serde_json::from_str(body) {
            Ok(body) => schema_errors(&self.document, schema, &body),
            Err(err) => vec![format!("no JSON ({err}): {body}")],
        };
        self.wrong
            .extend(errors.into_iter().map(|err| format!("{name}: {err}")));
    }
}

/// The differences between a value and a schema of the document.
fn schema_errors(document: &Value, schema: &Value, value: &Value) -> Vec<String> {
    let mut root = schema.clone();
    close(&mut root);
    root["components"] = document["components"].clone();
    match jsonschema::draft202012::new(&root) {
        Ok(validator) => validator
            .iter_errors(value)
            .map(|err| format!("{err} at '{}'", err.instance_path()))
            .collect(),
        Err(err) => vec![format!("invalid schema: {err}")],
    }
}

/// Whether `found` holds every field of `sent` with the same value.
fn holds(found: &Value, sent: &Value) -> bool {
    match (found, sent) {
        (Value::Object(found), Value::Object(sent)) => sent
            .iter()
            .all(|(key, value)| found.get(key).is_some_and(|found| holds(found, value))),
        (Value::Array(found), Value::Array(sent)) => {
            found.len() == sent.len() && found.iter().zip(sent).all(|(a, b)| holds(a, b))
        }
        _ => found == sent,
    }
}

/// The entry of the list that carries the name of the sent resource, with its id.
fn entry_of(list: &str, sent: &Value) -> anyhow::Result<Option<(String, Value)>> {
    let same_name = |entry: &Value| {
        ["name", "server", "username"]
            .iter()
            .find(|key| sent.get(**key).is_some())
            .is_some_and(|key| entry.get(key) == sent.get(key))
    };
    let list: Vec<Value> = serde_json::from_str(list)?;
    Ok(list.into_iter().find(same_name).and_then(|entry| {
        let id = entry.get("id").unwrap_or(&entry["username"]);
        Some((id.as_str()?.to_string(), entry))
    }))
}

/// Creates the resource and compares what the API returns for it. Returns the id of the resource.
async fn create(
    contract: &mut Contract,
    cookie: &str,
    seed: &Seed,
) -> anyhow::Result<Option<String>> {
    let path = seed.collection;
    let body = Some(seed.body.clone());
    let (status, text) = contract.call(("post", path), path, (cookie, body)).await?;
    if status >= 300 {
        contract
            .wrong
            .push(format!("post {path} refused: {status} {text}"));
        return Ok(None);
    }

    let (_, mut text) = contract.call(("get", path), path, (cookie, None)).await?;
    let Some((id, mut entry)) = entry_of(&text, &seed.body)? else {
        contract
            .wrong
            .push(format!("get {path} does not list the new entry: {text}"));
        return Ok(None);
    };

    // A list can hold a summary, so the resource itself is read where the API offers it.
    let one = format!("{path}/{{id}}");
    if contract.schema("get", &one, 200).is_some() {
        let target = format!("{path}/{id}");
        let (_, answer) = contract
            .call(("get", &one), &target, (cookie, None))
            .await?;
        entry = serde_json::from_str(&answer)?;
        text.push_str(&answer);
    }
    check_entry(contract, seed, (&entry, &text));
    Ok(Some(id))
}

/// The returned entry must hold every sent field, and no answer may hold a write-only value.
fn check_entry(contract: &mut Contract, seed: &Seed, (entry, answers): (&Value, &str)) {
    let path = seed.collection;
    let mut sent = seed.body.clone();
    for field in seed.write_only {
        let secret = sent[*field].take();
        if secret
            .as_str()
            .is_none_or(|secret| answers.contains(secret))
        {
            contract.wrong.push(format!("get {path} returns {field}"));
        }
        sent.as_object_mut().map(|sent| sent.remove(*field));
    }
    if !holds(entry, &sent) {
        contract
            .wrong
            .push(format!("{path} does not return {sent}: {entry}"));
    }
}

/// The path of an operation with the ids of the created resources, and whether it must answer 200:
/// a created resource and a read without a path parameter exist.
fn filled_path(path: &str, ids: &BTreeMap<&str, String>) -> (String, bool) {
    for (collection, id) in ids {
        let rest = path
            .strip_prefix(collection)
            .and_then(|rest| rest.strip_prefix("/{"))
            .and_then(|rest| rest.split_once('}'));
        if let Some((_, rest)) = rest {
            return (
                format!("{collection}/{id}{}", concrete_path(rest)),
                rest.is_empty(),
            );
        }
    }
    let exists = !path.contains('{') && !NOT_READABLE.contains(&path);
    (concrete_path(path), exists)
}

/// Reads every operation with a documented body and compares the answers. None of them asks a
/// host outside the test: the S3 target, the Git connections and the DNS query do not exist.
async fn check_reads(
    contract: &mut Contract,
    cookie: &str,
    ids: &BTreeMap<&str, String>,
) -> anyhow::Result<()> {
    for (method, path) in OPERATIONS.iter().filter(|(method, _)| *method == "get") {
        // An event stream does not end, so it has no answer to compare.
        let content = contract.content(method, path, 200);
        if content.is_none_or(|content| content.get("text/event-stream").is_some()) {
            continue;
        }
        let (target, exists) = filled_path(path, ids);
        let (status, text) = contract
            .call((method, path), &target, (cookie, None))
            .await?;
        if exists && status != 200 {
            contract
                .wrong
                .push(format!("get {target} answers {status}: {text}"));
        }
    }
    Ok(())
}

/// The document makes exactly the listed operations public, and every other one refuses a caller
/// without a session with 401 (RFC 9110 section 15.5.2).
async fn check_security(contract: &mut Contract) -> anyhow::Result<()> {
    let public = BTreeSet::from(PUBLIC);
    for (method, path) in OPERATIONS {
        let documented = contract.operation(method, path)["security"] == json!([{}]);
        let listed = public.contains(&(method, path));
        if documented != listed {
            contract.wrong.push(format!(
                "{method} {path}: documented as public: {documented}"
            ));
        }
        if listed {
            continue;
        }
        let target = concrete_path(path);
        let (status, _) = contract
            .call((method, path), &target, ("", Some(json!({}))))
            .await?;
        if status != 401 {
            contract
                .wrong
                .push(format!("{method} {path} without a session: {status}"));
        }
    }
    Ok(())
}

/// The settings and the created resources, as the API returns them.
async fn stored(
    contract: &mut Contract,
    cookie: &str,
    ids: &BTreeMap<&str, String>,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut stored = Vec::new();
    for path in ids.keys().chain(["/api/config"].iter()) {
        let (_, text) = contract.call(("get", path), path, (cookie, None)).await?;
        stored.push((path.to_string(), text));
    }
    Ok(stored)
}

/// Reads the served document, with every schema closed.
async fn open_contract(addr: SocketAddr, cookie: &str) -> anyhow::Result<Contract> {
    let (_, text) = common::send(addr, Method::GET, "/api/openapi.json", cookie, None).await?;
    let mut document = serde_json::from_str(&text)?;
    close_nested(&mut document);
    Ok(Contract {
        // A redirect is an answer of its own, and an answer that never ends is wrong.
        client: Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?,
        addr,
        document,
        wrong: Vec::new(),
    })
}

/// Creates every seed and returns the ids by collection.
async fn create_seeds(
    contract: &mut Contract,
    cookie: &str,
) -> anyhow::Result<BTreeMap<&'static str, String>> {
    let port = alloc_tcp_port().await?;
    let mut ids = BTreeMap::new();
    for seed in seeds(port.socket_addr()) {
        if let Some(id) = create(contract, cookie, &seed).await? {
            ids.insert(seed.collection, id);
        }
    }
    Ok(ids)
}

/// The requests without a session are refused and change nothing.
async fn check_refusals(
    contract: &mut Contract,
    cookie: &str,
    ids: &BTreeMap<&str, String>,
) -> anyhow::Result<()> {
    let before = stored(contract, cookie, ids).await?;
    check_security(contract).await?;
    let after = stored(contract, cookie, ids).await?;
    anyhow::ensure!(
        before == after,
        "a refused request changed {before:?} to {after:?}"
    );
    Ok(())
}

async fn check_contract(addr: SocketAddr) -> anyhow::Result<()> {
    let cookie = admin_session_cookie(addr).await?;
    let mut contract = open_contract(addr, &cookie).await?;
    let ids = create_seeds(&mut contract, &cookie).await?;
    check_reads(&mut contract, &cookie, &ids).await?;
    check_refusals(&mut contract, &cookie, &ids).await?;

    let wrong = contract.wrong;
    anyhow::ensure!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    Ok(())
}

/// Runs a server with the platform and its admin API in `dir`, and checks it.
async fn check_server(dir: &Path) -> anyhow::Result<()> {
    DatabaseLayer::new(&dir.join("log.db"), LevelFilter::INFO).await?;
    let mut config = AppConfig::default();
    config.platform.enabled = true;
    // A remote target needs the port that its agent connects to.
    config.platform.agent_port = Some(alloc_tcp_port().await?.socket_addr().port());
    let storage = TestStorage::builder()
        .config(config)
        .accounts([("admin".to_string(), "secret".to_string())].into())
        .build();
    let (server, channels) = Server::new(new_appinfo(dir, dir), storage).await;
    let event = channels.event.clone();
    let task = tokio::spawn(server.start());
    let addr = alloc_tcp_port().await?.socket_addr();
    tokio::spawn(start_admin(
        new_appinfo(dir, dir),
        addr,
        channels.command,
        channels.callback,
        channels.event,
        channels.accounts,
    ));
    wait_for_listener(addr).await?;
    let result = check_contract(addr).await;
    event.send(ServerEvent::Shutdown)?;
    task.await??;
    result
}

#[tokio::test]
async fn every_answer_matches_the_openapi_document() -> anyhow::Result<()> {
    let unique = hex::encode(rand::random::<[u8; 8]>());
    let dir = std::env::temp_dir().join(format!("r3v3rs3-contract-{unique}"));
    std::fs::create_dir_all(&dir)?;
    let result = check_server(&dir).await;
    std::fs::remove_dir_all(&dir)?;
    result
}
