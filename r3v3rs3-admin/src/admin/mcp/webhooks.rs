//! Outbound webhooks.

use crate::admin::mcp::*;

/// The arguments of `create_outbound_webhook`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddWebhookParams {
    /// Name of the webhook.
    pub name: String,
    /// HTTPS delivery endpoint URL.
    pub url: String,
    /// Optional shared secret for HMAC-SHA256 signature verification.
    pub secret: Option<String>,
    /// Whether the webhook is enabled (default: true).
    pub enabled: Option<bool>,
    /// List of event names (e.g. ["deploy.success", "backup.failure", "security.ip_banned"]).
    pub events: Vec<String>,
}

/// The arguments of `update_outbound_webhook`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateWebhookParams {
    /// Webhook ID to update.
    pub id: String,
    /// Optional updated name.
    pub name: Option<String>,
    /// Optional updated HTTPS URL.
    pub url: Option<String>,
    /// Optional updated secret (empty string clears secret).
    pub secret: Option<String>,
    /// Optional updated enabled flag.
    pub enabled: Option<bool>,
    /// Optional updated list of event subscriptions.
    pub events: Option<Vec<String>>,
}

/// The arguments of `test_outbound_webhook`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct TestWebhookParams {
    /// Optional ID of an existing webhook to test.
    pub webhook_id: Option<String>,
    /// Optional direct URL to test (used when testing before saving).
    pub url: Option<String>,
    /// Optional secret for signing the test payload.
    pub secret: Option<String>,
    /// Optional simulated event type (default: test.ping).
    pub event: Option<String>,
}

fn parse_webhook_events(
    events: &[String],
) -> Result<Vec<r3v3rs3_api::webhook::WebhookEvent>, ErrorData> {
    events.iter().map(|e| parse_webhook_event(e)).collect()
}

/// Parses an event name such as `deploy.pending_approval`. The group may also be joined with `_`
/// (`deploy_pending_approval`): only the first `_` stands for the dot, because the names after
/// the group contain `_` themselves.
fn parse_webhook_event(name: &str) -> Result<r3v3rs3_api::webhook::WebhookEvent, ErrorData> {
    let name = name.trim();
    name.parse()
        .or_else(|err| {
            if name.contains('.') {
                Err(err)
            } else {
                name.replacen('_', ".", 1).parse()
            }
        })
        .map_err(|err: Error| ErrorData::invalid_params(err.to_string(), None))
}

#[tool_router(router = webhooks_router, vis = "pub(super)")]
impl McpServer {
    /// List all configured outbound webhooks.
    #[tool(
        description = "List every outbound notification webhook with its id, name, delivery URL, whether a signing secret is set (never the secret), enabled flag and subscribed events. r3v3rs3 POSTs a JSON payload to the URL when one of the events happens. Takes no arguments. Read-only; admin accounts only."
    )]
    async fn list_outbound_webhooks(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let webhooks = platform.list_outbound_webhooks().await.map_err(any_error)?;
        json_result(webhooks)
    }

    /// Get details of an outbound webhook by its id.
    #[tool(
        description = "Show one outbound notification webhook by its `id`: name, URL, whether a secret is set, enabled flag, events and times. Read-only; admin accounts only."
    )]
    async fn get_outbound_webhook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform.get_outbound_webhook(id).await.map_err(any_error)?;
        json_result(entry)
    }

    /// Create a new outbound notification webhook.
    #[tool(
        description = "Create an outbound notification webhook: `name` (at most 100 characters), the delivery `url` (http or https; private, loopback and link-local addresses are refused), the `events` to send (at least one), `enabled` (default true) and an optional `secret` (at most 256 characters; each delivery then carries an `X-R3v3rs3-Signature: sha256=<hex HMAC-SHA256 of the body>` header). Event names (`_` may replace `.`): deploy.success, deploy.failure, deploy.pending_approval, app.crashed, app.cpu_throttled, backup.success, backup.failure, backup.upload_failed, backup.restored, backup.verification_failed, cert.expiring, cert.renewed, cert.renewal_failed, cert.rogue_detected, cert.ct_check_failed, security.ip_banned, security.threat_detected, target.offline, system.disk_pressure, system.disk_low, system.bandwidth_spike, system.high_latency, system.high_error_rate, system.traffic_spike, system.event_loop_lag, system.fd_exhaustion, system.socket_exhaustion, system.oom_kill, system.geoip_updated, system.geoip_update_failed. Returns the new webhook. Needs a token with the edit scope and an admin account."
    )]
    async fn create_outbound_webhook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddWebhookParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let events = parse_webhook_events(&params.events)?;
        let request = r3v3rs3_api::webhook::CreateWebhookRequest {
            name: params.name,
            url: params.url,
            secret: params.secret,
            enabled: params.enabled.unwrap_or(true),
            events,
        };
        request.validate().map_err(any_error)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform
            .create_outbound_webhook(request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::CreateOutboundWebhook)
            .id(entry.id)
            .summary(format!("{} ({})", entry.name, entry.url));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(entry)
    }

    /// Update an existing outbound notification webhook.
    #[tool(
        description = "Change an outbound notification webhook by its `id`. Pass only the fields to change: `name`, `url`, `secret` (an empty string removes the secret), `enabled`, or `events` (replaces the whole event list; names as in `create_outbound_webhook`). Returns the updated webhook. Needs a token with the edit scope and an admin account."
    )]
    async fn update_outbound_webhook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UpdateWebhookParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let events = match params.events {
            Some(evts) => Some(parse_webhook_events(&evts)?),
            None => None,
        };
        let request = r3v3rs3_api::webhook::UpdateWebhookRequest {
            name: params.name,
            url: params.url,
            secret: params.secret,
            enabled: params.enabled,
            events,
        };
        request.validate().map_err(any_error)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform
            .update_outbound_webhook(id, request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::UpdateOutboundWebhook)
            .id(entry.id)
            .summary(format!("{} ({})", entry.name, entry.url));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(entry)
    }

    /// Delete an outbound notification webhook by its id.
    #[tool(
        description = "Delete an outbound notification webhook by its `id`; it receives no more events. Needs a token with the edit scope and an admin account."
    )]
    async fn delete_outbound_webhook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let entry = platform.get_outbound_webhook(id).await.ok();
        platform
            .delete_outbound_webhook(id)
            .await
            .map_err(any_error)?;
        let summary = entry
            .map(|e| format!("{} ({})", e.name, e.url))
            .unwrap_or_else(|| id.to_string());
        let record = AuditRecord::new(AuditAction::DeleteOutboundWebhook)
            .id(id)
            .summary(summary);
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(json!({ "deleted": true }))
    }

    /// Send a test notification payload to an outbound webhook.
    #[tool(
        description = "Send one test delivery and report whether the receiver accepted it, with its HTTP status code, a message and the elapsed time. Give `webhook_id` to test a saved webhook, or `url` (and optional `secret`) to test an address before saving it. `event` sets the sample event (default `test.ping`). Needs a token with the edit scope and an admin account."
    )]
    async fn test_outbound_webhook(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<TestWebhookParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let webhook_id = match params.webhook_id {
            Some(ref id) => Some(parse_id(id)?),
            None => None,
        };
        let event = params
            .event
            .as_deref()
            .map(parse_webhook_event)
            .transpose()?;
        let request = r3v3rs3_api::webhook::TestWebhookRequest {
            webhook_id,
            url: params.url,
            secret: params.secret,
            event,
        };
        let target_summary = request
            .webhook_id
            .map(|id| id.to_string())
            .or_else(|| request.url.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let platform = self
            .state
            .platform(&caller, Permission::Admin)
            .await
            .map_err(any_error)?;
        let res = platform
            .test_outbound_webhook(request)
            .await
            .map_err(any_error)?;
        let record = AuditRecord::new(AuditAction::TestOutboundWebhook)
            .summary(format!("{target_summary} -> success={}", res.success));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use r3v3rs3_api::webhook::WebhookEvent;

    #[test]
    fn webhook_events_accept_the_underscore_form_of_the_group() {
        let cases = [
            (
                "deploy.pending_approval",
                WebhookEvent::DeployPendingApproval,
            ),
            (
                "deploy_pending_approval",
                WebhookEvent::DeployPendingApproval,
            ),
            ("system_disk_pressure", WebhookEvent::SystemDiskPressure),
            ("app_crashed", WebhookEvent::AppCrashed),
            (" test.ping ", WebhookEvent::TestPing),
        ];
        for (name, event) in cases {
            assert_eq!(parse_webhook_event(name).ok(), Some(event), "{name}");
        }
    }

    #[test]
    fn unknown_webhook_events_are_refused() {
        for name in ["deploy.pending.approval", "deploy_unknown", "", "deploy"] {
            assert!(parse_webhook_event(name).is_err(), "{name}");
        }
    }
}
