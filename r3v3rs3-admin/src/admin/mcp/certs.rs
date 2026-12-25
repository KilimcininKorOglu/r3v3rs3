//! Certificates, ACME entries and Certificate Transparency monitoring.

use crate::admin::mcp::*;
use crate::server::rpc::acme::{DeleteAcme, GetAcme, GetAcmeList, RequestAcme};
use crate::server::rpc::certs::{DeleteCert, GetCert, GetCertCoverage, GetCertList};

/// The arguments of `upload_cert`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UploadCertParams {
    /// The PEM certificate chain.
    pub chain: String,
    /// The optional PEM private key.
    pub key: Option<String>,
    /// `server` (default), `client` or `root`.
    pub kind: Option<String>,
}

/// The arguments of `verify_cname`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct VerifyCnameParams {
    /// The domain whose CNAME record is checked.
    pub domain: String,
    /// The host the CNAME must point at; default: the host of the public URL.
    pub expected_target: Option<String>,
}

/// The argument of `update_ct_config`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct UpdateCtConfigParams {
    /// Whether CT monitoring is enabled.
    pub enabled: Option<bool>,
    /// Check interval in seconds (default: 21600).
    pub check_interval_secs: Option<u64>,
    /// Additional domains to monitor.
    pub monitored_domains: Option<Vec<String>>,
    /// Auto-discover domains from server certs and ACME orders.
    pub auto_discover_domains: Option<bool>,
    /// List of trusted CA issuer substrings.
    pub allowed_issuers: Option<Vec<String>>,
    /// Whether to flag unauthorized issuers as rogue.
    pub alert_on_unknown_issuer: Option<bool>,
    /// Custom CT API template URL.
    pub ct_api_url: Option<String>,
}

/// The argument of `list_ct_entries`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListCtEntriesParams {
    /// Optional domain filter.
    pub domain: Option<String>,
    /// Only return rogue or suspicious entries.
    pub rogue_only: Option<bool>,
    /// Maximum number of records (default: 50).
    pub limit: Option<usize>,
}

/// The argument of `check_ct_now`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CheckCtParams {
    /// Specific domain to check. If omitted, checks all configured and discovered domains.
    pub domain: Option<String>,
}

/// The argument of `dismiss_ct_alert`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DismissCtAlertParams {
    /// Unique entry ID.
    pub id: String,
    /// Optional status: "investigating", "dismissed", or "confirmed_rogue" (default: "dismissed").
    pub status: Option<String>,
}

/// The argument of `check_cert_coverage`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CertCoverageParams {
    /// List of domain names to verify certificate coverage for.
    pub domains: Vec<String>,
}

/// The `{ "request": {...} }` argument of `create_acme`.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct AddAcmeParams {
    /// The ACME certificate request configuration.
    pub request: r3v3rs3_api::acme::AcmeRequest,
}

fn apply_ct_config_overrides(
    config: &mut r3v3rs3_api::ct::CtMonitorConfig,
    params: UpdateCtConfigParams,
) {
    if let Some(enabled) = params.enabled {
        config.enabled = enabled;
    }
    if let Some(interval) = params.check_interval_secs {
        config.check_interval_secs = interval;
    }
    if let Some(domains) = params.monitored_domains {
        config.monitored_domains = domains;
    }
    if let Some(auto_discover) = params.auto_discover_domains {
        config.auto_discover_domains = auto_discover;
    }
    if let Some(allowed) = params.allowed_issuers {
        config.allowed_issuers = allowed;
    }
    if let Some(alert_unknown) = params.alert_on_unknown_issuer {
        config.alert_on_unknown_issuer = alert_unknown;
    }
    if params.ct_api_url.is_some() {
        config.ct_api_url = params.ct_api_url;
    }
}

#[tool_router(router = certs_router, vis = "pub(super)")]
impl McpServer {
    /// The certificates.
    #[tool(
        description = "List every stored certificate with its id, kind (`server`, `client` or `root`), fingerprint, issuer, the domain names it covers (SAN) and its expiry time (`not_after`, Unix seconds). Certificates from ACME and uploads are both listed. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_certs(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let certs: Vec<r3v3rs3_api::cert::CertInfo> = *self
            .state
            .call(&caller, GetCertList)
            .await
            .map_err(tool_error)?;
        json_result(certs)
    }

    /// Details of one certificate.
    #[tool(
        description = "Show one certificate by its `id` (from `list_certs`): kind, fingerprint, issuer, covered domain names and expiry time. The private key is never returned. Read-only; any account can call it."
    )]
    async fn get_cert(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let cert = self
            .state
            .call(&caller, GetCert { id })
            .await
            .map_err(tool_error)?;
        json_result(cert.info())
    }

    /// Certificate domain coverage check.
    #[tool(
        description = "Check for each name in `domains` whether a stored certificate covers it, and whether the cover comes from a shared wildcard certificate of the parent domain (with that root domain). Use it before you add a site, to see whether it needs a new ACME request. Read-only; any account can call it."
    )]
    async fn check_cert_coverage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<CertCoverageParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let coverage = self
            .state
            .call(
                &caller,
                GetCertCoverage {
                    domains: params.domains,
                },
            )
            .await
            .map_err(tool_error)?;
        json_result(coverage)
    }

    /// Delete a certificate.
    #[tool(
        description = "Delete a certificate by its `id` with its private key. TLS ports stop offering it at once; a site that has no other covering certificate fails its TLS handshake. An ACME request renews into a new certificate on its own schedule. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_cert(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, DeleteCert { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// List ACME certificate orders.
    #[tool(
        description = "List every ACME request (automatic certificate) with its id, active flag, CA provider name, domain names, challenge type (`http-01`, `tls-alpn-01` or `dns-01`), DNS provider or DNS credential, CNAME alias, renewal period in days and the next renewal time. Whether an order succeeded shows in `list_certs`. Takes no arguments. Read-only; any account can call it."
    )]
    async fn list_acme(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let list: Vec<r3v3rs3_api::acme::AcmeInfo> = *self
            .state
            .call(&caller, GetAcmeList)
            .await
            .map_err(tool_error)?;
        json_result(list)
    }

    /// Get one ACME request.
    #[tool(
        description = "Show one ACME request by its `id` (from `list_acme`): active flag, CA provider name, domain names, challenge type, DNS provider name or DNS credential id, CNAME alias, renewal period and next renewal time. DNS provider credentials are never returned. Read-only; any account can call it."
    )]
    async fn get_acme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let acme: r3v3rs3_api::acme::AcmeInfo = *self
            .state
            .call(&caller, GetAcme { id })
            .await
            .map_err(tool_error)?;
        json_result(acme)
    }

    /// Create an ACME certificate request.
    #[tool(
        description = "Create an ACME request that obtains a certificate and renews it automatically. `request` is the body of POST /api/acme: `server_url` (the CA directory, for example Let's Encrypt), `contacts`, `identifiers` (the domain names), `challenge_type` (`http-01` needs port 80, `tls-alpn-01` needs port 443, `dns-01` is required for wildcards and needs `dns_credential` from `list_dns_credentials` or an inline `dns_provider`), optional `dns_alias` and `eab`, and `renewal_days`. The first order starts in the background; follow it with `list_acme` and `list_certs`. Needs a token with the edit scope and an admin account or an editor without a proxy list. Only an admin account may name a `server_url` or a provider address inside the network of the server."
    )]
    async fn create_acme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AddAcmeParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        crate::admin::acme::create_entry(&self.state, &caller, params.request)
            .await
            .map_err(tool_error)?;
        json_result(json!({ "created": true }))
    }

    /// Delete an ACME certificate request.
    #[tool(
        description = "Delete an ACME request by its `id`; its certificate is no longer renewed. Certificates it already issued stay until you delete them with `delete_cert`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn delete_acme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, DeleteAcme { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "deleted": id.to_string() }))
    }

    /// Trigger immediate ACME order/renewal.
    #[tool(
        description = "Start an order of the ACME request `id` now instead of waiting for its renewal time, for example after you fixed DNS or a firewall. The order runs in the background; check the result with `list_acme` and `list_certs`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn request_acme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        self.state
            .call(&caller, RequestAcme { id })
            .await
            .map_err(tool_error)?;
        json_result(json!({ "requested": id.to_string() }))
    }

    /// Get CNAME delegation instructions and verification status for an ACME request.
    #[tool(
        description = "For a `dns-01` ACME request with a `dns_alias` (`id`), list per domain the CNAME record to create (`_acme-challenge.<domain>` pointing at the alias name), whether public DNS already shows it, and a message. Use it to set up DNS delegation before `request_acme`. Read-only; any account can call it."
    )]
    async fn get_acme_cname_instructions(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let instructions = crate::admin::acme::checked_cname_instructions(&self.state, &caller, id)
            .await
            .map_err(tool_error)?;
        json_result(instructions)
    }

    /// Replace the settings of an ACME entry.
    #[tool(
        description = "Replace the settings of the ACME entry `id`. `request` is the body of PUT /api/acme/{id}: `active`, `renewal_days` and the other AcmeConfig fields. Needs a token with the edit scope and an account that may edit."
    )]
    async fn update_acme(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdJsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let config: r3v3rs3_api::acme::AcmeConfig = json_arg(params.request)?;
        let done = crate::admin::acme::put(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Path(id),
            axum::Json(config),
        )
        .await
        .map_err(any_error)?;
        json_result(done.0)
    }

    /// Create a self-signed certificate.
    #[tool(
        description = "Create a self-signed certificate. `request` holds `san` (the subject names), optional `ca_cert` (the id of the CA that signs it; without it a new CA is created and stored) and `kind` (`server` or `client`). Needs a token with the edit scope and an account that may edit."
    )]
    async fn create_self_signed_cert(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::cert::SelfSignedCertRequest = json_arg(params.request)?;
        let done = crate::admin::certs::self_sign(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(done.0)
    }

    /// Store an uploaded PEM certificate.
    #[tool(
        description = "Store a PEM certificate. `chain` is the PEM certificate chain, `key` the optional PEM private key, and `kind` one of `server` (default), `client` or `root`. Each value holds at most 1 MiB. Needs a token with the edit scope and an account that may edit."
    )]
    async fn upload_cert(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<UploadCertParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let kind = match params.kind {
            Some(kind) => serde_json::from_value(serde_json::Value::String(kind))
                .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?,
            None => r3v3rs3_api::cert::CertKind::Server,
        };
        let key = params.key.map(String::into_bytes);
        let done = crate::admin::certs::add_pem(
            &self.state,
            &caller,
            kind,
            params.chain.into_bytes(),
            key,
        )
        .await
        .map_err(any_error)?;
        json_result(done)
    }

    /// Read the PEM chain of a certificate.
    #[tool(
        description = "Return the PEM certificate chain of the certificate `id`. The private key is never returned; the CLI command `r3 cert download` saves the full archive. Read-only; any account can call it."
    )]
    async fn download_cert(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<IdParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let id: ShortId = parse_id(&params.id)?;
        let pem = crate::admin::certs::chain_pem(&self.state, &caller, id)
            .await
            .map_err(any_error)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(pem)]))
    }

    /// Delete several certificates at once.
    #[tool(
        description = "Delete the certificates whose ids `request.ids` lists (at most 200) and report the result for each one. Needs a token with the edit scope and an account that may edit."
    )]
    async fn delete_many_certs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<JsonRequestParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        require_edit(&parts)?;
        let request: r3v3rs3_api::cert::DeleteCertsRequest = json_arg(params.request)?;
        let results = crate::admin::certs::delete_many(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::Json(request),
        )
        .await
        .map_err(any_error)?;
        json_result(results.0)
    }

    /// Check the CNAME record of a domain.
    #[tool(
        description = "Check that `domain` has a CNAME record that points at `expected_target` (default: the host of the public URL of this panel). Returns `resolved_cname`, `is_valid` and a message. Read-only; any account can call it."
    )]
    async fn verify_cname(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<VerifyCnameParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        let query = crate::admin::certs::CnameVerifyQuery {
            domain: params.domain,
            expected_target: params.expected_target,
        };
        let result = crate::admin::certs::verify_cname(
            axum::extract::State(self.state.clone()),
            axum::Extension(caller),
            axum::extract::Query(query),
        )
        .await
        .map_err(any_error)?;
        json_result(result.0)
    }

    /// Get the Certificate Transparency (CT) monitor configuration.
    #[tool(
        description = "Show the settings of the Certificate Transparency monitor, which searches public CT logs for certificates issued for your domains: whether it runs, the check interval, the monitored domains, whether domains are discovered from your certificates and ACME requests, the trusted CA issuers, whether an unknown issuer raises an alert, and the CT search API URL. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_ct_config(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Read).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        json_result(monitor.get_config())
    }

    /// Update the Certificate Transparency (CT) monitor configuration.
    #[tool(
        description = "Change the settings of the Certificate Transparency monitor. Pass only the fields to change; every omitted field keeps its value, and a list you pass replaces the whole list. Returns the stored settings. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn update_ct_config(
        &self,
        Parameters(params): Parameters<UpdateCtConfigParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Edit).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        let mut config = monitor.get_config();
        apply_ct_config_overrides(&mut config, params);

        monitor
            .save_config(config.clone())
            .await
            .map_err(any_error)?;

        let record = AuditRecord::new(AuditAction::UpdateCtConfig)
            .summary("Updated Certificate Transparency monitor configuration via MCP");
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(config)
    }

    /// Get the Certificate Transparency (CT) monitor runtime status.
    #[tool(
        description = "Show the state of the Certificate Transparency monitor: the time of the last check, the next scheduled check, the number of open rogue certificate alerts and the number of log entries it tracks. Takes no arguments. Read-only; any account can call it."
    )]
    async fn get_ct_status(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Read).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        json_result(monitor.get_status())
    }

    /// List Certificate Transparency log entries and rogue certificate alerts.
    #[tool(
        description = "List the certificates that the CT monitor found in public logs for your domains, with entry id, domain, issuer, common name, SAN, serial number, log time, validity, whether it is rogue and why, and its alert state. A certificate from an issuer outside the trusted list is flagged as rogue. `domain` filters by domain, `rogue_only` returns only flagged entries, `limit` caps the count (default 50). Read-only; any account can call it."
    )]
    async fn list_ct_entries(
        &self,
        Parameters(params): Parameters<ListCtEntriesParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Read).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        let query = r3v3rs3_api::ct::CtEntriesQuery {
            domain: params.domain,
            rogue_only: params.rogue_only,
            limit: params.limit,
        };
        json_result(monitor.list_entries(query))
    }

    /// Trigger an immediate on-demand check of Certificate Transparency logs.
    #[tool(
        description = "Query the public Certificate Transparency logs now, for `domain` or, without it, for every monitored and discovered domain, and wait for the result. Returns the number of new rogue certificates found. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn check_ct_now(
        &self,
        Parameters(params): Parameters<CheckCtParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Edit).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        let count = monitor
            .run_check(&self.state, params.domain.as_deref())
            .await
            .map_err(tool_error)?;

        let record = AuditRecord::new(AuditAction::CheckCtNow).summary(format!(
            "Triggered Certificate Transparency check via MCP, {count} new rogue certs found"
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(serde_json::json!({
            "status": "completed",
            "new_rogue_certificates_count": count,
        }))
    }

    /// Dismiss or resolve a Certificate Transparency rogue certificate alert.
    #[tool(
        description = "Set the alert state of one CT log entry (`id` from `list_ct_entries`): `dismissed` (default, a known and expected certificate), `investigating`, or `confirmed_rogue`. Needs a token with the edit scope and an admin account or an editor without a proxy list."
    )]
    async fn dismiss_ct_alert(
        &self,
        Parameters(params): Parameters<DismissCtAlertParams>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        require_edit(&parts)?;
        let caller = caller_of(&parts)?;
        caller.authorize(Permission::Edit).map_err(tool_error)?;
        let config_dir = self.state.data.lock().await.app_info.config_path.clone();
        let monitor = crate::admin::ct::get_or_init_state(&config_dir);
        let status = Some(parse_optional_choice(
            "status",
            params.status.as_deref(),
            r3v3rs3_api::ct::CtAlertStatus::Dismissed,
        )?);
        monitor
            .dismiss_alert(&params.id, status)
            .await
            .map_err(any_error)?;

        let record = AuditRecord::new(AuditAction::DismissCtAlert).summary(format!(
            "Dismissed Certificate Transparency alert {} via MCP",
            params.id
        ));
        self.state
            .record_audit(&caller.username, caller.client, record)
            .await;
        json_result(serde_json::json!({
            "status": "dismissed",
            "id": params.id,
        }))
    }
}
