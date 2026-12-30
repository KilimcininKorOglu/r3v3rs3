//! The OAuth 2.1 authorization code flow with PKCE, and the storage of the tokens.

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use r3v3rs3_api::percent;
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use url::Url;

/// The client id that `config.toml` registers for this program.
pub const CLIENT_ID: &str = "r3v3rs3-cli";

/// The scopes that the client asks for. The consent form can grant fewer.
pub const SCOPES: &str = "read edit";

const TOKEN_POLL_TIMEOUT: Duration = Duration::from_secs(120);

/// The tokens of one server, as they live in the token file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    pub server: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds when the access token expires.
    pub expires_at: u64,
}

/// The path of the token file of one server.
pub fn token_path(server: &str) -> anyhow::Result<PathBuf> {
    let url = Url::parse(server)?;
    let host = url
        .host_str()
        .context("the server URL has no host")?
        .replace(':', "_");
    let port = url
        .port()
        .map_or_else(String::new, |port| format!("_{port}"));
    Ok(dirs::config_dir()
        .context("the config directory is unknown on this platform")?
        .join("r3v3rs3-cli")
        .join(format!("{host}{port}.json")))
}

/// The tokens of a server, or none when the client never signed in.
pub fn load_tokens(server: &str) -> anyhow::Result<Option<StoredTokens>> {
    let path = token_path(server)?;
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Saves the tokens of a server with mode `0600`.
pub fn save_tokens(tokens: &StoredTokens) -> anyhow::Result<()> {
    let path = token_path(&tokens.server)?;
    write_token_file(&path, tokens)
}

/// Writes the tokens to a new file beside `path` and renames it, so an interrupted write keeps the
/// old tokens and the mode of an older file does not stay.
fn write_token_file(path: &Path, tokens: &StoredTokens) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(tokens)?;
    let temporary = path.with_extension(format!("{}.tmp", new_token()));
    let written =
        write_new_file(&temporary, &bytes).and_then(|()| std::fs::rename(&temporary, path));
    if let Err(err) = written {
        return match std::fs::remove_file(&temporary) {
            Err(cleanup) if cleanup.kind() != std::io::ErrorKind::NotFound => {
                Err(anyhow!("{err}; {} stays: {cleanup}", temporary.display()))
            }
            _ => Err(err.into()),
        };
    }
    Ok(())
}

/// Creates a file that only its owner can read.
fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A PKCE verifier with its S256 challenge.
fn pkce() -> (String, String) {
    let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn new_token() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), 48)
}

/// The endpoint addresses of an authorization server, per RFC 8414.
#[derive(Debug, Deserialize)]
struct AuthorizationServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
}

/// Whether two server addresses are equal. A slash at the end does not count.
fn same_address(one: &str, other: &str) -> bool {
    let parse = |address: &str| Url::parse(address.trim_end_matches('/'));
    matches!((parse(one), parse(other)), (Ok(one), Ok(other)) if one == other)
}

/// Reads the metadata of the server. The answer must name the address that was asked, else its
/// endpoints must not be used (RFC 8414 section 3.3).
async fn metadata(
    client: &reqwest::Client,
    server: &str,
) -> anyhow::Result<AuthorizationServerMetadata> {
    let metadata: AuthorizationServerMetadata = client
        .get(format!("{server}/.well-known/oauth-authorization-server"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if !same_address(&metadata.issuer, server) {
        bail!(
            "the server at {server} has the address {:?}. Use that address in the command and sign in again with `login`.",
            metadata.issuer
        );
    }
    if !metadata
        .code_challenge_methods_supported
        .iter()
        .any(|method| method == "S256")
    {
        bail!("the server does not announce PKCE with S256");
    }
    Ok(metadata)
}

async fn token_request(
    client: &reqwest::Client,
    token_endpoint: &str,
    form: &[(&str, &str)],
) -> anyhow::Result<serde_json::Value> {
    let response = client.post(token_endpoint).form(form).send().await?;
    let value: serde_json::Value = response.json().await?;
    if let Some(error) = value.get("error").and_then(|error| error.as_str()) {
        let description = value
            .get("error_description")
            .and_then(|text| text.as_str())
            .unwrap_or_default();
        return Err(anyhow!("the token request failed: {error} {description}"));
    }
    Ok(value)
}

fn tokens_from(value: &serde_json::Value, server: &str) -> anyhow::Result<StoredTokens> {
    let access_token = value["access_token"]
        .as_str()
        .context("the token response has no access_token")?
        .to_string();
    let refresh_token = value["refresh_token"]
        .as_str()
        .context("the token response has no refresh_token")?
        .to_string();
    let expires_in = value["expires_in"].as_u64().unwrap_or(3600);
    Ok(StoredTokens {
        server: server.to_string(),
        access_token,
        refresh_token,
        expires_at: unix_now() + expires_in.saturating_sub(60),
    })
}

/// The query values of the callback request.
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// Parses the query of a callback request line.
fn parse_callback(request: &str) -> anyhow::Result<CallbackQuery> {
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("the callback request has no path")?;
    let query = target.split('?').nth(1).unwrap_or_default();
    let mut values = CallbackQuery {
        code: None,
        state: None,
        error: None,
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "code" => values.code = Some(value.to_string()),
            "state" => values.state = Some(value.to_string()),
            "error" => values.error = Some(value.to_string()),
            _ => {}
        }
    }
    Ok(values)
}

/// A small HTTP server that receives exactly one redirect of the authorization flow.
async fn wait_for_code(
    listener: tokio::net::TcpListener,
    expected_state: &str,
) -> anyhow::Result<String> {
    let (mut socket, _) = tokio::time::timeout(TOKEN_POLL_TIMEOUT, listener.accept()).await??;
    let mut buffer = vec![0u8; 8192];
    let read = tokio::time::timeout(TOKEN_POLL_TIMEOUT, socket.read(&mut buffer)).await??;
    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
    let values = parse_callback(&request)?;
    if let Some(error) = values.error {
        bail!("the server refused the authorization: {error}");
    }
    if values.state.as_deref() != Some(expected_state) {
        bail!("the state of the callback does not match the request");
    }
    let code = values.code.context("the callback carries no code")?;
    let body = "<!doctype html><html><head><meta charset=\"utf-8\"><title>r3v3rs3 MCP</title>\
                </head><body><p>The sign-in finished. You can close this page.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    Ok(code)
}

/// Runs the authorization code flow in the browser and returns the tokens.
pub async fn login(
    client: &reqwest::Client,
    server: &str,
    scope: &str,
) -> anyhow::Result<StoredTokens> {
    let metadata = metadata(client, server).await?;
    let (verifier, challenge) = pkce();
    let state = new_token();

    // The callback server listens before the browser opens, per RFC 8252.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let authorize_url = format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&scope={}",
        metadata.authorization_endpoint,
        CLIENT_ID,
        percent::encode(&redirect_uri),
        percent::encode(&state),
        percent::encode(&challenge),
        percent::encode(scope),
    );
    println!("Opening the consent page:");
    println!("{authorize_url}");
    if webbrowser::open(&authorize_url).is_err() {
        println!("Open the address above in a browser and approve the client.");
    }

    // The server answers the browser while this task waits for the code.
    let code = wait_for_code(listener, &state).await?;

    let value = token_request(
        client,
        &metadata.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier.as_str()),
        ],
    )
    .await?;
    let tokens = tokens_from(&value, server)?;
    save_tokens(&tokens)?;
    Ok(tokens)
}

/// Refreshes the tokens of a server with the stored refresh token.
pub async fn refresh(
    client: &reqwest::Client,
    stored: &StoredTokens,
) -> anyhow::Result<StoredTokens> {
    let metadata = metadata(client, &stored.server).await?;
    let value = token_request(
        client,
        &metadata.token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", stored.refresh_token.as_str()),
            ("client_id", CLIENT_ID),
        ],
    )
    .await?;
    let mut tokens = tokens_from(&value, &stored.server)?;
    // A server that keeps the refresh token answers without a new one.
    if tokens.refresh_token.is_empty() {
        tokens.refresh_token = stored.refresh_token.clone();
    }
    save_tokens(&tokens)?;
    Ok(tokens)
}

/// The tokens of a server that are valid long enough, refreshed when needed.
pub async fn valid_tokens(client: &reqwest::Client, server: &str) -> anyhow::Result<StoredTokens> {
    let Some(stored) = load_tokens(server)? else {
        bail!(
            "no sign-in for {server}. Run `r3 {server} login` first. The client id is {CLIENT_ID} and must be in the [mcp] section of config.toml."
        );
    };
    // One minute of margin, so the token outlives the following request.
    if stored.expires_at > unix_now() + 60 {
        return Ok(stored);
    }
    refresh(client, &stored).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_for_code_accepts_from_provided_listener() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move { wait_for_code(listener, "test-state").await });
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let req =
            "GET /callback?code=abc123xyz&state=test-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        stream.write_all(req.as_bytes()).await.unwrap();
        let code = handle.await.unwrap().unwrap();
        assert_eq!(code, "abc123xyz");
    }

    /// Answers one metadata request with `issuer`, or with the own address when it is `None`, and
    /// returns that address.
    async fn metadata_server(issuer: Option<&str>) -> anyhow::Result<String> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let server = format!("http://{}", listener.local_addr()?);
        let body = serde_json::json!({
            "issuer": issuer.unwrap_or(&server),
            "authorization_endpoint": format!("{server}/oauth/authorize"),
            "token_endpoint": format!("{server}/oauth/token"),
            "code_challenge_methods_supported": ["S256"],
        })
        .to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
        });
        Ok(server)
    }

    /// RFC 8414 section 3.3: metadata whose issuer is not the address that was asked must not be
    /// used. The attack: a server hands out the endpoints of another one. The message names the
    /// address, because a server with a public URL answers under other names too.
    #[tokio::test]
    async fn metadata_of_another_issuer_is_refused() -> anyhow::Result<()> {
        // Another test may have installed the provider already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = reqwest::Client::new();
        let own = metadata_server(None).await?;
        metadata(&client, &own).await?;
        let own = metadata_server(None).await?;
        metadata(&client, &format!("{own}/")).await?;

        let other = metadata_server(Some("https://panel.example.com")).await?;
        let err = metadata(&client, &other).await.unwrap_err().to_string();
        assert!(err.contains("https://panel.example.com"), "{err}");
        Ok(())
    }

    /// The tokens open the server with the rights of the account, so only the owner may read the
    /// file, also when an older file was readable by all.
    #[test]
    #[cfg(unix)]
    fn write_token_file_sets_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let test_path =
            std::env::temp_dir().join(format!("test_token_{}.json", std::process::id()));
        std::fs::write(&test_path, "{}").unwrap();
        std::fs::set_permissions(&test_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let tokens = StoredTokens {
            server: "https://example.com".into(),
            access_token: "secret_access".into(),
            refresh_token: "secret_refresh".into(),
            expires_at: 123456789,
        };
        write_token_file(&test_path, &tokens).unwrap();
        let meta = std::fs::metadata(&test_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        std::fs::remove_file(&test_path).unwrap();
    }
}
