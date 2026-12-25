//! Outbound webhooks and event notification delivery engine.

use super::Platform;
use super::store::StoredWebhook;
use crate::cdn::fetch::{HttpClient, build_public_client};
use crate::clock::unix_secs;
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::Full;
use hyper::header::{CONTENT_TYPE, USER_AGENT};
use hyper::{Method, Request};
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::webhook::{
    CreateWebhookRequest, OutboundWebhook, TestWebhookRequest, TestWebhookResponse,
    UpdateWebhookRequest, WebhookEvent, WebhookPayload, url_origin,
};
use sha2::Sha256;
use std::sync::Arc;
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use tracing::{error, info, warn};

pub(crate) fn webhook_aad(id: ShortId) -> String {
    format!("outbound_webhook:{id}")
}

pub(crate) fn sign_payload(secret: &[u8], body: &[u8]) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return String::new();
    };
    mac.update(body);
    let signature = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(signature))
}

pub fn build_payload(
    event: WebhookEvent,
    summary: &str,
    data: serde_json::Value,
) -> WebhookPayload {
    let now = OffsetDateTime::now_utc();
    let created_at = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| unix_secs().to_string());
    WebhookPayload {
        id: format!("evt_{}", ShortId::new()),
        event,
        created_at,
        timestamp: now.unix_timestamp(),
        summary: summary.to_string(),
        data,
    }
}

pub async fn deliver_webhook(
    client: &HttpClient,
    url: &str,
    secret: Option<&[u8]>,
    payload: &WebhookPayload,
) -> anyhow::Result<(u16, u64)> {
    let raw_body = serde_json::to_vec(payload)?;
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(url)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(USER_AGENT, crate::release::user_agent("r3v3rs3-webhook")?)
        .header("X-R3v3rs3-Event", payload.event.as_str())
        .header("X-R3v3rs3-Delivery", &payload.id);

    if let Some(sec) = secret {
        let sig = sign_payload(sec, &raw_body);
        builder = builder.header("X-R3v3rs3-Signature", sig);
    }

    let req = builder.body(Full::new(Bytes::from(raw_body)))?;
    let start = Instant::now();
    let resp = tokio::time::timeout(Duration::from_secs(10), client.request(req))
        .await
        .map_err(|_| anyhow::anyhow!("request timed out after 10s"))??;

    let status = resp.status().as_u16();
    let elapsed = start.elapsed().as_millis() as u64;
    Ok((status, elapsed))
}

pub async fn test_webhook_url(
    url: &str,
    secret: Option<&[u8]>,
    event: WebhookEvent,
) -> TestWebhookResponse {
    // The URL check reads only the text of the address. The client refuses a host name whose DNS
    // answer leads into the network of the server, at the moment it connects.
    let client = match build_public_client().await {
        Ok(c) => c,
        Err(err) => {
            return TestWebhookResponse {
                success: false,
                status_code: None,
                message: format!("failed to initialize HTTP client: {err}"),
                elapsed_ms: 0,
            };
        }
    };

    let version = match crate::release::version() {
        Ok(version) => version,
        Err(err) => {
            return TestWebhookResponse {
                success: false,
                status_code: None,
                message: format!("{err:#}"),
                elapsed_ms: 0,
            };
        }
    };
    let payload = build_payload(
        event,
        "This is a test notification from r3v3rs3 webhook center.",
        serde_json::json!({
            "test": true,
            "message": "Hello from r3v3rs3!",
            "version": version,
        }),
    );

    match deliver_webhook(&client, url, secret, &payload).await {
        Ok((status, elapsed)) => {
            let success = (200..300).contains(&status);
            TestWebhookResponse {
                success,
                status_code: Some(status),
                message: if success {
                    format!("Delivered successfully (HTTP {status})")
                } else {
                    format!("Server returned HTTP status {status}")
                },
                elapsed_ms: elapsed,
            }
        }
        Err(err) => TestWebhookResponse {
            success: false,
            status_code: None,
            message: format!("Delivery error: {err}"),
            elapsed_ms: 0,
        },
    }
}

pub(crate) fn is_retryable_status(status: u16) -> bool {
    status == 429 || status >= 500
}

pub(crate) fn retry_delay(attempt: u32) -> Duration {
    match attempt {
        1 => Duration::from_secs(1),
        _ => Duration::from_secs(2),
    }
}

async fn execute_delivery_attempt(
    client: &HttpClient,
    name: &str,
    url: &str,
    secret: Option<&[u8]>,
    payload: &WebhookPayload,
    attempt: u32,
) -> Result<bool, ()> {
    match deliver_webhook(client, url, secret, payload).await {
        Ok((status, elapsed)) if (200..300).contains(&status) => {
            info!(
                webhook = %name,
                url = %url_origin(url),
                status,
                elapsed_ms = elapsed,
                event = %payload.event,
                attempt,
                "webhook delivered"
            );
            Ok(true)
        }
        Ok((status, elapsed)) => {
            warn!(
                webhook = %name,
                url = %url_origin(url),
                status,
                elapsed_ms = elapsed,
                event = %payload.event,
                attempt,
                "webhook endpoint returned non-success status"
            );
            if is_retryable_status(status) {
                Err(())
            } else {
                Ok(false)
            }
        }
        Err(err) => {
            warn!(
                webhook = %name,
                url = %url_origin(url),
                %err,
                event = %payload.event,
                attempt,
                "webhook delivery attempt failed"
            );
            Err(())
        }
    }
}

async fn deliver_target_with_retries(
    client: &HttpClient,
    name: &str,
    url: &str,
    secret: Option<&[u8]>,
    payload: &WebhookPayload,
) {
    if r3v3rs3_api::webhook::validate_webhook_url(url).is_err() {
        warn!(
            webhook = %name,
            url = %url_origin(url),
            "skipping delivery to restricted webhook URL"
        );
        return;
    }

    const MAX_ATTEMPTS: u32 = 3;
    let mut attempt = 0;
    while attempt < MAX_ATTEMPTS {
        attempt += 1;
        let result = execute_delivery_attempt(client, name, url, secret, payload, attempt).await;
        if result.is_ok() {
            return;
        }
        if attempt < MAX_ATTEMPTS {
            tokio::time::sleep(retry_delay(attempt)).await;
        }
    }

    warn!(
        webhook = %name,
        url = %url_origin(url),
        event = %payload.event,
        "webhook delivery failed after maximum retry attempts"
    );
}

async fn deliver_to_all(targets: Vec<(String, String, Option<Vec<u8>>)>, payload: WebhookPayload) {
    let client = match build_public_client().await {
        Ok(c) => c,
        Err(err) => {
            error!(%err, "failed to build HTTP client for webhook delivery");
            return;
        }
    };

    let payload = Arc::new(payload);
    let tasks: Vec<_> = targets
        .into_iter()
        .map(|(name, url, secret)| {
            let client = client.clone();
            let payload = Arc::clone(&payload);
            async move {
                deliver_target_with_retries(&client, &name, &url, secret.as_deref(), &payload)
                    .await;
            }
        })
        .collect();

    futures::future::join_all(tasks).await;
}

fn apply_field_updates(stored: &mut StoredWebhook, request: &UpdateWebhookRequest) {
    if let Some(ref name) = request.name {
        stored.name = name.trim().to_string();
    }
    if let Some(ref url) = request.url {
        stored.url = url.trim().to_string();
    }
    if let Some(enabled) = request.enabled {
        stored.enabled = enabled;
    }
    if let Some(ref events) = request.events {
        stored.events = events.clone();
    }
    stored.updated_at = unix_secs();
}

fn seal_updated_secret(
    keys: &crate::keys::crypto::ClusterKeys,
    id: ShortId,
    secret_opt: Option<&str>,
) -> Result<Option<Option<Vec<u8>>>, Error> {
    let Some(sec) = secret_opt else {
        return Ok(None);
    };
    let trimmed = sec.trim();
    if trimmed.is_empty() {
        Ok(Some(None))
    } else {
        let aad = webhook_aad(id);
        let sealed = keys
            .seal(&aad, trimmed.as_bytes())
            .map_err(|err| Error::InvalidWebhook {
                reason: err.to_string(),
            })?;
        Ok(Some(Some(sealed)))
    }
}

impl Platform {
    /// Lists all outbound webhooks.
    pub async fn list_outbound_webhooks(&self) -> Result<Vec<OutboundWebhook>, Error> {
        let list = self
            .store
            .list_webhooks()
            .await
            .map_err(|_err| Error::FailedToFetchLog)?;
        Ok(list.into_iter().map(OutboundWebhook::from).collect())
    }

    /// Gets an outbound webhook by ID.
    pub async fn get_outbound_webhook(&self, id: ShortId) -> Result<OutboundWebhook, Error> {
        let stored = self
            .store
            .webhook(id)
            .await
            .map_err(|_| Error::WebhookNotFound { id })?
            .ok_or(Error::WebhookNotFound { id })?;
        Ok(OutboundWebhook::from(stored))
    }

    /// Creates a new outbound webhook.
    pub async fn create_outbound_webhook(
        &self,
        request: CreateWebhookRequest,
    ) -> Result<OutboundWebhook, Error> {
        request.validate()?;
        let id = ShortId::new();
        let now = unix_secs();

        let sealed_secret = if let Some(ref sec) = request.secret {
            let trimmed = sec.trim();
            if !trimmed.is_empty() {
                let aad = webhook_aad(id);
                Some(self.keys().seal(&aad, trimmed.as_bytes()).map_err(|err| {
                    Error::InvalidWebhook {
                        reason: err.to_string(),
                    }
                })?)
            } else {
                None
            }
        } else {
            None
        };

        let stored = StoredWebhook {
            id,
            name: request.name.trim().to_string(),
            url: request.url.trim().to_string(),
            has_secret: sealed_secret.is_some(),
            enabled: request.enabled,
            events: request.events,
            created_at: now,
            updated_at: now,
        };

        self.store
            .insert_webhook(&stored, sealed_secret.as_deref())
            .await
            .map_err(|err| Error::InvalidWebhook {
                reason: err.to_string(),
            })?;

        Ok(OutboundWebhook::from(stored))
    }

    /// Updates an existing outbound webhook.
    pub async fn update_outbound_webhook(
        &self,
        id: ShortId,
        request: UpdateWebhookRequest,
    ) -> Result<OutboundWebhook, Error> {
        request.validate()?;
        let mut stored = self
            .store
            .webhook(id)
            .await
            .map_err(|_| Error::WebhookNotFound { id })?
            .ok_or(Error::WebhookNotFound { id })?;

        apply_field_updates(&mut stored, &request);
        let sealed_secret = seal_updated_secret(&self.keys(), id, request.secret.as_deref())?;

        if let Some(ref opt) = sealed_secret {
            stored.has_secret = opt.is_some();
        }

        let secret_ref = sealed_secret.as_ref().map(|opt| opt.as_deref());
        self.store
            .update_webhook(&stored, secret_ref)
            .await
            .map_err(|err| Error::InvalidWebhook {
                reason: err.to_string(),
            })?;

        Ok(OutboundWebhook::from(stored))
    }

    /// Deletes an outbound webhook by ID.
    pub async fn delete_outbound_webhook(&self, id: ShortId) -> Result<(), Error> {
        let deleted = self
            .store
            .delete_webhook(id)
            .await
            .map_err(|_| Error::WebhookNotFound { id })?;
        if !deleted {
            return Err(Error::WebhookNotFound { id });
        }
        Ok(())
    }

    /// Tests an outbound webhook.
    pub async fn test_outbound_webhook(
        &self,
        request: TestWebhookRequest,
    ) -> Result<TestWebhookResponse, Error> {
        let event = request.event.unwrap_or(WebhookEvent::TestPing);

        if let Some(id) = request.webhook_id {
            let stored = self
                .store
                .webhook(id)
                .await
                .map_err(|_| Error::WebhookNotFound { id })?
                .ok_or(Error::WebhookNotFound { id })?;

            r3v3rs3_api::webhook::validate_webhook_url(&stored.url)?;

            let secret = match self.webhook_signing_secret(id).await {
                Ok(secret) => secret,
                Err(err) => {
                    error!(webhook = %stored.name, "no test request sent: {err:#}");
                    return Ok(secret_not_opened());
                }
            };

            Ok(test_webhook_url(&stored.url, secret.as_deref(), event).await)
        } else if let Some(url) = request.url {
            r3v3rs3_api::webhook::validate_webhook_url(&url)?;
            let secret = request.secret.as_deref().map(str::as_bytes);
            Ok(test_webhook_url(&url, secret, event).await)
        } else {
            Err(Error::InvalidWebhook {
                reason: "either webhook_id or url is required".to_string(),
            })
        }
    }

    /// Dispatches an event to all matching outbound webhooks in the background.
    pub async fn dispatch_webhook_event(
        &self,
        event: WebhookEvent,
        summary: impl Into<String>,
        data: serde_json::Value,
    ) {
        let webhooks = match self.store.list_webhooks().await {
            Ok(list) => list,
            Err(err) => {
                warn!(%err, "failed to read webhooks for event dispatch");
                return;
            }
        };

        let matching: Vec<_> = webhooks
            .into_iter()
            .filter(|w| w.enabled && w.events.contains(&event))
            .collect();

        if matching.is_empty() {
            return;
        }

        let summary_str = summary.into();
        let payload = build_payload(event, &summary_str, data);
        let targets = self.delivery_targets(matching).await;
        tokio::spawn(deliver_to_all(targets, payload));
    }

    /// The name, the address and the signing secret of each webhook that gets a delivery. A
    /// webhook whose secret cannot be opened gets none: its receiver expects a signature, so
    /// the event must not go out unsigned.
    async fn delivery_targets(
        &self,
        webhooks: Vec<StoredWebhook>,
    ) -> Vec<(String, String, Option<Vec<u8>>)> {
        let mut targets = Vec::new();
        for webhook in webhooks {
            match self.webhook_signing_secret(webhook.id).await {
                Ok(secret) => targets.push((webhook.name, webhook.url, secret)),
                Err(err) => {
                    error!(webhook = %webhook.name, "the event was not delivered: {err:#}");
                }
            }
        }
        targets
    }

    /// The signing secret of a webhook, and `None` only when it has none. A stored secret that
    /// cannot be read or opened is an error.
    async fn webhook_signing_secret(&self, id: ShortId) -> anyhow::Result<Option<Vec<u8>>> {
        use anyhow::Context as _;
        let Some(sealed) = self.store.webhook_secret(id).await? else {
            return Ok(None);
        };
        let secret = self
            .keys()
            .open(&webhook_aad(id), &sealed)
            .context("the signing secret of the webhook cannot be opened")?;
        Ok(Some(secret))
    }
}

/// The answer of a test whose webhook has a signing secret that cannot be opened.
fn secret_not_opened() -> TestWebhookResponse {
    TestWebhookResponse {
        success: false,
        status_code: None,
        message: "The signing secret of the webhook cannot be opened, so no request was sent. \
                  Save the secret of the webhook again."
            .to_string(),
        elapsed_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    /// A platform with a webhook named `signed` whose stored secret the key did not seal, as
    /// after a lost key file, and a webhook named `plain` without a secret.
    async fn unreadable_secret()
    -> anyhow::Result<(Arc<Platform>, crate::platform::tests::TempDir, ShortId)> {
        let (platform, dir) = crate::platform::tests::platform().await?;
        let request = |name: &str, secret: Option<&str>| CreateWebhookRequest {
            name: name.to_string(),
            url: "https://hooks.example.invalid/r3v3rs3".to_string(),
            secret: secret.map(str::to_string),
            enabled: true,
            events: vec![WebhookEvent::TestPing],
        };
        let signed = platform
            .create_outbound_webhook(request("signed", Some("s3cret")))
            .await?;
        platform
            .create_outbound_webhook(request("plain", None))
            .await?;
        let stored = platform.store.webhook(signed.id).await?;
        let stored = stored.context("the webhook is not stored")?;
        let broken: &[u8] = b"not sealed by the key";
        platform
            .store
            .update_webhook(&stored, Some(Some(broken)))
            .await?;
        Ok((platform, dir, signed.id))
    }

    /// The attack: a host name that passes the check of the URL text and leads to an address of
    /// the server (OWASP Server-Side Request Forgery Prevention, DNS names that resolve to an
    /// internal address). `localhost` stands for such a name: this call does not run the check of
    /// the URL text, so only the client can refuse it. The server here answers `200`, so a
    /// delivery that reaches it reports a success.
    #[tokio::test]
    async fn a_delivery_connects_to_no_name_that_leads_to_the_server() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                stream
                    .write_all(answer)
                    .await
                    .expect("the test server answers");
            }
        });

        let url = format!("http://localhost:{port}/");
        let answer = test_webhook_url(&url, None, WebhookEvent::TestPing).await;
        assert!(!answer.success, "{}", answer.message);
        assert_eq!(answer.status_code, None);
        assert_eq!(connections.load(Ordering::SeqCst), 0);
        Ok(())
    }

    /// The receiver of a signed webhook checks the signature. An event for a webhook whose
    /// secret cannot be opened must not go out without one; the other webhooks get theirs.
    #[tokio::test]
    async fn an_event_is_not_delivered_unsigned_after_a_lost_secret() -> anyhow::Result<()> {
        let (platform, _dir, _signed) = unreadable_secret().await?;
        let webhooks = platform.store.list_webhooks().await?;
        assert_eq!(webhooks.len(), 2);

        let targets = platform.delivery_targets(webhooks).await;
        let names: Vec<_> = targets.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["plain"]);
        Ok(())
    }

    /// The test of such a webhook must say that the secret is the problem and send nothing:
    /// an unsigned test request would report on another request than the real deliveries.
    #[tokio::test]
    async fn a_test_of_a_webhook_with_a_lost_secret_sends_nothing() -> anyhow::Result<()> {
        let (platform, _dir, signed) = unreadable_secret().await?;
        let request = TestWebhookRequest {
            webhook_id: Some(signed),
            ..Default::default()
        };
        let answer = platform.test_outbound_webhook(request).await?;
        assert!(!answer.success);
        assert_eq!(answer.status_code, None);
        assert!(
            answer.message.contains("signing secret"),
            "{}",
            answer.message
        );
        assert_eq!(answer.elapsed_ms, 0);
        Ok(())
    }

    #[test]
    fn signature_calculation() {
        let secret = b"super-secret-key";
        let body = b"{\"hello\":\"world\"}";
        let sig = sign_payload(secret, body);
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);
    }

    #[test]
    fn payload_construction() {
        let payload = build_payload(
            WebhookEvent::DeploySuccess,
            "Deploy succeeded for web-app",
            serde_json::json!({"app_id": "123"}),
        );
        assert_eq!(payload.event, WebhookEvent::DeploySuccess);
        assert!(payload.id.starts_with("evt_"));
        assert_eq!(payload.summary, "Deploy succeeded for web-app");
        assert_eq!(payload.data["app_id"], "123");
    }

    #[test]
    fn retry_delay_schedule() {
        assert_eq!(retry_delay(1), Duration::from_secs(1));
        assert_eq!(retry_delay(2), Duration::from_secs(2));
        assert_eq!(retry_delay(3), Duration::from_secs(2));
    }

    #[test]
    fn retryable_status_filtering() {
        assert!(!is_retryable_status(200));
        assert!(!is_retryable_status(204));
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(401));
        assert!(!is_retryable_status(404));
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(500));
        assert!(is_retryable_status(502));
        assert!(is_retryable_status(503));
        assert!(is_retryable_status(504));
    }
}
