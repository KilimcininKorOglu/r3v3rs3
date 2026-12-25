//! Tests of the API client.

use super::accounts::{
    account_path, build_account_create_payload, build_account_update, build_token_create_payload,
};
use super::backups::build_pitr_restore_payload;
use super::cron::build_cron_update_payload;
use super::databases::engine_key;
use super::git::build_git_connection_payload;
use super::manifest::{extract_manifest_items, parse_manifest};
use super::registries::build_registry_payload;
use super::security::apply_quarantine_args;
use super::traffic::replay_request;
use super::*;

fn log_entry(host: &str) -> r3v3rs3_api::traffic::AccessLogEntry {
    serde_json::from_value(serde_json::json!({
        "id": 7,
        "timestamp": 0,
        "client_ip": "192.0.2.10",
        "method": "POST",
        "host": host,
        "uri": "/orders?page=2",
        "status": 502,
        "latency_ms": 1.5,
        "proto": "https",
        "request_headers": [{ "name": "content-type", "value": "application/json" }],
        "request_body": "{\"item\":3}"
    }))
    .unwrap()
}

/// Source: the purpose of `r3 traffic replay-request --entry`, which sends the captured request
/// again. A POST without its body is another request (RFC 9110 section 6.4), and so is one to
/// another scheme (section 4.2.2).
#[test]
fn a_replayed_entry_sends_the_captured_request() {
    let entry = log_entry("app.example.com");
    let headers = entry.request_headers.clone();

    let request = replay_request(entry).unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://app.example.com/orders?page=2");
    assert_eq!(request.headers, headers);
    assert_eq!(request.body.as_deref(), Some("{\"item\":3}"));
}

/// Source: the attack that `AccessLogEntry::request_url` stops. A client without a host must not
/// choose where the replay goes.
#[test]
fn an_entry_without_a_host_is_not_replayed() {
    assert!(replay_request(log_entry("")).is_err());
}

#[test]
fn the_quarantine_flags_replace_only_the_given_lists() {
    let mut config = r3v3rs3_api::quarantine::AutoQuarantineConfig::default();
    let patterns = config.scanner_patterns.clone();
    let args = SetQuarantineConfigArgs {
        block_status_codes: Some("404, 401".into()),
        ..Default::default()
    };
    apply_quarantine_args(&mut config, args).unwrap();
    assert_eq!(config.block_status_codes, [404, 401]);
    assert_eq!(config.scanner_patterns, patterns);
}

#[test]
fn a_status_code_that_is_not_a_number_is_refused() {
    let mut config = r3v3rs3_api::quarantine::AutoQuarantineConfig::default();
    let args = SetQuarantineConfigArgs {
        block_status_codes: Some("404,abc".into()),
        ..Default::default()
    };
    assert!(apply_quarantine_args(&mut config, args).is_err());
    assert_eq!(config.block_status_codes, [404, 403]);
}

#[test]
fn the_allowed_ips_flag_takes_addresses_and_networks() {
    let mut config = r3v3rs3_api::quarantine::AutoQuarantineConfig::default();
    let args = SetQuarantineConfigArgs {
        allowed_ips: Some("198.51.100.0/24, 203.0.113.9".into()),
        ..Default::default()
    };
    apply_quarantine_args(&mut config, args).unwrap();
    assert!(config.allows(&"198.51.100.20".parse().unwrap()));
    assert!(config.allows(&"203.0.113.9".parse().unwrap()));
    assert!(!config.allows(&"203.0.113.10".parse().unwrap()));
}

#[test]
fn a_long_engine_name_maps_to_its_catalog_key() {
    assert_eq!(engine_key("PostgreSQL"), "postgres");
    assert_eq!(engine_key("mongo"), "mongodb");
    assert_eq!(engine_key("mariadb"), "mariadb");
}

#[test]
fn parses_map_manifest_json() {
    let json = r#"{
            "ports": [{"listen": "/ip4/0.0.0.0/tcp/80"}],
            "proxies": [{"name": "web", "protocol": "http"}],
            "apps": [{"spec": {"name": "myapp"}}]
        }"#;
    let val = parse_manifest(json).unwrap();
    let items = extract_manifest_items(val);
    assert_eq!(items.ports.len(), 1);
    assert_eq!(items.proxies.len(), 1);
    assert_eq!(items.apps.len(), 1);
}

#[test]
fn parses_list_manifest_yaml() {
    let yaml = r#"
- kind: port
  listen: /ip4/0.0.0.0/tcp/443
- kind: proxy
  name: api
- kind: app
  name: backend
"#;
    let val = parse_manifest(yaml).unwrap();
    let items = extract_manifest_items(val);
    assert_eq!(items.ports.len(), 1);
    assert_eq!(items.proxies.len(), 1);
    assert_eq!(items.apps.len(), 1);
}

#[test]
fn parses_single_resource_yaml() {
    let yaml = r#"
kind: proxy
name: single-proxy
protocol: http
"#;
    let val = parse_manifest(yaml).unwrap();
    let items = extract_manifest_items(val);
    assert_eq!(items.proxies.len(), 1);
    assert_eq!(items.ports.len(), 0);
    assert_eq!(items.apps.len(), 0);
}

#[test]
fn load_payload_parses_json_and_yaml() {
    let json_str = r#"{"name": "test-proxy", "protocol": "http"}"#;
    let val = load_payload(json_str).unwrap();
    assert_eq!(val["name"], "test-proxy");

    let yaml_str = "name: test-proxy\nprotocol: http\n";
    let val2 = load_payload(yaml_str).unwrap();
    assert_eq!(val2["name"], "test-proxy");
}

#[test]
fn load_payload_rejects_garbage() {
    assert!(load_payload("").is_err());
}

/// The temporary files that a `PartFile` leaves next to `target`.
fn leftovers(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".part"))
        .collect()
}

/// A download replaces the whole file in one rename and leaves no temporary file, so a
/// reader never sees a half-written file.
#[test]
fn a_finished_part_file_replaces_the_whole_file() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3-atomic-ok-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let target = dir.join("bundle.r3bundle");
    std::fs::write(&target, b"an older and much longer bundle")?;
    let mut part = PartFile::create(&target)?;
    part.write(b"new")?;
    part.finish()?;
    assert_eq!(std::fs::read(&target)?, b"new");
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// When the final rename fails, the target stays as it was and the temporary file is
/// removed instead of left behind.
#[test]
fn a_part_file_goes_after_a_failed_rename() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("r3-atomic-fail-{}", std::process::id()));
    let target = dir.join("bundle.r3bundle");
    std::fs::create_dir_all(target.join("occupied"))?;
    assert!(PartFile::create(&target)?.finish().is_err());
    assert!(target.join("occupied").is_dir(), "the target was replaced");
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// RFC 6455 section 3: a WebSocket on an `http` server uses `ws`, on an `https` server
/// `wss`; any other scheme has no WebSocket form and is refused.
#[test]
fn websocket_url_maps_the_scheme() {
    let path = "/api/apps/a/logs/live?tail=5";
    let plain = websocket_url("http://127.0.0.1:46999/", path).ok();
    assert_eq!(
        plain.as_deref(),
        Some("ws://127.0.0.1:46999/api/apps/a/logs/live?tail=5")
    );
    let secure = websocket_url("https://panel.example.com", path).ok();
    assert_eq!(
        secure.as_deref(),
        Some("wss://panel.example.com/api/apps/a/logs/live?tail=5")
    );
    assert!(websocket_url("ftp://panel.example.com", path).is_err());
}

#[test]
fn build_registry_payload_constructs_valid_json() {
    let val = build_registry_payload(
        Some("ghcr.io".to_string()),
        Some("octocat".to_string()),
        Some("token123".to_string()),
        None,
    )
    .unwrap();
    assert_eq!(val.server, "ghcr.io");
    assert_eq!(val.username, "octocat");
    assert_eq!(val.password.as_deref(), Some("token123"));

    let custom = build_registry_payload(
        None,
        None,
        None,
        Some(r#"{"server": "docker.io", "username": "user"}"#.to_string()),
    )
    .unwrap();
    assert_eq!(custom.server, "docker.io");
    assert_eq!(custom.username, "user");

    assert!(build_registry_payload(None, Some("u".to_string()), None, None).is_err());
    assert!(build_registry_payload(Some("s".to_string()), None, None, None).is_err());
}

#[test]
fn build_git_connection_payload_constructs_valid_json() {
    let val = build_git_connection_payload(
        Some("my-gitlab".to_string()),
        Some("gitlab".to_string()),
        Some("https://gitlab.com".to_string()),
        Some("client123".to_string()),
        Some("secret456".to_string()),
        None,
    )
    .unwrap();
    assert_eq!(val.name.as_str(), "my-gitlab");
    assert_eq!(
        val.provider,
        r3v3rs3_api::git_connection::GitProvider::Gitlab
    );
    assert_eq!(val.client_id, "client123");
    assert_eq!(val.client_secret.as_deref(), Some("secret456"));

    assert!(build_git_connection_payload(None, None, None, None, None, None).is_err());
}

/// Source: RFC 3986 2.1 and 3.3. A raw `?` or `#` ends the path, so `delete ops?old` would
/// delete the account `ops`.
#[test]
fn an_account_path_names_the_whole_username() {
    assert_eq!(account_path("ops.team-1"), "/api/accounts/ops.team-1");
    assert_eq!(account_path("ops?old"), "/api/accounts/ops%3Fold");
    assert_eq!(account_path("a#b%2F+"), "/api/accounts/a%23b%252F%2B");
    // A plus sign is a literal plus in a path (RFC 3986 3.3), so "a b" must not name "a+b".
    assert_eq!(account_path("a b"), "/api/accounts/a%20b");
}

fn scoped_viewer() -> r3v3rs3_api::auth::AccountInfo {
    r3v3rs3_api::auth::AccountInfo {
        username: "alice".into(),
        role: r3v3rs3_api::auth::Role::Viewer,
        proxies: Some(["web".parse().unwrap()].into()),
        totp: false,
        passkeys: Vec::new(),
        tokens: Vec::new(),
    }
}

/// Source: least privilege. A new password for a viewer with a proxy list gives the account no
/// new right. A role that the command names does not lift the limit of the proxy list either.
#[test]
fn an_account_update_keeps_the_rights_that_it_does_not_name() {
    let current = scoped_viewer();
    let password = Some("new-secret".to_string());
    let update = build_account_update(current.clone(), password, None, Default::default()).unwrap();
    assert_eq!(update.password.as_deref(), Some("new-secret"));
    assert_eq!(update.role, current.role);
    assert_eq!(update.proxies, current.proxies);

    let role = Some("editor".to_string());
    let update = build_account_update(current.clone(), None, role, Default::default()).unwrap();
    assert_eq!(update.password, None);
    assert_eq!(update.role, r3v3rs3_api::auth::Role::Editor);
    assert_eq!(update.proxies, current.proxies);
}

/// Source: the account rules of the API. An admin manages every proxy, and the server refuses
/// a proxy list for one.
#[test]
fn an_account_that_becomes_an_admin_loses_its_proxy_list() {
    let role = Some("admin".to_string());
    let update = build_account_update(scoped_viewer(), None, role, Default::default()).unwrap();
    assert_eq!(update.role, r3v3rs3_api::auth::Role::Admin);
    assert_eq!(update.proxies, None);

    let unknown = Some("root".to_string());
    assert!(build_account_update(scoped_viewer(), None, unknown, Default::default()).is_err());
}

#[test]
fn build_account_and_token_payloads_construct_valid_json() {
    let acc = build_account_create_payload(
        Some("alice".to_string()),
        Some("pw123".to_string()),
        "admin",
        None,
    )
    .unwrap();
    assert_eq!(acc.username, "alice");
    assert_eq!(acc.password, "pw123");
    assert_eq!(acc.role, r3v3rs3_api::auth::Role::Admin);

    let tok = build_token_create_payload(Some("my-token".to_string()), "edit", None).unwrap();
    assert_eq!(tok.name, "my-token");
    assert_eq!(tok.scope, r3v3rs3_api::auth::TokenScope::Edit);

    assert!(build_account_create_payload(None, None, "editor", None).is_err());
    assert!(build_token_create_payload(None, "read", None).is_err());
}

#[test]
fn build_cron_update_payload_merges_existing() {
    let existing = r3v3rs3_api::platform::AppScheduledCommand {
        id: "cmd-1".parse().unwrap(),
        app_id: "app-1".parse().unwrap(),
        name: "backup".to_string(),
        schedule: "0 0 * * *".to_string(),
        command: "run-backup.sh".to_string(),
        enabled: true,
        last_run_at: None,
        last_status: None,
        last_output: None,
        created_at: 0,
        updated_at: 0,
    };

    let updated = build_cron_update_payload(
        Some(&existing),
        Some("*/15 * * * *"),
        None,
        Some("quick backup"),
        None,
    )
    .unwrap();

    assert_eq!(updated.name, "quick backup");
    assert_eq!(updated.schedule, "*/15 * * * *");
    assert_eq!(updated.command, "run-backup.sh");
    assert!(updated.enabled);

    assert!(build_cron_update_payload(None, None, None, None, None).is_err());
}

#[test]
fn build_pitr_restore_payload_constructs_valid_json() {
    let val =
        build_pitr_restore_payload(1700000000000, Some("db-restored".to_string()), Some(5433))
            .unwrap();
    assert_eq!(val.target_time, 1700000000000u64);
    assert_eq!(val.new_name.unwrap().as_str(), "db-restored");
    assert_eq!(val.host_port, Some(5433));

    let val_minimal = build_pitr_restore_payload(1700000000000, None, None).unwrap();
    assert_eq!(val_minimal.target_time, 1700000000000u64);
    assert!(val_minimal.new_name.is_none());
}
