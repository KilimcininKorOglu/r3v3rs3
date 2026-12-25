mod access_lists;
mod accounts;
mod apps;
mod backups;
mod certs;
mod cron;
mod databases;
mod disaster_recovery;
mod dns;
mod error_pages;
mod git;
mod manifest;
mod platform;
mod ports;
mod projects;
mod proxies;
mod registries;
mod security;
mod store;
mod targets;
#[cfg(test)]
mod tests;
mod traffic;
mod webhooks;

use anyhow::{Context, bail};
pub use certs::SetCtConfigArgs;
pub use platform::SetPrunePolicyArgs;
use reqwest::Method;
pub use security::SetQuarantineConfigArgs;
use serde_json::Value;

pub struct ApiClient {
    pub client: reqwest::Client,
    pub server: String,
    pub token: String,
}

/// The non-empty, trimmed items of a comma-separated list.
fn comma_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn load_typed_payload<T: serde::de::DeserializeOwned>(input: &str) -> anyhow::Result<T> {
    let val = load_payload(input)?;
    serde_json::from_value(val).context("failed to parse payload into domain type")
}

pub fn load_payload(input: &str) -> anyhow::Result<Value> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        anyhow::bail!("payload is empty");
    }
    if trimmed == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        if buf.trim().is_empty() {
            anyhow::bail!("stdin payload is empty");
        }
        return parse_json_or_yaml(&buf, "stdin");
    }
    if let Ok(content) = std::fs::read_to_string(trimmed) {
        if content.trim().is_empty() {
            anyhow::bail!("file {trimmed} is empty");
        }
        return parse_json_or_yaml(&content, trimmed);
    }
    parse_json_or_yaml(trimmed, "payload")
}

fn parse_json_or_yaml(raw: &str, source: &str) -> anyhow::Result<Value> {
    let val: Value = serde_json::from_str(raw).or_else(|_| {
        serde_yaml::from_str(raw).map_err(|e| anyhow::anyhow!("failed to parse {source}: {e}"))
    })?;
    if val.is_null() {
        anyhow::bail!("empty payload in {source}");
    }
    Ok(val)
}

impl ApiClient {
    pub fn new(client: reqwest::Client, server: String, token: String) -> Self {
        Self {
            client,
            server,
            token,
        }
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        let val = self.request(Method::GET, path, None).await?;
        serde_json::from_value(val).context("failed to deserialize response")
    }

    pub async fn post_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> anyhow::Result<T> {
        let body_val = serde_json::to_value(body)?;
        let res_val = self.request(Method::POST, path, Some(&body_val)).await?;
        serde_json::from_value(res_val).context("failed to deserialize response")
    }

    /// Sends a GET request and prints the JSON answer.
    pub async fn print_get(&self, path: &str) -> anyhow::Result<()> {
        print_json(&self.request(Method::GET, path, None).await?)
    }

    /// Sends a POST request with a JSON body and prints the JSON answer.
    pub async fn print_post(&self, path: &str, body: &Value) -> anyhow::Result<()> {
        print_json(&self.request(Method::POST, path, Some(body)).await?)
    }

    /// Downloads `path` into the file `target`. The bytes go to a temporary file in the same
    /// directory first, which is synced and then renamed over `target`, so a failed download
    /// never leaves a partial file.
    pub async fn download_to(&self, path: &str, target: &str) -> anyhow::Result<()> {
        let mut res = self
            .client
            .get(format!("{}{path}", self.server))
            .header("Authorization", format!("Bearer {}", self.token))
            .send()
            .await
            .context("failed to communicate with server")?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            bail!("API error {status}: {text}");
        }
        let mut part = PartFile::create(std::path::Path::new(target))?;
        let mut size = 0;
        while let Some(piece) = res.chunk().await.context("failed to read the download")? {
            part.write(&piece)?;
            size += piece.len();
        }
        part.finish()?;
        println!("saved {size} bytes to {target}");
        Ok(())
    }

    /// Prints the `data:` lines of the server-sent event stream at `path` until the server
    /// closes it.
    pub async fn stream_events(&self, path: &str) -> anyhow::Result<()> {
        let mut res = self
            .client
            .get(format!("{}{path}", self.server))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "text/event-stream")
            .send()
            .await
            .context("failed to communicate with server")?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            bail!("API error {status}: {text}");
        }
        eprintln!("streaming {path}; press Ctrl-C to stop");
        let mut pending = Vec::new();
        while let Some(chunk) = res.chunk().await.context("the stream broke")? {
            pending.extend_from_slice(&chunk);
            while let Some(end) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                if let Some(data) = line.strip_prefix(b"data:") {
                    println!("{}", String::from_utf8_lossy(data).trim());
                }
            }
        }
        Ok(())
    }

    /// Opens the WebSocket at `path` with the bearer token; a refused upgrade becomes an
    /// `API error <status>: <body>` like every other request.
    pub async fn open_websocket(&self, path: &str) -> anyhow::Result<WebSocket> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let url = websocket_url(&self.server, path)?;
        let mut request = url.as_str().into_client_request()?;
        let bearer = format!("Bearer {}", self.token).parse()?;
        request.headers_mut().insert("Authorization", bearer);
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                let body = response.body().as_deref().unwrap_or_default();
                bail!(
                    "API error {}: {}",
                    response.status(),
                    String::from_utf8_lossy(body)
                );
            }
            Err(err) => Err(err).context("failed to open the WebSocket"),
        }
    }

    /// Prints the messages of the WebSocket at `path` until the server closes it.
    pub async fn stream_websocket(&self, path: &str) -> anyhow::Result<()> {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        let mut socket = self.open_websocket(path).await?;
        eprintln!("streaming {path}; press Ctrl-C to stop");
        while let Some(message) = socket.next().await {
            match message.context("the stream broke")? {
                Message::Text(text) => println!("{text}"),
                Message::Binary(bytes) => print!("{}", String::from_utf8_lossy(&bytes)),
                Message::Close(_) => break,
                _ => {}
            }
        }
        Ok(())
    }

    /// Sends a local file as the body of a request, without reading it into memory first, and
    /// prints the JSON answer.
    pub async fn send_file(&self, method: Method, path: &str, file: &str) -> anyhow::Result<()> {
        let unreadable = || format!("failed to read {file}");
        let body = tokio::fs::File::open(file).await.with_context(unreadable)?;
        let size = body.metadata().await.with_context(unreadable)?.len();
        let res = self
            .client
            .request(method, format!("{}{path}", self.server))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", size)
            .body(body)
            .send()
            .await
            .context("failed to communicate with server")?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("API error {status}: {text}");
        }
        println!("{text}");
        Ok(())
    }

    /// Sends a PUT request with a JSON body and prints the JSON answer.
    pub async fn print_put(&self, path: &str, body: &Value) -> anyhow::Result<()> {
        print_json(&self.request(Method::PUT, path, Some(body)).await?)
    }

    /// Sends a DELETE request and prints the JSON answer.
    pub async fn print_delete(&self, path: &str) -> anyhow::Result<()> {
        print_json(&self.request(Method::DELETE, path, None).await?)
    }

    pub async fn put_json<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> anyhow::Result<T> {
        let body_val = serde_json::to_value(body)?;
        let res_val = self.request(Method::PUT, path, Some(&body_val)).await?;
        serde_json::from_value(res_val).context("failed to deserialize response")
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let url = format!("{}{path}", self.server);
        let mut req = self
            .client
            .request(method, &url)
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(body) = body {
            req = req.json(body);
        }
        let res = req
            .send()
            .await
            .context("failed to communicate with server")?;
        let status = res.status();
        let text = res.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("API error {status}: {text}");
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).or_else(|_| Ok(Value::String(text)))
    }
}

fn print_json(val: &Value) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(val)?;
    println!("{text}");
    Ok(())
}

/// An open WebSocket to the server.
pub type WebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The `ws://` or `wss://` URL of `path` on the server `server` (`http://` or `https://`).
fn websocket_url(server: &str, path: &str) -> anyhow::Result<String> {
    let rest = if let Some(rest) = server.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = server.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("the server address {server} is neither http:// nor https://");
    };
    Ok(format!("{}{path}", rest.trim_end_matches('/')))
}

/// A file that gets the name `target` only when it is complete. Until then it is a temporary file
/// next to `target`, which goes with the value.
struct PartFile<'a> {
    target: &'a std::path::Path,
    temp: std::path::PathBuf,
    file: std::fs::File,
    finished: bool,
}

impl<'a> PartFile<'a> {
    fn create(target: &'a std::path::Path) -> anyhow::Result<Self> {
        let name = target
            .file_name()
            .context("the output path has no file name")?
            .to_string_lossy();
        let temp = target.with_file_name(format!(".{name}.{}.part", std::process::id()));
        let file = std::fs::File::create(&temp)
            .with_context(|| format!("failed to write {}", target.display()))?;
        Ok(Self {
            target,
            temp,
            file,
            finished: false,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        std::io::Write::write_all(&mut self.file, bytes)
            .with_context(|| format!("failed to write {}", self.target.display()))
    }

    fn finish(mut self) -> anyhow::Result<()> {
        self.file
            .sync_all()
            .and_then(|()| std::fs::rename(&self.temp, self.target))
            .with_context(|| format!("failed to write {}", self.target.display()))?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for PartFile<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Err(err) = std::fs::remove_file(&self.temp) {
            eprintln!("cannot remove {}: {err}", self.temp.display());
        }
    }
}

fn format_cli_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration_secs(secs: u64) -> String {
    if secs >= 86400 {
        format!("{}d {}h", secs / 86400, (secs % 86400) / 3600)
    } else if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}
