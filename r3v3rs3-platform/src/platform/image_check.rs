//! Checks Docker/OCI registries for new tags and updated digests of app images.

use crate::cdn::fetch::{HttpClient, REQUEST_TIMEOUT, build_client, build_public_client};
use crate::clock::unix_ms;
use crate::platform::Platform;
use anyhow::Context as _;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request,
    header::{ACCEPT, AUTHORIZATION, USER_AGENT, WWW_AUTHENTICATE},
};
use r3v3rs3_api::container::ImageRef;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppEntry, AppSource, DeploymentTrigger, ImageUpdateStatus};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

/// How often the background checker checks all image apps.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

const MAX_REGISTRY_BODY_SIZE: usize = 2 * 1024 * 1024;
const MANIFEST_ACCEPTS: &str = "application/vnd.docker.distribution.manifest.v2+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.oci.image.index.v1+json";

/// Parses an image reference into registry host, repository and tag.
pub fn parse_image_target(image: &ImageRef) -> (String, String, String) {
    let repo_raw = image.repository();
    let tag = image.tag_or_digest().to_string();

    let (host, repo) = match repo_raw.split_once('/') {
        Some((domain, rest))
            if domain.contains('.') || domain.contains(':') || domain == "localhost" =>
        {
            if domain == "docker.io" || domain == "index.docker.io" {
                if rest.contains('/') {
                    ("registry-1.docker.io".to_string(), rest.to_string())
                } else {
                    (
                        "registry-1.docker.io".to_string(),
                        format!("library/{rest}"),
                    )
                }
            } else {
                (domain.to_string(), rest.to_string())
            }
        }
        Some(_) => ("registry-1.docker.io".to_string(), repo_raw.to_string()),
        None => (
            "registry-1.docker.io".to_string(),
            format!("library/{repo_raw}"),
        ),
    };
    (host, repo, tag)
}

/// Parses the WWW-Authenticate header challenge from a 401 response.
fn parse_auth_challenge(header_val: &str) -> Option<(String, Option<String>, Option<String>)> {
    let rest = header_val.strip_prefix("Bearer ")?;
    let mut realm = None;
    let mut service = None;
    let mut scope = None;

    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=')?;
        let v = v.trim_matches('"');
        match k.trim() {
            "realm" => realm = Some(v.to_string()),
            "service" => service = Some(v.to_string()),
            "scope" => scope = Some(v.to_string()),
            _ => {}
        }
    }
    realm.map(|r| (r, service, scope))
}

/// The clients of one registry check.
struct Registry {
    host: String,
    client: HttpClient,
    /// Sends the token request to a host other than the registry.
    public: HttpClient,
}

impl Registry {
    fn token_client(&self, endpoint: &TokenEndpoint) -> &HttpClient {
        if endpoint.on_registry {
            &self.client
        } else {
            &self.public
        }
    }
}

/// The token endpoint that a registry names in its challenge.
#[derive(Debug)]
struct TokenEndpoint {
    url: url::Url,
    on_registry: bool,
}

/// Checks the token endpoint of a challenge and adds `service` and `scope` as query values. The
/// registry sets the three values, so they are input from outside: the endpoint is HTTPS, and a
/// host other than the registry itself is a public one.
fn token_endpoint(
    registry: &str,
    realm: &str,
    service: Option<&str>,
    scope: Option<&str>,
) -> anyhow::Result<TokenEndpoint> {
    let mut url = url::Url::parse(realm).context("the token realm of the registry is no URL")?;
    let registry = url::Url::parse(&format!("https://{registry}"))?;
    let host = url.host().context("the token realm has no host")?;
    let on_registry = registry.host() == Some(host.clone());
    let internal = !on_registry && r3v3rs3_api::webhook::is_restricted_host(&host);
    if url.scheme() != "https" || internal || r3v3rs3_api::webhook::is_cloud_metadata_host(&host) {
        anyhow::bail!("the registry names a token realm that is not allowed: {realm}");
    }
    url.set_fragment(None);
    for (name, value) in [("service", service), ("scope", scope)] {
        if let Some(value) = value {
            url.query_pairs_mut().append_pair(name, value);
        }
    }
    Ok(TokenEndpoint { url, on_registry })
}

async fn execute_request(
    client: &HttpClient,
    request: Request<Full<Bytes>>,
) -> anyhow::Result<(hyper::StatusCode, hyper::HeaderMap, Bytes)> {
    let response = tokio::time::timeout(REQUEST_TIMEOUT, client.request(request)).await??;
    let status = response.status();
    let headers = response.headers().clone();
    let body = tokio::time::timeout(
        REQUEST_TIMEOUT,
        Limited::new(response.into_body(), MAX_REGISTRY_BODY_SIZE).collect(),
    )
    .await?
    .map_err(|err| anyhow::anyhow!(err))?
    .to_bytes();
    Ok((status, headers, body))
}

fn build_http_request(
    url: &str,
    method: Method,
    accept: Option<&str>,
    token: Option<&str>,
) -> anyhow::Result<Request<Full<Bytes>>> {
    let mut builder = Request::builder()
        .uri(url)
        .method(method)
        .header(USER_AGENT, crate::release::user_agent("r3v3rs3")?);
    if let Some(accept) = accept {
        builder = builder.header(ACCEPT, accept);
    }
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    Ok(builder.body(Full::new(Bytes::new()))?)
}

async fn get_bearer_token(
    registry: &Registry,
    realm: &str,
    service: Option<&str>,
    scope: Option<&str>,
) -> anyhow::Result<String> {
    let endpoint = token_endpoint(&registry.host, realm, service, scope)?;
    let client = registry.token_client(&endpoint);
    let req = Request::builder()
        .uri(endpoint.url.as_str())
        .header(USER_AGENT, crate::release::user_agent("r3v3rs3")?)
        .body(Full::new(Bytes::new()))?;
    let (status, _, body) = execute_request(client, req).await?;
    if !status.is_success() {
        anyhow::bail!("failed to authenticate with registry: status {status}");
    }
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let token = json
        .get("token")
        .or_else(|| json.get("access_token"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("token missing in auth response"))?;
    Ok(token.to_string())
}

async fn fetch_with_auth(
    registry: &Registry,
    url: &str,
    method: Method,
    accept: Option<&str>,
) -> anyhow::Result<(hyper::StatusCode, hyper::HeaderMap, Bytes)> {
    let client = &registry.client;
    let req = build_http_request(url, method.clone(), accept, None)?;
    let (status, headers, body) = execute_request(client, req).await?;
    if status != hyper::StatusCode::UNAUTHORIZED {
        return Ok((status, headers, body));
    }
    let Some(auth_header) = headers.get(WWW_AUTHENTICATE) else {
        return Ok((status, headers, body));
    };
    let auth_str = auth_header.to_str()?;
    let Some((realm, service, scope)) = parse_auth_challenge(auth_str) else {
        return Ok((status, headers, body));
    };
    let token = get_bearer_token(registry, &realm, service.as_deref(), scope.as_deref()).await?;
    let req = build_http_request(url, method, accept, Some(&token))?;
    execute_request(client, req).await
}

async fn fetch_manifest_digest(
    registry: &Registry,
    repo: &str,
    tag: &str,
) -> anyhow::Result<String> {
    let url = format!("https://{}/v2/{repo}/manifests/{tag}", registry.host);
    let (status, headers, body) =
        fetch_with_auth(registry, &url, Method::GET, Some(MANIFEST_ACCEPTS)).await?;
    if !status.is_success() {
        anyhow::bail!("registry returned {status} for manifest {repo}:{tag}");
    }
    if let Some(digest) = headers.get("docker-content-digest") {
        return Ok(digest.to_str()?.to_string());
    }
    use sha2::Digest;
    let digest_bytes = sha2::Sha256::digest(&body);
    let hash = format!("sha256:{}", hex::encode(digest_bytes));
    Ok(hash)
}

#[derive(Deserialize)]
struct TagsResponse {
    #[serde(default)]
    tags: Vec<String>,
}

async fn fetch_tags(registry: &Registry, repo: &str) -> anyhow::Result<Vec<String>> {
    let url = format!("https://{}/v2/{repo}/tags/list", registry.host);
    let (status, _, body) = fetch_with_auth(registry, &url, Method::GET, None).await?;
    if !status.is_success() {
        anyhow::bail!("registry returned {status} for tags of {repo}");
    }
    let parsed: TagsResponse = serde_json::from_slice(&body)?;
    Ok(parsed.tags)
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedTag<'a> {
    numbers: Vec<u64>,
    suffix: &'a str,
}

fn parse_tag(tag: &str) -> Option<ParsedTag<'_>> {
    let tag_no_v = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let (version_part, suffix) = match tag_no_v.find('-') {
        Some(idx) => (&tag_no_v[..idx], &tag_no_v[idx..]),
        None => (tag_no_v, ""),
    };
    let mut numbers = Vec::new();
    for part in version_part.split('.') {
        if part.is_empty() {
            return None;
        }
        let num = part.parse::<u64>().ok()?;
        numbers.push(num);
    }
    if numbers.is_empty() {
        return None;
    }
    Some(ParsedTag { numbers, suffix })
}

pub fn find_newer_tag(current_tag: &str, tags: &[String]) -> Option<String> {
    let current = parse_tag(current_tag)?;
    let mut best: Option<(Vec<u64>, &String)> = None;

    for tag in tags {
        let Some(parsed) = parse_tag(tag) else {
            continue;
        };
        if parsed.suffix != current.suffix {
            continue;
        }
        if parsed.numbers > current.numbers {
            let is_better = best.as_ref().is_none_or(|(nums, _)| parsed.numbers > *nums);
            if is_better {
                best = Some((parsed.numbers, tag));
            }
        }
    }

    best.map(|(_, tag)| tag.clone())
}

pub fn hash_of_digest(digest: &str) -> &str {
    if let Some((_, hash)) = digest.split_once('@') {
        hash
    } else {
        digest
    }
}

pub async fn check_image_update(
    image: &ImageRef,
    running_digest: Option<&str>,
) -> anyhow::Result<ImageUpdateStatus> {
    let (host, repo, tag) = parse_image_target(image);
    let now = unix_ms();
    if tag.starts_with("sha256:") {
        return Ok(ImageUpdateStatus {
            update_available: false,
            current_tag: Some(tag),
            latest_tag: None,
            current_digest: running_digest.map(str::to_string),
            latest_digest: None,
            checked_at: now,
        });
    }

    let registry = Registry {
        host,
        client: build_client().await?,
        public: build_public_client().await?,
    };
    let tags = fetch_tags(&registry, &repo).await.unwrap_or_default();
    let newer_tag = find_newer_tag(&tag, &tags);

    if let Some(newer) = newer_tag {
        let latest_digest = fetch_manifest_digest(&registry, &repo, &newer).await.ok();
        return Ok(ImageUpdateStatus {
            update_available: true,
            current_tag: Some(tag),
            latest_tag: Some(newer),
            current_digest: running_digest.map(str::to_string),
            latest_digest,
            checked_at: now,
        });
    }

    let remote_digest = fetch_manifest_digest(&registry, &repo, &tag).await?;
    let update_available = match running_digest {
        Some(deployed) => hash_of_digest(deployed) != remote_digest,
        None => false,
    };

    Ok(ImageUpdateStatus {
        update_available,
        current_tag: Some(tag),
        latest_tag: None,
        current_digest: running_digest.map(str::to_string),
        latest_digest: Some(remote_digest),
        checked_at: now,
    })
}

/// The app has no image whose registry can name a newer one. The caller asked for it, so the
/// answer names the reason.
fn unsupported(reason: &str) -> anyhow::Error {
    let reason = reason.to_string();
    r3v3rs3_api::error::Error::ImageUpdateUnsupported { reason }.into()
}

pub async fn check_app(platform: &Platform, app_id: ShortId) -> anyhow::Result<ImageUpdateStatus> {
    let app = platform.app(app_id).await?;
    if app.spec.database.is_some() {
        return Err(unsupported(
            "the app is a database server, and the engine catalog of the Databases page decides its version",
        ));
    }
    let AppSource::Image { image } = &app.spec.source else {
        return Err(unsupported("the app is not deployed from an image"));
    };

    let running_id = platform.store.running_deployment(app_id).await?;
    let running_digest = match running_id {
        Some(id) => platform
            .store
            .deployment(id)
            .await?
            .and_then(|d| d.image_digest),
        None => None,
    };

    let status = check_image_update(image, running_digest.as_deref()).await?;
    platform.store.set_image_update(app_id, &status).await?;
    Ok(status)
}

pub async fn auto_deploy_if_needed(
    platform: &Arc<Platform>,
    app: &AppEntry,
    status: &ImageUpdateStatus,
) -> anyhow::Result<()> {
    if !app.spec.auto_deploy || !status.update_available {
        return Ok(());
    }
    // The registry answered for the image of `app`, which was read before the check. The
    // stored app is read again, so a setting that changed during the check stays.
    let current = platform.app(app.id).await?;
    if !still_wants(&current, app) || platform.skips_stopped(&current, "image auto-update") {
        return Ok(());
    }
    // A shutdown waits until the image is deployed or taken back.
    let _guard = platform.track_job();
    let newer = newer_image(&current, status);
    if let Some(image) = &newer
        && !save_image(platform, current, image.clone()).await?
    {
        info!(app = %app.name, "the app changed during the image check, no auto-deployment");
        return Ok(());
    }
    deploy_update(platform, app, newer).await
}

/// Deploys the update of an app. `newer` is the image that was saved for it: when the shutdown
/// refuses the deployment, the app gets the image of `checked` back.
async fn deploy_update(
    platform: &Arc<Platform>,
    checked: &AppEntry,
    newer: Option<ImageRef>,
) -> anyhow::Result<()> {
    info!(app = %checked.name, "triggering auto-deployment for updated image");
    let trigger = DeploymentTrigger::Auto;
    let started = platform
        .deploy_automatic(checked.id, "auto_update", trigger, "image auto-update")
        .await;
    if let Err(err) = &started
        && matches!(err.downcast_ref(), Some(Error::PlatformDisabled))
        && let Some(image) = newer
    {
        take_image_back(platform, checked, image).await?;
    }
    started.map(|_| ())
}

/// Saves the image of `checked` again, unless the app has another image than `newer` by now.
async fn take_image_back(
    platform: &Platform,
    checked: &AppEntry,
    newer: ImageRef,
) -> anyhow::Result<()> {
    let AppSource::Image { image } = &checked.spec.source else {
        return Ok(());
    };
    let current = platform.app(checked.id).await?;
    if current.spec.source == (AppSource::Image { image: newer }) {
        save_image(platform, current, image.clone()).await?;
    }
    Ok(())
}

/// Whether the stored app still asks for the automatic update that `checked` was checked for:
/// the same image, with auto-deploy on.
fn still_wants(current: &AppEntry, checked: &AppEntry) -> bool {
    matches!(current.spec.source, AppSource::Image { .. })
        && current.spec.source == checked.spec.source
        && current.spec.auto_deploy
}

/// The image of the app with the newer tag that the check found.
fn newer_image(app: &AppEntry, status: &ImageUpdateStatus) -> Option<ImageRef> {
    let AppSource::Image { image } = &app.spec.source else {
        return None;
    };
    let tag = status.latest_tag.as_ref()?;
    format!("{}:{tag}", image.repository()).parse().ok()
}

/// Saves `image` as the image of the app and changes no other setting. `false` tells that the
/// app was written after `app` was read, so nothing was saved.
async fn save_image(
    platform: &Platform,
    mut app: AppEntry,
    image: ImageRef,
) -> anyhow::Result<bool> {
    let read_at = app.updated_at;
    app.spec.source = AppSource::Image { image };
    app.updated_at = unix_ms().max(read_at + 1);
    let write = platform.store.update_app_unchanged(&app, read_at).await?;
    Ok(write == super::store::Write::Done)
}

async fn check_all_apps(platform: &Arc<Platform>) {
    let Ok(apps) = platform.store.apps().await else {
        return;
    };
    for app in apps {
        if app.spec.database.is_some() {
            clear_database_update(platform, &app).await;
            continue;
        }
        if !matches!(app.spec.source, AppSource::Image { .. }) {
            continue;
        }
        // Only the check ends with the shutdown: a started update deploys or takes its image back.
        let check = check_app(platform, app.id);
        let Some(checked) = platform.shutdown_token().run_until_cancelled(check).await else {
            return;
        };
        match checked {
            Ok(status) => {
                if let Err(err) = auto_deploy_if_needed(platform, &app, &status).await {
                    error!(app = %app.name, err = format!("{err:#}"), "auto-deploy failed");
                }
            }
            Err(err) => {
                warn!(app = %app.name, err = format!("{err:#}"), "image update check failed");
            }
        }
    }
}

/// Removes the registry result that an earlier check stored for a database server, because the
/// engine catalog, not the registry, decides the version of a database.
async fn clear_database_update(platform: &Platform, app: &AppEntry) {
    if app.update.is_none() {
        return;
    }
    if let Err(err) = platform.store.clear_image_update(app.id).await {
        warn!(app = %app.name, err = format!("{err:#}"), "failed to clear the image update of a database");
    }
}

pub fn spawn_checker(platform: &Arc<Platform>) {
    let weak = Arc::downgrade(platform);
    let cancel = platform.shutdown_token().clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = interval.tick() => {}
            }
            let Some(platform) = weak.upgrade() else {
                return;
            };
            check_all_apps(&platform).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The attack: a registry that an account names answers with a challenge whose realm leads
    /// into the network of the server. Source: OWASP Server-Side Request Forgery Prevention.
    #[test]
    fn a_token_realm_is_https_and_never_inside_the_network_of_the_server() {
        for realm in [
            "http://auth.example.com/token",
            "https://127.0.0.1/token",
            "https://10.0.0.5:8443/token",
            "https://169.254.169.254/latest/meta-data",
            "https://[::ffff:127.0.0.1]/token",
            "https://localhost/token",
            "https://metadata.google.internal/token",
            "file:///etc/passwd",
            "no url",
        ] {
            let endpoint = token_endpoint("registry.example.com", realm, None, None);
            assert!(endpoint.is_err(), "{realm}");
        }
        // A registry on the metadata address is none, also when it names itself.
        assert!(
            token_endpoint("169.254.169.254", "https://169.254.169.254/t", None, None).is_err()
        );
    }

    /// A private registry issues its own tokens, and a public one names a public token service.
    #[test]
    fn the_registry_or_a_public_host_issues_the_token() -> anyhow::Result<()> {
        let own = token_endpoint("10.0.0.5:5000", "https://10.0.0.5:5001/token", None, None)?;
        assert!(own.on_registry);
        let other = token_endpoint(
            "registry.example.com",
            "https://auth.example.com/token",
            None,
            None,
        )?;
        assert!(
            !other.on_registry,
            "the client that refuses internal addresses sends it"
        );
        assert_eq!(other.url.as_str(), "https://auth.example.com/token");
        Ok(())
    }

    /// The attack: a challenge value that holds `&` or `#` adds a parameter to the token request.
    /// Source: RFC 3986 section 2.2, a reserved character inside a value is percent-encoded.
    #[test]
    fn a_challenge_value_adds_no_parameter_to_the_token_request() -> anyhow::Result<()> {
        let service = "registry&account=admin";
        let scope = "repository:a/b:pull#x=1 y";
        let realm = "https://auth.example.com/token#old";
        let endpoint = token_endpoint("registry.example.com", realm, Some(service), Some(scope))?;
        let pairs: Vec<(String, String)> = endpoint.url.query_pairs().into_owned().collect();
        let expected =
            [("service", service), ("scope", scope)].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(pairs, expected);
        assert_eq!(endpoint.url.fragment(), None);
        Ok(())
    }

    #[test]
    fn parse_image_target_handles_various_formats() {
        let nginx: ImageRef = "nginx".parse().unwrap();
        let (host, repo, tag) = parse_image_target(&nginx);
        assert_eq!(host, "registry-1.docker.io");
        assert_eq!(repo, "library/nginx");
        assert_eq!(tag, "latest");

        let custom: ImageRef = "ghcr.io/getzola/zola:v0.19.2".parse().unwrap();
        let (host, repo, tag) = parse_image_target(&custom);
        assert_eq!(host, "ghcr.io");
        assert_eq!(repo, "getzola/zola");
        assert_eq!(tag, "v0.19.2");

        let docker_io: ImageRef = "docker.io/library/alpine:3.18".parse().unwrap();
        let (host, repo, tag) = parse_image_target(&docker_io);
        assert_eq!(host, "registry-1.docker.io");
        assert_eq!(repo, "library/alpine");
        assert_eq!(tag, "3.18");
    }

    #[test]
    fn tag_parsing_and_version_comparison() {
        let tags = vec![
            "1.26.0".to_string(),
            "1.26.1".to_string(),
            "1.27.0".to_string(),
            "1.27.1".to_string(),
            "1.27.1-alpine".to_string(),
            "latest".to_string(),
        ];
        assert_eq!(find_newer_tag("1.26.0", &tags), Some("1.27.1".to_string()));
        assert_eq!(
            find_newer_tag("1.27.0-alpine", &tags),
            Some("1.27.1-alpine".to_string())
        );
        assert_eq!(find_newer_tag("1.27.1", &tags), None);
        assert_eq!(find_newer_tag("latest", &tags), None);

        let v_tags = vec![
            "v0.19.0".to_string(),
            "v0.19.2".to_string(),
            "v0.23.6".to_string(),
        ];
        assert_eq!(
            find_newer_tag("v0.19.0", &v_tags),
            Some("v0.23.6".to_string())
        );
    }

    #[test]
    fn auth_challenge_parsing() {
        let header = "Bearer realm=\"https://auth.docker.io/token\",service=\"registry.docker.io\",scope=\"repository:library/nginx:pull\"";
        let (realm, service, scope) = parse_auth_challenge(header).unwrap();
        assert_eq!(realm, "https://auth.docker.io/token");
        assert_eq!(service.as_deref(), Some("registry.docker.io"));
        assert_eq!(scope.as_deref(), Some("repository:library/nginx:pull"));
    }

    #[test]
    fn digest_hash_extraction() {
        assert_eq!(hash_of_digest("nginx@sha256:abcdef"), "sha256:abcdef");
        assert_eq!(hash_of_digest("sha256:abcdef"), "sha256:abcdef");
    }
}
